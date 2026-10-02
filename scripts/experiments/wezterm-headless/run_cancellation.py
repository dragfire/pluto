#!/usr/bin/env python3
"""Measure real-key cancellation under a continuously flowing local SSE stream."""

from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import http.server
import json
import os
import pathlib
import re
import select
import shutil
import signal
import shlex
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any

import run_process


HERE = pathlib.Path(__file__).resolve().parent
RUNTIME_BASE = run_process.RUNTIME_BASE
DEFAULT_TIMEOUT = 30.0
POLL_SECONDS = run_process.POLL_SECONDS
RESPONSIVENESS_BUDGET_SECONDS = 2.0
STREAM_PROMPTS = {
    "paced": "cancel the paced text stream",
    "bursty": "cancel the burst text stream",
}
FOLLOWUP_PROMPTS = {
    "paced": "verify the paced partial survived cancellation",
    "bursty": "verify the burst partial survived cancellation",
}
FOLLOWUP_ANSWERS = {
    "paced-followup": "PACED-PARTIAL-RETAINED",
    "bursty-followup": "BURST-PARTIAL-RETAINED",
}
APPROVAL_PROMPT = "request a shell marker command for rejection"
TREE_PROMPT = "start a shell child process tree and wait"
RESUME_PROMPT = "verify resumed tool context and reuse"
RESUME_ANSWER = "RESUMED-SESSION-REUSE"
APPROVAL_ACK = "APPROVAL-REJECTION-ACK"
UNEXPECTED_ANSWER = "UNEXPECTED-AUTOMATIC-FOLLOWUP"
INTERRUPTION_NOTICE = "Interrupted by user"
ANNOTATION = (
    "The preceding assistant reasoning, content, and tool activity was interrupted "
    "by the user and may be incomplete."
)
TOKEN_PATTERN = re.compile(r"(?:P|B)(\d{6})")
SYNTHETIC_AUTH = "Bearer synthetic-process-fixture-key"


class ProbeError(RuntimeError):
    pass


def write_json(path: pathlib.Path, value: object) -> None:
    path.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def sha256_file(path: pathlib.Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        while block := stream.read(1024 * 1024):
            digest.update(block)
    return digest.hexdigest()


def cleanup_record_failed(item: dict[str, object]) -> bool:
    if "error" in item:
        return True
    return ("returncode" in item and item["returncode"] != 0
            and not (item.get("operation") == "wezterm-server-exit"
                     and item["returncode"] == -signal.SIGTERM))


class CancellationModel:
    """Local OpenAI-compatible SSE peer; streaming cases run until peer closure."""

    def __init__(self, artifacts: pathlib.Path):
        self.artifacts = artifacts
        self.lock = threading.RLock()
        self.requests: list[dict[str, object]] = []
        self.streams: dict[int, dict[str, object]] = {}
        self.completed: set[int] = set()
        self.disconnects: dict[int, dict[str, object]] = {}
        self.errors: list[str] = []
        self.workspace: pathlib.Path | None = None
        self.tool_markers: dict[str, pathlib.Path] = {}
        self.tool_commands: dict[str, str] = {}
        self._started = False
        self.port: int | None = None
        self._make_server()

    def _make_server(self) -> None:
        owner = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, _format: str, *args: object) -> None:
                return None

            def do_GET(self) -> None:  # noqa: N802 - stdlib callback name
                owner.fail(f"unexpected model GET {self.path!r}")
                self.send_error(404)

            def do_POST(self) -> None:  # noqa: N802 - stdlib callback name
                length_text = self.headers.get("Content-Length")
                if length_text is None:
                    owner.fail("request omitted Content-Length")
                    self.send_error(411)
                    return
                try:
                    raw_request = self.rfile.read(int(length_text))
                    payload = json.loads(raw_request)
                except (ValueError, json.JSONDecodeError) as error:
                    owner.fail(f"request body was invalid JSON: {error}")
                    self.send_error(400)
                    return
                raw_messages = payload.get("messages")
                if not isinstance(raw_messages, list):
                    owner.fail("request omitted messages array")
                    self.send_error(400)
                    return
                messages = [dict(message) for message in raw_messages if isinstance(message, dict)]
                last_user = next((message["content"] for message in reversed(messages)
                                  if message.get("role") == "user"), None)
                kind = owner.classify(last_user, messages)
                auth = self.headers.get("Authorization", "")
                with owner.lock:
                    request_id = len(owner.requests) + 1
                    record = {
                        "index": request_id,
                        "kind": kind,
                        "method": self.command,
                        "path": self.path,
                        "model": payload.get("model"),
                        "stream": payload.get("stream"),
                        "messages": messages,
                        "wire_payload": payload,
                        "authorization_present": bool(auth),
                        "authorization_matches_synthetic": auth == SYNTHETIC_AUTH,
                        "raw_request_file": f"request-{request_id:03d}.json",
                        "raw_request_sha256": hashlib.sha256(raw_request).hexdigest(),
                        "received_at_monotonic": time.monotonic(),
                    }
                    owner.requests.append(record)
                    (owner.artifacts / f"request-{request_id:03d}.json").write_bytes(raw_request)
                    if kind in {"paced-stream", "bursty-stream"}:
                        owner.streams[request_id] = {
                            "kind": kind,
                            "prefix": "P" if kind == "paced-stream" else "B",
                            "chunks_sent": 0,
                            "text_sent": "",
                            "first_chunk_monotonic": None,
                            "last_chunk_monotonic": None,
                            "finish_reason": None,
                        }
                    owner.flush_requests_locked()

                if self.path != "/v1/chat/completions" or payload.get("stream") is not True:
                    owner.fail(f"unexpected route or non-stream request: {self.path!r}")
                    self.send_error(404)
                    return
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Cache-Control", "no-cache")
                self.send_header("Connection", "close")
                self.end_headers()
                self.close_connection = True
                try:
                    initial = owner.frame(request_id, {"role": "assistant"}, None)
                    self.wfile.write(initial)
                    self.wfile.flush()
                    owner.retain_sse(request_id, initial)
                    if kind in {"paced-stream", "bursty-stream"}:
                        owner.stream_forever(self, request_id, kind)
                        return
                    if kind in {"approval-tool", "active-tree-tool"}:
                        tool_id, command = owner.tool_request(kind)
                        response = owner.frame(request_id, {
                            "tool_calls": [{
                                "index": 0,
                                "id": tool_id,
                                "type": "function",
                                "function": {
                                    "name": "bash",
                                    "arguments": json.dumps(
                                        {"command": command, "execution": "host"},
                                        separators=(",", ":"),
                                    ),
                                },
                            }],
                        }, None)
                        response += owner.frame(request_id, {}, "tool_calls")
                        response += b"data: [DONE]\n\n"
                        self.wfile.write(response)
                        self.wfile.flush()
                        owner.retain_sse(request_id, response)
                        owner.mark_completed(request_id)
                        return
                    answer = FOLLOWUP_ANSWERS.get(kind)
                    if kind == "approval-followup":
                        answer = APPROVAL_ACK
                    if kind == "resume-reuse":
                        answer = RESUME_ANSWER
                    if kind == "unexpected-request":
                        answer = UNEXPECTED_ANSWER
                    if answer is None:
                        owner.fail(f"no response configured for request kind {kind!r}")
                        return
                    response = owner.frame(request_id, {"content": answer}, None)
                    response += owner.frame(request_id, {}, "stop")
                    response += b"data: [DONE]\n\n"
                    self.wfile.write(response)
                    self.wfile.flush()
                    owner.retain_sse(request_id, response)
                    owner.mark_completed(request_id)
                except (BrokenPipeError, ConnectionResetError, OSError) as error:
                    owner.record_disconnect(request_id, f"write-{type(error).__name__}", error)

        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.httpd.daemon_threads = True
        self.thread = threading.Thread(target=self.httpd.serve_forever,
                                       name="cancellation-local-model", daemon=True)

    def classify(self, last_user: object, messages: list[dict[str, object]]) -> str:
        for kind, prompt in STREAM_PROMPTS.items():
            if last_user == prompt:
                return f"{kind}-stream"
        for kind, prompt in FOLLOWUP_PROMPTS.items():
            if last_user == prompt:
                return kind + "-followup"
        if last_user == APPROVAL_PROMPT:
            if any(message.get("role") == "tool" for message in messages):
                return "approval-followup"
            return "approval-tool"
        if last_user == TREE_PROMPT:
            return "active-tree-tool"
        if last_user == RESUME_PROMPT:
            return "resume-reuse"
        return "unexpected-request"

    @staticmethod
    def frame(request_id: int, delta: dict[str, object], finish: str | None) -> bytes:
        payload = {
            "id": f"cancel-fixture-{request_id}",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "process-fixture-model",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
        }
        return ("data: " + json.dumps(payload, separators=(",", ":")) + "\n\n").encode("utf-8")

    def tool_request(self, kind: str) -> tuple[str, str]:
        if self.workspace is None:
            raise ProbeError("tool request was prepared before isolated workspace selection")
        self.workspace.resolve(strict=True)
        if kind == "approval-tool":
            marker = self.workspace / "must-not-run-on-rejection.txt"
            self.tool_markers["rejected"] = marker
            command = f"printf rejected > {shlex.quote(str(marker))}"
            self.tool_commands[kind] = command
            return "cancel-approval-tool-1", command
        if kind == "active-tree-tool":
            marker = self.workspace / "tree-started.txt"
            parent_file = self.workspace / "tree-parent.pid"
            child_file = self.workspace / "tree-child.pid"
            child_script = self.workspace / "owned-tree-child.py"
            child_source = "import time\ntime.sleep(600)\n"
            child_script.write_text(child_source, encoding="utf-8")
            child_script.chmod(0o600)
            fixture_dir = self.artifacts / "private-fixtures"
            fixture_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
            fixture_copy = fixture_dir / child_script.name
            fixture_copy.write_text(child_source, encoding="utf-8")
            fixture_copy.chmod(0o600)
            write_json(fixture_dir / "owned-tree-child.json", {
                "workspace_script": str(child_script),
                "artifact_copy": str(fixture_copy.relative_to(self.artifacts)),
                "sha256": hashlib.sha256(child_source.encode("utf-8")).hexdigest(),
            })
            self.tool_markers.update({"tree_started": marker, "tree_parent": parent_file,
                                      "tree_child": child_file,
                                      "tree_child_script": child_script})
            command = (
                f"printf 'started\\n' >> {shlex.quote(str(marker))}; "
                f"printf '%s\\n' \"$$\" > {shlex.quote(str(parent_file))}; "
                f"{shlex.quote(sys.executable)} {shlex.quote(str(child_script))} & child=$!; "
                f"printf '%s\\n' \"$child\" > {shlex.quote(str(child_file))}; "
                "wait \"$child\""
            )
            self.tool_commands[kind] = command
            return "cancel-tree-tool-1", command
        raise ProbeError(f"unsupported tool-call kind {kind!r}")

    def tool_request_text(self, kind: str) -> str:
        try:
            return self.tool_commands[kind]
        except KeyError as error:
            raise ProbeError(f"no recorded command for tool request kind {kind!r}") from error

    def stream_forever(self, handler: http.server.BaseHTTPRequestHandler,
                       request_id: int, kind: str) -> None:
        prefix = "P" if kind == "paced-stream" else "B"
        index = 0
        connection = handler.connection
        while True:
            if kind == "paced-stream":
                chunks = [f"{prefix}{index:06d} "]
            else:
                chunks = [f"{prefix}{offset:06d} " for offset in range(index, index + 128)]
            wire = b"".join(self.frame(request_id, {"content": chunk}, None) for chunk in chunks)
            try:
                handler.wfile.write(wire)
                handler.wfile.flush()
            except (BrokenPipeError, ConnectionResetError, OSError) as error:
                self.record_disconnect(request_id, f"write-{type(error).__name__}", error)
                return
            self.retain_sse(request_id, wire)
            now = time.monotonic()
            with self.lock:
                stream = self.streams[request_id]
                stream["chunks_sent"] = index + len(chunks)
                stream["text_sent"] = str(stream["text_sent"]) + "".join(chunks)
                stream["first_chunk_monotonic"] = stream["first_chunk_monotonic"] or now
                stream["last_chunk_monotonic"] = now
                self.flush_requests_locked()
            index += len(chunks)
            readable, _writable, exceptional = select.select([connection], [], [connection], 0.02)
            if exceptional:
                self.record_disconnect(request_id, "socket-exception", None)
                return
            if readable:
                try:
                    data = connection.recv(1, socket.MSG_PEEK)
                except (ConnectionResetError, BrokenPipeError) as error:
                    self.record_disconnect(request_id, f"reset-{type(error).__name__}", error)
                    return
                except OSError as error:
                    if error.errno in {54, 57, 104, 107}:
                        self.record_disconnect(request_id, f"socket-error-{error.errno}", error)
                        return
                    self.fail(f"could not inspect stream peer {request_id}: {error}")
                    return
                if data == b"":
                    self.record_disconnect(request_id, "peer-eof", None)
                    return
                self.fail(f"unexpected client data while stream {request_id} was open")
                return

    def fail(self, error: str) -> None:
        with self.lock:
            self.errors.append(error)
            self.flush_requests_locked()

    def flush_requests_locked(self) -> None:
        write_json(self.artifacts / "model.json", {
            "requests": self.requests,
            "streams": self.streams,
            "completed": sorted(self.completed),
            "disconnects": self.disconnects,
            "errors": self.errors,
        })

    def flush_requests(self) -> None:
        with self.lock:
            self.flush_requests_locked()

    def retain_sse(self, request_id: int, data: bytes) -> None:
        path = self.artifacts / f"response-{request_id:03d}.sse"
        with path.open("ab") as stream:
            stream.write(data)
            stream.flush()

    def record_disconnect(self, request_id: int, kind: str, error: OSError | None) -> None:
        with self.lock:
            self.disconnects[request_id] = {
                "kind": kind,
                "observed_at_monotonic": time.monotonic(),
                "error": None if error is None else f"{type(error).__name__}: {error}",
            }
            self.flush_requests_locked()

    def mark_completed(self, request_id: int) -> None:
        with self.lock:
            self.completed.add(request_id)
            self.flush_requests_locked()

    def start(self) -> int:
        if self._started:
            assert self.port is not None
            return self.port
        self.thread.start()
        self._started = True
        self.port = int(self.httpd.server_address[1])
        return self.port

    def close(self) -> None:
        if self._started:
            self.httpd.shutdown()
        self.httpd.server_close()
        if self._started:
            self.thread.join(timeout=2)
        self.flush_requests()

    def request_count(self) -> int:
        with self.lock:
            return len(self.requests)

    def stream_state(self, request_id: int) -> dict[str, object]:
        with self.lock:
            return {
                "stream": dict(self.streams.get(request_id, {})),
                "disconnect": self.disconnects.get(request_id),
                "completed": request_id in self.completed,
                "errors": list(self.errors),
            }

    def wait_request(self, count: int, timeout: float) -> dict[str, object]:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            with self.lock:
                if self.errors:
                    raise ProbeError(f"model transport error: {self.errors}")
                if len(self.requests) >= count:
                    request = dict(self.requests[count - 1])
                    if not request["authorization_matches_synthetic"]:
                        raise ProbeError(f"request {count} did not use the synthetic credential")
                    return request
            time.sleep(POLL_SECONDS)
        raise TimeoutError(f"provider request {count} was not received")

    def wait_disconnect(self, request_id: int, timeout: float) -> dict[str, object]:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            state = self.stream_state(request_id)
            if state["disconnect"] is not None:
                return dict(state["disconnect"])
            if state["errors"]:
                raise ProbeError(f"model transport error while waiting for disconnect: {state['errors']}")
            time.sleep(POLL_SECONDS)
        raise TimeoutError(f"provider request {request_id} did not observe client disconnect")


class CancellationRun:
    def __init__(self, artifacts: pathlib.Path, server_bin: pathlib.Path,
                 wezterm_bin: pathlib.Path, pluto_bin: pathlib.Path, timeout: float,
                 minimum_burst_chunks: int):
        self.artifacts = artifacts
        self.server_bin = server_bin
        self.wezterm_bin = wezterm_bin
        self.pluto_bin = pluto_bin
        self.timeout = timeout
        self.minimum_burst_chunks = minimum_burst_chunks
        self.model = CancellationModel(artifacts)
        self.phase: run_process.ProcessRun | None = None
        self.shared_state_root: pathlib.Path | None = None
        self.contract_failures: list[dict[str, object]] = []
        self.observations: list[dict[str, object]] = []
        self.expected_entries: list[tuple[str, str, str, str | None]] = []
        self.latest_full_entries: list[tuple[object, ...]] = []
        self.session_id: str | None = None
        self.owned_process_tree: dict[str, object] | None = None
        self.cleanup_receipts: list[dict[str, object]] = []
        self.case_outcomes: list[dict[str, object]] = []

    def record(self, stage: str, contract: str, detail: object) -> None:
        entry = {"stage": stage, "contract": contract, "detail": detail}
        self.contract_failures.append(entry)
        write_json(self.artifacts / "contract-failures.json", self.contract_failures)

    def retain_case_outcome(self, outcome: dict[str, object]) -> dict[str, object]:
        self.case_outcomes.append(outcome)
        write_json(self.artifacts / "case-outcomes.json", self.case_outcomes)
        return outcome

    def retain_sources(self) -> None:
        names = (
            "run_cancellation.py", "run_process.py", "process_config.lua",
            "process_supervisor.py", "run_fidelity.py", "run_comparison.py",
        )
        source_dir = self.artifacts / "source"
        source_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
        records: list[dict[str, object]] = []
        for name in names:
            source = HERE / name
            destination = source_dir / name
            shutil.copy2(source, destination)
            records.append({
                "name": name,
                "source_path": str(source),
                "artifact_copy": str(destination.relative_to(self.artifacts)),
                "sha256": hashlib.sha256(destination.read_bytes()).hexdigest(),
            })
        binaries = []
        for label, binary in (("server", self.server_bin), ("wezterm", self.wezterm_bin),
                              ("pluto", self.pluto_bin)):
            binaries.append({"name": label, "path": str(binary), "sha256": sha256_file(binary)})
        write_json(self.artifacts / "source-manifest.json", {
            "python": sys.version,
            "files": records,
            "executables": binaries,
        })

    def physical(self, stage: str) -> tuple[dict[str, object], list[str], list[str]]:
        if self.phase is None:
            raise ProbeError("process phase is not initialized")
        deadline = time.monotonic() + 0.5
        last_error: Exception | None = None
        while time.monotonic() < deadline:
            try:
                snapshot, identity = self.phase.snapshot()
                break
            except (FileNotFoundError, run_process.SnapshotRace) as error:
                last_error = error
                time.sleep(POLL_SECONDS)
        else:
            raise ProbeError(f"{stage}: no complete atomic capture: {last_error}")
        neutral, history, screen = self.phase.projection(snapshot, (80, 24), stage)
        event = {
            "stage": stage,
            "generation": snapshot["generation"],
            "file_identity": list(identity),
            "observed_at_monotonic": time.monotonic(),
            "projection": neutral,
            "history_rows": history,
            "screen_rows": screen,
            "raw_sha256": hashlib.sha256(str(snapshot["raw_escapes"]).encode("utf-8")).hexdigest(),
            "vendor": {key: snapshot[key] for key in (
                "columns", "viewport_rows", "scrollback_rows", "physical_top", "scrollback_top",
                "capture_top", "cursor_stable_x", "cursor_stable_y", "cursor_visibility",
            )},
        }
        self.observations.append(event)
        write_json(self.artifacts / "observations.json", self.observations)
        return snapshot, history, screen

    def wait_progress(self, kind: str, request_id: int) -> list[dict[str, object]]:
        if self.phase is None:
            raise ProbeError("process phase is not initialized")
        prefix = "P" if kind == "paced" else "B"
        min_chunks = 20 if kind == "paced" else self.minimum_burst_chunks
        deadline = time.monotonic() + min(self.timeout, 8.0)
        samples: list[dict[str, object]] = []
        last_generation = -1
        while time.monotonic() < deadline:
            snapshot, history, screen = self.physical(f"{kind}-streaming-progress")
            generation = int(snapshot["generation"])
            if generation != last_generation:
                last_generation = generation
                text = "\n".join(screen)
                visible = [int(match.group(1)) for match in re.finditer(prefix + r"(\d{6})", text)]
                state = self.model.stream_state(request_id)["stream"]
                sample = {
                    "generation": generation,
                    "visible_token_count": len(visible),
                    "visible_min_token": min(visible) if visible else None,
                    "visible_max_token": max(visible) if visible else None,
                    "provider_chunks_sent": state.get("chunks_sent", 0),
                    "provider_text_bytes_sent": len(str(state.get("text_sent", "")).encode("utf-8")),
                    "provider_last_send_monotonic": state.get("last_chunk_monotonic"),
                    "captured_at_monotonic": time.monotonic(),
                    "screen_rows": screen,
                    "visible_token_ids": sorted({
                        f"{prefix}{int(match.group(1)):06d}"
                        for match in re.finditer(prefix + r"(\d{6})", text)
                    }),
                    "history_row_count": len(history),
                }
                samples.append(sample)
                write_json(self.artifacts / f"{kind}-progress.json", samples)
                state = self.model.stream_state(request_id)
                if state["disconnect"] is not None or state["completed"]:
                    self.record(f"{kind}-progress", "provider-stream-remains-open", state)
                    break
                visible_maxes = [item["visible_max_token"] for item in samples
                                 if item["visible_max_token"] is not None]
                sent_values = [int(item["provider_chunks_sent"]) for item in samples]
                sent_increasing = any(right > left for left, right in zip(sent_values, sent_values[1:]))
                visible_increasing = any(right > left for left, right in zip(visible_maxes, visible_maxes[1:]))
                if (len(samples) >= 4 and int(sample["provider_chunks_sent"]) >= min_chunks
                        and sent_increasing and visible_increasing):
                    break
            time.sleep(POLL_SECONDS)
        visible_maxes = [item["visible_max_token"] for item in samples
                         if item["visible_max_token"] is not None]
        sent_values = [int(item["provider_chunks_sent"]) for item in samples]
        if len(samples) < 3 or not any(right > left for left, right in zip(sent_values, sent_values[1:])):
            self.record(f"{kind}-progress", "provider-progress-across-distinct-native-captures", {
                "samples": samples,
            })
        if len(visible_maxes) < 2 or not any(right > left for left, right in zip(visible_maxes, visible_maxes[1:])):
            self.record(f"{kind}-progress", "visible-progress-across-distinct-native-captures", {
                "samples": samples,
            })
        if kind == "bursty" and samples and int(samples[-1]["provider_chunks_sent"]) < min_chunks:
            self.record(f"{kind}-progress", "sustained-burst-pressure-before-escape", {
                "minimum_chunks": min_chunks, "actual": samples[-1]["provider_chunks_sent"],
            })
        stream_state = self.model.stream_state(request_id)
        if stream_state["disconnect"] is not None or stream_state["completed"]:
            self.record(f"{kind}-progress", "no-hold-or-completion-before-escape", stream_state)
        return samples

    @staticmethod
    def has_composer(screen: list[str], width: int) -> bool:
        expected = run_process.ProcessRun.composer_rows(width)
        return any(screen[index:index + 3] == expected for index in range(max(0, len(screen) - 2)))

    @staticmethod
    def has_busy(screen: list[str]) -> bool:
        return any(f"{glyph} writing" in row for row in screen for glyph in "◇◈◆")

    def wait_idle(self, stage: str, timeout: float, *, required_text: str | tuple[str, ...],
                  minimum_notice_count: int) -> tuple[dict[str, object], list[str], list[str], float, float]:
        if self.phase is None:
            raise ProbeError("process phase is not initialized")
        deadline = time.monotonic() + timeout
        first_idle: float | None = None
        first_idle_capture: dict[str, object] | None = None
        last_generation = -1
        prior: tuple[object, ...] | None = None
        stable: list[tuple[dict[str, object], list[str], list[str], tuple[int, int, int], tuple[object, ...]]] = []
        while time.monotonic() < deadline:
            try:
                snapshot, identity = self.phase.snapshot()
            except (FileNotFoundError, run_process.SnapshotRace):
                time.sleep(POLL_SECONDS)
                continue
            generation = int(snapshot["generation"])
            if generation <= last_generation:
                time.sleep(POLL_SECONDS)
                continue
            last_generation = generation
            if (int(snapshot["columns"]), int(snapshot["viewport_rows"])) != (80, 24):
                time.sleep(POLL_SECONDS)
                continue
            neutral, history, screen = self.phase.projection(snapshot, (80, 24), stage)
            rows = [*history, *screen]
            matches = [index for index in range(max(0, len(screen) - 2))
                       if screen[index:index + 3] == run_process.ProcessRun.composer_rows(80)]
            cursor = {
                "x": int(snapshot["cursor_stable_x"]),
                "y": int(snapshot["cursor_stable_y"]) - int(snapshot["physical_top"]),
                "visible": snapshot["cursor_visibility"] == "Visible",
            }
            cursor_ready = len(matches) == 1 and cursor == {"x": 4, "y": matches[0] + 1, "visible": True}
            all_text = "\n".join(rows)
            required_texts = (required_text,) if isinstance(required_text, str) else required_text
            if (not cursor_ready or self.has_busy(screen)
                    or any("Cancelling" in row for row in screen)
                    or all_text.count(INTERRUPTION_NOTICE) < minimum_notice_count
                    or not any(text in all_text for text in required_texts)):
                prior = None
                stable.clear()
                time.sleep(POLL_SECONDS)
                continue
            now = time.monotonic()
            if first_idle is None:
                first_idle = now
                first_idle_capture = {
                    "generation": generation,
                    "file_identity": list(identity),
                    "raw_sha256": hashlib.sha256(
                        str(snapshot["raw_escapes"]).encode("utf-8")
                    ).hexdigest(),
                }
            projection = (tuple(history), tuple(screen), json.dumps(neutral, sort_keys=True))
            if projection == prior:
                stable.append((snapshot, history, screen, identity, projection))
            else:
                prior = projection
                stable = [(snapshot, history, screen, identity, projection)]
            if len(stable) >= 3:
                selected = stable[-1]
                self.phase.crosscheck_cli_cursor(selected[0], (80, 24), stage)
                checkpoints_path = self.phase.artifacts / "checkpoints.json"
                checkpoints = json.loads(checkpoints_path.read_text(encoding="utf-8")) if checkpoints_path.exists() else []
                checkpoints.append({
                    "stage": stage,
                    "capture_generations": [int(item[0]["generation"]) for item in stable[-3:]],
                    "file_identities": [list(item[3]) for item in stable[-3:]],
                    "projection": neutral,
                    "stable_projection_sha256": hashlib.sha256(repr(projection).encode("utf-8")).hexdigest(),
                    "first_idle_monotonic": first_idle,
                    "first_idle_capture": first_idle_capture,
                    "stable_monotonic": now,
                })
                write_json(checkpoints_path, checkpoints)
                if first_idle_capture is not None:
                    selected[0]["first_idle_capture"] = first_idle_capture
                return selected[0], selected[1], selected[2], first_idle, now
            time.sleep(POLL_SECONDS)
        raise TimeoutError(f"{stage}: idle editable composer did not stabilize; latest generation={last_generation}")

    def database(self, stage: str) -> list[tuple[str, str, str, str | None]]:
        if self.phase is None or self.phase.state_root is None:
            raise ProbeError("database observation has no isolated state root")
        database = self.phase.state_root / "home" / ".pluto" / "pluto.db"
        if not database.is_file():
            raise ProbeError(f"isolated database missing at {stage}: {database}")
        backup = self.artifacts / f"{stage}.sqlite"
        source = sqlite3.connect(f"file:{database}?mode=ro", uri=True, timeout=3)
        destination: sqlite3.Connection | None = None
        try:
            rows = source.execute(
                "SELECT role, content, entry_kind, interruption_cause FROM messages ORDER BY id"
            ).fetchall()
            full_rows = source.execute(
                "SELECT role, content, tool_call_id, tool_calls_json, tool_status, entry_kind, interruption_cause "
                "FROM messages ORDER BY id"
            ).fetchall()
            sessions = source.execute("SELECT session_id, workspace FROM sessions ORDER BY rowid").fetchall()
            states = source.execute("SELECT session_id, state_json FROM agent_states ORDER BY session_id").fetchall()
            destination = sqlite3.connect(backup)
            source.backup(destination)
        finally:
            if destination is not None:
                destination.close()
            source.close()
        entries = [(str(role), str(content), str(kind), cause) for role, content, kind, cause in rows]
        self.latest_full_entries = [tuple(row) for row in full_rows]
        expected_workspace = str(self.phase.state_root / "workspace")
        if len(sessions) != 1:
            self.record(stage, "single-isolated-session", {"sessions": sessions})
        elif self.session_id is None:
            self.session_id = str(sessions[0][0])
        elif str(sessions[0][0]) != self.session_id:
            self.record(stage, "stable-session-identity", {
                "expected": self.session_id, "actual": sessions,
            })
        if len(sessions) == 1 and pathlib.Path(str(sessions[0][1])).resolve() != pathlib.Path(expected_workspace).resolve():
            self.record(stage, "isolated-workspace-identity", {
                "expected": expected_workspace, "actual": sessions[0][1],
            })
        decoded_states: list[dict[str, object]] = []
        for session_id, serialized in states:
            try:
                decoded = json.loads(serialized)
            except (ValueError, TypeError):
                decoded = serialized
            decoded_states.append({"session_id": session_id, "serialized": serialized, "decoded": decoded})
        if (len(decoded_states) != 1 or self.session_id is None
                or decoded_states[0]["session_id"] != self.session_id
                or decoded_states[0]["decoded"] != "Idle"):
            self.record(stage, "persisted-agent-state-idle", decoded_states)
        write_json(self.artifacts / f"{stage}-database.json", {
            "database_path": str(database), "backup": backup.name,
            "backup_sha256": hashlib.sha256(backup.read_bytes()).hexdigest(),
            "entries": entries, "full_entries": full_rows,
            "sessions": sessions, "agent_states": decoded_states,
        })
        return entries

    def assert_entries(self, stage: str, actual: list[tuple[str, str, str, str | None]],
                       expected: list[tuple[str, str, str, str | None]]) -> None:
        if actual != expected:
            self.record(stage, "exact-persisted-role-content-kind-cause-sequence", {
                "expected": expected, "actual": actual,
            })

    def capture_approval(self, stage: str) -> tuple[dict[str, object], list[str], list[str]]:
        if self.phase is None:
            raise ProbeError("approval capture has no process phase")
        def ready(rows: list[str], _snapshot: dict[str, object]) -> bool:
            screen = rows[-24:]
            joined = "\n".join(screen)
            return "Run this command?" in joined and "▸ 1. Approve once" in joined

        snapshot, history, screen = self.phase.capture_until(
            stage, ready, timeout=self.timeout, expected_size=(80, 24),
        )
        joined = "\n".join(screen)
        expected_composer = run_process.ProcessRun.composer_rows(80)
        composer_offsets = [index for index in range(max(0, len(screen) - 2))
                            if screen[index:index + 3] == expected_composer]
        cursor = {
            "x": int(snapshot["cursor_stable_x"]),
            "y": int(snapshot["cursor_stable_y"]) - int(snapshot["physical_top"]),
            "visible": snapshot["cursor_visibility"] == "Visible",
        }
        if joined.count("Run this command?") != 1:
            self.record(stage, "one-visible-approval-heading", {"screen": screen})
        if joined.count("▸ 1. Approve once") != 1:
            self.record(stage, "default-allow-once-selection-visible", {"screen": screen})
        if composer_offsets:
            self.record(stage, "approval-modal-disables-composer", {
                "composer_offsets": composer_offsets, "screen": screen,
            })
        if cursor != {"x": 79, "y": 23, "visible": True}:
            self.record(stage, "approval-modal-visible-cursor-anchor", {
                "expected": {"x": 79, "y": 23, "visible": True}, "actual": cursor,
            })
        if any("Run this command?" in row for row in history):
            self.record(stage, "approval-modal-not-banked", {"history_rows": history})
        self.phase.write_observation(stage, snapshot, history, screen, {
            "approval_heading": "Run this command?",
            "selected_action": "▸ 1. Approve once",
            "provider_request_count": self.model.request_count(),
            "cursor": cursor,
        })
        return snapshot, history, screen

    def process_table(self, stage: str) -> list[dict[str, object]]:
        command = ["/bin/ps", "-axo", "pid=,ppid=,pgid=,stat=,comm="]
        result = subprocess.run(command, capture_output=True, text=True, timeout=5)
        record = {
            "stage": stage,
            "command": command,
            "returncode": result.returncode,
            "stdout": result.stdout,
            "stderr": result.stderr,
            "observed_at_monotonic": time.monotonic(),
        }
        self.cleanup_receipts.append(record)
        write_json(self.artifacts / "process-tree-ps.json", self.cleanup_receipts)
        if result.returncode != 0:
            raise ProbeError(f"owned process inspection returned {result.returncode}: {result.stderr}")
        processes: list[dict[str, object]] = []
        for line in result.stdout.splitlines():
            fields = line.split(None, 4)
            if len(fields) != 5:
                continue
            pid, ppid, pgid = (int(fields[index]) for index in range(3))
            processes.append({"pid": pid, "ppid": ppid, "pgid": pgid,
                              "state": fields[3], "command": fields[4]})
        return processes

    def group_members(self, stage: str, pgid: int) -> list[dict[str, object]]:
        return [process for process in self.process_table(stage) if process["pgid"] == pgid]

    def process_identity(self, stage: str, pid: int) -> dict[str, object] | None:
        command = ["/bin/ps", "-p", str(pid), "-o", "lstart=,command="]
        result = subprocess.run(command, capture_output=True, text=True, timeout=5)
        record = {
            "stage": stage,
            "command": command,
            "pid": pid,
            "returncode": result.returncode,
            "stdout": result.stdout,
            "stderr": result.stderr,
            "observed_at_monotonic": time.monotonic(),
        }
        self.cleanup_receipts.append(record)
        write_json(self.artifacts / "process-tree-ps.json", self.cleanup_receipts)
        if result.returncode != 0:
            raise ProbeError(f"owned process identity inspection returned {result.returncode}: {result.stderr}")
        lines = [line.strip() for line in result.stdout.splitlines() if line.strip()]
        if not lines:
            return None
        match = re.fullmatch(
            r"(?P<started>[A-Za-z]{3} [A-Za-z]{3}\s+\d{1,2} \d{2}:\d{2}:\d{2} \d{4})\s+(?P<command>.+)",
            lines[0],
        )
        if match is None:
            raise ProbeError(f"owned process identity output was not understood for PID {pid}: {lines[0]!r}")
        return {"pid": pid, "started": match.group("started"),
                "command_line": match.group("command")}

    def wait_tree_started(self, stage: str, timeout: float) -> dict[str, object]:
        if self.phase is None:
            raise ProbeError("process tree observation has no phase")
        paths = self.model.tool_markers
        required = ("tree_started", "tree_parent", "tree_child")
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if all(paths[name].is_file() for name in required):
                break
            time.sleep(POLL_SECONDS)
        else:
            raise TimeoutError("approved shell did not create its private process identity receipts")
        parent_pid = int(paths["tree_parent"].read_text(encoding="ascii").strip())
        child_pid = int(paths["tree_child"].read_text(encoding="ascii").strip())
        if parent_pid <= 1 or child_pid <= 1 or parent_pid == child_pid:
            raise ProbeError(f"shell produced invalid process identities: parent={parent_pid} child={child_pid}")
        try:
            parent_pgid = os.getpgid(parent_pid)
            child_pgid = os.getpgid(child_pid)
        except ProcessLookupError as error:
            raise ProbeError(f"approved shell process exited before inspection: {error}") from error
        parent_identity = self.process_identity(stage + "-parent-identity", parent_pid)
        child_identity = self.process_identity(stage + "-child-identity", child_pid)
        child_script = paths["tree_child_script"]
        if parent_identity is None or child_identity is None:
            self.record(stage, "owned-process-start-and-command-identities-present", {
                "parent": parent_identity, "child": child_identity,
            })
        elif str(child_script) not in str(child_identity["command_line"]):
            self.record(stage, "child-command-contains-private-workspace-identity", {
                "expected_path": str(child_script), "actual": child_identity,
            })
        self.owned_process_tree = {
            "parent_pid": parent_pid,
            "child_pid": child_pid,
            "pgid": parent_pgid,
            "parent_identity": parent_identity,
            "child_identity": child_identity,
            "workspace": str(self.phase.state_root / "workspace"),
            "marker": str(paths["tree_started"]),
            "parent_pid_file": str(paths["tree_parent"]),
            "child_pid_file": str(paths["tree_child"]),
        }
        members = self.group_members(stage + "-before-escape", parent_pgid)
        by_pid = {int(process["pid"]): process for process in members}
        parent = by_pid.get(parent_pid)
        child = by_pid.get(child_pid)
        if parent_pgid != parent_pid or child_pgid != parent_pgid:
            self.record(stage, "owned-process-group-membership", {
                "parent_pid": parent_pid, "child_pid": child_pid,
                "parent_pgid": parent_pgid, "child_pgid": child_pgid, "members": members,
            })
        if parent is None or child is None or child.get("ppid") != parent_pid:
            self.record(stage, "parent-and-child-live-in-owned-group", {
                "parent": parent, "child": child, "members": members,
            })
        if parent is not None and pathlib.Path(str(parent["command"])).name not in {"sh", "bash"}:
            self.record(stage, "expected-owned-shell-command-identity", parent)
        marker_text = paths["tree_started"].read_text(encoding="utf-8")
        if marker_text != "started\n":
            self.record(stage, "workspace-control-side-effect", {
                "marker": str(paths["tree_started"]), "actual": marker_text,
            })
        receipt = {**self.owned_process_tree, "parent_pgid": parent_pgid,
                   "child_pgid": child_pgid, "members": members,
                   "marker_contents": marker_text, "observed_at_monotonic": time.monotonic()}
        write_json(self.artifacts / "owned-process-tree.json", receipt)
        return receipt

    def verify_tree_exited(self, stage: str, timeout: float) -> bool:
        if self.owned_process_tree is None:
            self.record(stage, "owned-process-identities-were-recorded", None)
            return False
        pgid = int(self.owned_process_tree["pgid"])
        deadline = time.monotonic() + timeout
        latest: list[dict[str, object]] = []
        while time.monotonic() < deadline:
            latest = self.group_members(stage, pgid)
            live = [process for process in latest if "Z" not in str(process["state"])]
            if not live:
                receipt = {"stage": stage, "pgid": pgid, "members": latest,
                           "dead": True, "observed_at_monotonic": time.monotonic()}
                write_json(self.artifacts / f"{stage}-process-group.json", receipt)
                return True
            time.sleep(POLL_SECONDS)
        self.record(stage, "owned-process-group-dead-after-cancel", {
            "pgid": pgid, "members": latest,
        })
        write_json(self.artifacts / f"{stage}-process-group.json", {
            "stage": stage, "pgid": pgid, "members": latest, "dead": False,
        })
        return False

    def group_identity_mismatches(self, stage: str,
                                  members: list[dict[str, object]]) -> list[dict[str, object]]:
        if self.owned_process_tree is None:
            return [{"error": "process identity baseline is absent"}]
        identities = {
            int(self.owned_process_tree[key]["pid"]): self.owned_process_tree[key]
            for key in ("parent_identity", "child_identity")
            if isinstance(self.owned_process_tree.get(key), dict)
        }
        mismatches: list[dict[str, object]] = []
        for member in members:
            pid = int(member["pid"])
            expected = identities.get(pid)
            if expected is None:
                mismatches.append({"member": member, "error": "PID was not in captured ownership set"})
                continue
            actual = self.process_identity(f"{stage}-{pid}", pid)
            if actual is None or any(actual.get(key) != expected.get(key)
                                     for key in ("started", "command_line")):
                mismatches.append({"member": member, "expected": expected, "actual": actual})
        return mismatches

    def cleanup_owned_process_group(self) -> None:
        if self.owned_process_tree is None:
            return
        pgid = int(self.owned_process_tree["pgid"])
        owned = {int(self.owned_process_tree[key]) for key in ("parent_pid", "child_pid")}
        initial = self.group_members("cleanup-before-signal", pgid)
        unknown = [member for member in initial if int(member["pid"]) not in owned]
        identity_mismatches = self.group_identity_mismatches("cleanup-before-signal", initial)
        if unknown or identity_mismatches:
            self.cleanup_receipts.append({
                "operation": "refuse-kill-unverified-process-group",
                "pgid": pgid, "unknown_members": unknown,
                "identity_mismatches": identity_mismatches,
            })
            self.record("cleanup", "do-not-signal-unverified-process-group-members", {
                "unknown_members": unknown, "identity_mismatches": identity_mismatches,
            })
            return
        live = [member for member in initial if "Z" not in str(member["state"])]
        if not live:
            self.cleanup_receipts.append({"operation": "owned-process-group-already-dead",
                                          "pgid": pgid, "members": initial})
            return
        try:
            os.killpg(pgid, signal.SIGTERM)
            self.cleanup_receipts.append({"operation": "terminate-verified-owned-process-group",
                                          "pgid": pgid, "members": initial, "signal": "SIGTERM"})
        except ProcessLookupError:
            self.cleanup_receipts.append({"operation": "owned-process-group-already-exited",
                                          "pgid": pgid, "signal": "SIGTERM"})
        deadline = time.monotonic() + 1.0
        current = initial
        while time.monotonic() < deadline:
            current = self.group_members("cleanup-after-term", pgid)
            if not [member for member in current if "Z" not in str(member["state"])]:
                break
            identity_mismatches = self.group_identity_mismatches("cleanup-before-kill", current)
            if (identity_mismatches
                    or any(int(member["pid"]) not in owned for member in current)):
                self.record("cleanup", "owned-process-group-identity-remains-verifiable", {
                    "members": current, "identity_mismatches": identity_mismatches,
                })
                return
            time.sleep(POLL_SECONDS)
        still_live = [member for member in current if "Z" not in str(member["state"])]
        if still_live:
            try:
                os.killpg(pgid, signal.SIGKILL)
                self.cleanup_receipts.append({"operation": "kill-verified-owned-process-group",
                                              "pgid": pgid, "members": current, "signal": "SIGKILL"})
            except ProcessLookupError:
                self.cleanup_receipts.append({"operation": "owned-process-group-already-exited",
                                              "pgid": pgid, "signal": "SIGKILL"})
        self.verify_tree_exited("cleanup-owned-process-group", 2.0)

    def run_approval_rejection(self) -> dict[str, object]:
        if self.phase is None:
            raise ProbeError("approval scenario has no process phase")
        request_id = self.model.request_count() + 1
        self.phase.send_keys(APPROVAL_PROMPT + "\r", "approval-submit-prompt")
        request = self.model.wait_request(request_id, self.timeout)
        if request.get("kind") != "approval-tool":
            self.record("approval-tool-request", "model-requests-approval-tool", request)
        modal_snapshot, modal_history, modal_screen = self.capture_approval("approval-modal-before-escape")
        command = self.model.tool_markers.get("rejected")
        if command is None:
            raise ProbeError("rejected-tool marker path was not assigned by the model adapter")
        if command.exists():
            self.record("approval-modal-before-escape", "no-tool-side-effect-before-approval", {
                "marker": str(command), "contents": command.read_text(encoding="utf-8", errors="replace"),
            })
        if self.model.request_count() != request_id:
            self.record("approval-modal-before-escape", "no-provider-work-before-approval-key", {
                "expected": request_id, "actual": self.model.request_count(),
            })
        self.phase.send_keys("\x1b", "approval-escape-reject")
        followup_id = request_id + 1
        followup_request: dict[str, object] | None
        try:
            followup_request = self.model.wait_request(followup_id, min(self.timeout, 8.0))
        except TimeoutError as error:
            followup_request = None
            self.record("approval-escape-reject", "rejected-call-starts-one-provider-followup", {
                "error": str(error), "expected_request_count": followup_id,
                "actual_request_count": self.model.request_count(),
            })
        if followup_request is not None:
            self.assert_rejection_context(followup_request, request)
            if followup_request.get("kind") != "approval-followup":
                self.record("approval-followup", "rejection-follows-with-configured-answer", followup_request)
            required = APPROVAL_ACK
        else:
            required = (APPROVAL_ACK, INTERRUPTION_NOTICE)
        idle_snapshot, idle_history, idle_screen, first_idle, stable_idle = self.wait_idle(
            "approval-rejection-idle", self.timeout, required_text=required,
            minimum_notice_count=2,
        )
        all_rows = "\n".join([*idle_history, *idle_screen])
        if followup_request is not None and APPROVAL_ACK not in all_rows:
            self.record("approval-rejection-idle", "rejection-followup-answer-visible", {
                "expected": APPROVAL_ACK, "history": idle_history, "screen": idle_screen,
            })
        if followup_request is not None and followup_id not in self.model.completed:
            self.record("approval-rejection-idle", "rejection-followup-finished", followup_request)
        if command.exists():
            self.record("approval-rejection-idle", "rejected-command-never-executed", {
                "marker": str(command), "contents": command.read_text(encoding="utf-8", errors="replace"),
            })
        expected_count = followup_id if followup_request is not None else request_id
        if self.model.request_count() != expected_count:
            self.record("approval-rejection-idle", "exact-provider-request-count", {
                "expected": expected_count, "actual": self.model.request_count(),
            })
        details = self.database("approval-rejection-idle")
        tool_id = "cancel-approval-tool-1"
        expected = [
            *self.expected_entries,
            ("user", APPROVAL_PROMPT, "message", None),
            ("assistant", "", "message", None),
            ("tool", "user denied host execution", "message", None),
        ]
        if followup_request is not None:
            expected.append(("assistant", APPROVAL_ACK, "message", None))
        entries = details
        self.assert_entries("approval-rejection-idle", entries, expected)
        self.expected_entries = expected
        receipt_path = self.artifacts / "approval-rejection-idle-database.json"
        receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
        full_entries = receipt["full_entries"]
        call_rows = [row for row in full_entries if row[0] == "assistant" and row[3] is not None]
        result_rows = [row for row in full_entries
                       if row[0] == "tool" and row[2] == tool_id]
        if len(call_rows) != 1:
            self.record("approval-rejection-idle", "one-persisted-bash-tool-call", call_rows)
        else:
            try:
                calls = json.loads(call_rows[0][3])
            except (ValueError, TypeError):
                calls = None
            if not isinstance(calls, list) or len(calls) != 1 or calls[0] != {
                    "id": tool_id, "name": "bash",
                    "args": json.dumps({"command": self.model.tool_request_text("approval-tool"),
                                        "execution": "host"}, separators=(",", ":")),
            }:
                self.record("approval-rejection-idle", "persisted-tool-call-matches-wire-request", {
                    "expected_id": tool_id, "actual": calls,
                })
        if len(result_rows) != 1 or result_rows[0][1] != "user denied host execution" \
                or result_rows[0][4] != "err" or result_rows[0][6] is not None:
            self.record("approval-rejection-idle", "typed-host-approval-denial-result", result_rows)
        self.phase.write_observation("approval-rejection-idle", idle_snapshot,
                                     idle_history, idle_screen, {
                                         "request": request,
                                         "followup_request": followup_request,
                                         "marker_exists": command.exists(),
                                         "first_idle_monotonic": first_idle,
                                         "stable_idle_monotonic": stable_idle,
                                     })
        self.no_followup_window("approval-rejection-no-extra-request",
                                expected_request_count=expected_count,
                                duration=0.8, required_notice_count=2)
        return {
            "stage": "approval-rejection",
            "approval_request_id": request_id,
            "followup_request_id": followup_id if followup_request is not None else None,
            "modal_geometry": [80, 24],
            "modal_capture_generation": modal_snapshot["generation"],
            "marker_created": command.exists(),
            "request_count": self.model.request_count(),
            "first_idle_monotonic": first_idle,
            "stable_idle_monotonic": stable_idle,
        }

    def assert_rejection_context(self, followup: dict[str, object], original: dict[str, object]) -> None:
        messages = followup.get("messages", [])
        original_messages = original.get("messages", [])
        original_assistant_calls = [message for message in original_messages
                                    if message.get("role") == "assistant"
                                    and message.get("tool_calls")]
        expected_call_id = "cancel-approval-tool-1"
        result_messages = [message for message in messages if message.get("role") == "tool"]
        expected_users = [message.get("content") for message in messages if message.get("role") == "user"]
        if expected_users[-1:] != [APPROVAL_PROMPT]:
            self.record("approval-followup", "same-user-turn-context", expected_users)
        if not any(message.get("tool_call_id") == expected_call_id
                   and message.get("content") == "user denied host execution"
                   for message in result_messages):
            self.record("approval-followup", "provider-sees-rejected-tool-result", result_messages)
        calls = [call for message in messages if message.get("role") == "assistant"
                 for call in message.get("tool_calls", [])]
        if not any(call.get("id") == expected_call_id and call.get("function", {}).get("name") == "bash"
                   for call in calls):
            self.record("approval-followup", "provider-sees-original-tool-call", {
                "original_calls": original_assistant_calls, "followup_calls": calls,
            })

    def capture_live_tool(self, stage: str, expected_request_count: int) -> list[dict[str, object]]:
        if self.phase is None:
            raise ProbeError("active tool capture has no process phase")
        deadline = time.monotonic() + self.timeout
        last_generation = -1
        samples: list[dict[str, object]] = []
        while time.monotonic() < deadline and len(samples) < 3:
            snapshot, history, screen = self.physical(stage)
            generation = int(snapshot["generation"])
            if generation <= last_generation:
                time.sleep(POLL_SECONDS)
                continue
            last_generation = generation
            rows = [*history, *screen]
            running = any("Running" in row for row in screen)
            approval_open = any("Run this command?" in row for row in screen)
            composer = self.has_composer(screen, 80)
            request_count = self.model.request_count()
            members = []
            if self.owned_process_tree is not None:
                members = self.group_members(stage + f"-ps-{generation}",
                                             int(self.owned_process_tree["pgid"]))
            sample = {
                "generation": generation,
                "observed_at_monotonic": time.monotonic(),
                "running_status_visible": running,
                "approval_modal_visible": approval_open,
                "composer_present": composer,
                "provider_request_count": request_count,
                "process_group_members": members,
                "history_rows": history,
                "screen_rows": screen,
                "raw_sha256": hashlib.sha256(str(snapshot["raw_escapes"]).encode("utf-8")).hexdigest(),
                "file_identity": self.observations[-1]["file_identity"],
            }
            samples.append(sample)
            if request_count != expected_request_count or not running or approval_open:
                self.record(stage, "approved-tool-remains-active-without-followup", sample)
            time.sleep(POLL_SECONDS)
        if len(samples) < 3:
            self.record(stage, "three-distinct-active-tool-captures", samples)
        write_json(self.artifacts / f"{stage}.json", samples)
        return samples

    def run_approved_tree_cancel(self) -> dict[str, object]:
        if self.phase is None:
            raise ProbeError("process tree scenario has no phase")
        request_id = self.model.request_count() + 1
        self.phase.send_keys(TREE_PROMPT + "\r", "tree-submit-prompt")
        request = self.model.wait_request(request_id, self.timeout)
        if request.get("kind") != "active-tree-tool":
            self.record("tree-tool-request", "model-requests-cancellable-host-tool", request)
        modal_snapshot, _modal_history, _modal_screen = self.capture_approval(
            "tree-approval-modal-before-allow",
        )
        marker = self.model.tool_markers.get("tree_started")
        if marker is None:
            raise ProbeError("approved process-tree marker was not configured")
        if marker.exists():
            self.record("tree-approval-modal-before-allow", "tool-has-not-run-before-approval", {
                "marker": str(marker), "contents": marker.read_text(encoding="utf-8", errors="replace"),
            })
        if self.model.request_count() != request_id:
            self.record("tree-approval-modal-before-allow", "no-provider-work-before-approval-key", {
                "expected": request_id, "actual": self.model.request_count(),
            })
        self.phase.send_keys("1", "tree-approve-once-key")
        tree_receipt = self.wait_tree_started("tree-process-started", self.timeout)
        running_samples = self.capture_live_tool("tree-process-running", request_id)
        if self.model.request_count() != request_id:
            self.record("tree-process-running", "provider-does-not-run-ahead-of-active-tool", {
                "expected": request_id, "actual": self.model.request_count(),
            })
        escape_started = time.monotonic()
        self.phase.send_keys("\x1b", "tree-escape-cancel")
        escape_finished = time.monotonic()
        idle_snapshot, idle_history, idle_screen, first_idle, stable_idle = self.wait_idle(
            "tree-cancelled-idle", self.timeout, required_text=INTERRUPTION_NOTICE,
            minimum_notice_count=3,
        )
        tree_dead = self.verify_tree_exited("tree-cancelled-idle", 2.0)
        if not tree_dead:
            self.cleanup_owned_process_group()
        if self.model.request_count() != request_id:
            self.record("tree-cancelled-idle", "cancellation-starts-no-provider-followup", {
                "expected": request_id, "actual": self.model.request_count(),
            })
        entries = self.database("tree-cancelled-idle")
        tool_id = "cancel-tree-tool-1"
        expected = [
            *self.expected_entries,
            ("user", TREE_PROMPT, "message", None),
            ("assistant", "", "message", None),
            ("tool", "", "tool_cancelled", "user_cancellation"),
            ("system", "", "turn_interrupted", "user_cancellation"),
        ]
        self.assert_entries("tree-cancelled-idle", entries, expected)
        self.expected_entries = expected
        db_receipt = json.loads((self.artifacts / "tree-cancelled-idle-database.json").read_text(encoding="utf-8"))
        full_entries = db_receipt["full_entries"]
        calls = []
        for row in full_entries:
            if row[0] != "assistant" or row[3] is None:
                continue
            try:
                decoded = json.loads(row[3])
            except (ValueError, TypeError):
                continue
            calls.extend((row, item) for item in decoded if isinstance(item, dict))
        matching_calls = [(row, call) for row, call in calls if call.get("id") == tool_id]
        if len(matching_calls) != 1:
            self.record("tree-cancelled-idle", "one-persisted-tree-tool-call", matching_calls)
        else:
            _row, call = matching_calls[0]
            expected_args = {"command": self.model.tool_request_text("active-tree-tool"),
                             "execution": "host"}
            try:
                actual_args = json.loads(call.get("args", ""))
            except (ValueError, TypeError):
                actual_args = None
            if call.get("name") != "bash" or actual_args != expected_args:
                self.record("tree-cancelled-idle", "persisted-host-command-matches-request", {
                    "expected": expected_args, "actual_name": call.get("name"),
                    "actual_args": actual_args,
                })
        cancelled_rows = [row for row in full_entries
                          if row[0] == "tool" and row[2] == tool_id and row[5] == "tool_cancelled"]
        if (len(cancelled_rows) != 1 or cancelled_rows[0][1] != ""
                or cancelled_rows[0][6] != "user_cancellation"):
            self.record("tree-cancelled-idle", "typed-tool-cancelled-record", cancelled_rows)
        success_rows = [row for row in full_entries
                        if row[0] == "tool" and row[2] == tool_id and row[4] == "ok"]
        if success_rows:
            self.record("tree-cancelled-idle", "no-late-successful-tool-result", success_rows)
        self.phase.write_observation("tree-cancelled-idle", idle_snapshot,
                                     idle_history, idle_screen, {
                                         "request": request,
                                         "tool_process_tree": tree_receipt,
                                         "running_captures": len(running_samples),
                                         "process_group_dead": tree_dead,
                                         "escape_started_monotonic": escape_started,
                                         "escape_cli_finished_monotonic": escape_finished,
                                         "first_idle_monotonic": first_idle,
                                         "stable_idle_monotonic": stable_idle,
                                         "provider_request_count": self.model.request_count(),
                                     })
        no_followup = self.no_followup_window(
            "tree-cancelled-no-followup", expected_request_count=request_id,
            duration=0.8, required_notice_count=3,
        )
        return {
            "stage": "approved-tree-cancellation",
            "tool_request_id": request_id,
            "tool_id": tool_id,
            "modal_generation": modal_snapshot["generation"],
            "parent_pid": tree_receipt["parent_pid"],
            "child_pid": tree_receipt["child_pid"],
            "pgid": tree_receipt["pgid"],
            "process_group_dead": tree_dead,
            "running_capture_count": len(running_samples),
            "provider_request_count": self.model.request_count(),
            "first_idle_monotonic": first_idle,
            "stable_idle_monotonic": stable_idle,
            "no_followup_capture_count": len(no_followup["observations"]),
        }

    def exit_cleanly(self, label: str = "final-exit") -> dict[str, object]:
        if self.phase is None or self.phase.runtime_root is None:
            raise ProbeError("clean exit has no private process runtime")
        runtime = self.phase.runtime_root
        pid_path = runtime / "pluto.pid"
        status_path = runtime / "process-status.json"
        pid = int(pid_path.read_text(encoding="ascii").strip())
        self.phase.send_keys("\x03", f"{label}-first-ctrl-c")
        confirmation, history, screen = self.phase.capture_until(
            f"{label}-confirmation",
            lambda rows, _snapshot: any(
                "Press Ctrl+C again to exit" in row for row in rows[-24:]
            ),
            timeout=self.timeout, expected_size=(80, 24),
        )
        self.phase.write_observation(f"{label}-confirmation", confirmation,
                                     history, screen, {"pluto_pid": pid})
        self.phase.send_keys("\x03", f"{label}-second-ctrl-c")
        deadline = time.monotonic() + self.timeout
        status: dict[str, object] | None = None
        while time.monotonic() < deadline:
            if status_path.is_file():
                status = json.loads(status_path.read_text(encoding="utf-8"))
                if not run_process.ProcessRun.process_alive(pid):
                    break
            time.sleep(POLL_SECONDS)
        if status is None:
            self.record(label, "supervisor-records-process-status", None)
        elif status.get("returncode") != 0:
            self.record(label, "clean-pluto-returncode", status)
        if run_process.ProcessRun.process_alive(pid):
            self.record(label, "actual-pluto-process-exited", {"pid": pid, "status": status})
        (runtime / "exit-release").write_text(f"release {label}\n", encoding="ascii")
        receipt = {"pid": pid, "status": status,
                   "process_dead": not run_process.ProcessRun.process_alive(pid),
                   "observed_at_monotonic": time.monotonic()}
        write_json(self.artifacts / f"{label}-process-exit.json", receipt)
        return receipt

    def assert_resume_request_context(self, stage: str,
                                      request: dict[str, object],
                                      prior_entries: list[tuple[str, str, str, str | None]]) -> None:
        messages = request.get("messages", [])
        expected_users = [content for role, content, _kind, _cause in prior_entries if role == "user"]
        expected_users.append(RESUME_PROMPT)
        actual_users = [message.get("content") for message in messages if message.get("role") == "user"]
        if actual_users != expected_users:
            self.record(stage, "provider-retains-complete-user-conversation", {
                "expected": expected_users, "actual": actual_users,
            })

        expected_tool_rows = {
            str(row[2]): (
                "Tool call cancelled because the user interrupted the turn."
                if row[5] == "tool_cancelled" else str(row[1])
            )
            for row in self.latest_full_entries
            if row[0] == "tool" and row[2] is not None
        }
        actual_tool_rows = {
            str(message.get("tool_call_id")): str(message.get("content", ""))
            for message in messages
            if message.get("role") == "tool" and message.get("tool_call_id") is not None
        }
        expected_ids = {"cancel-approval-tool-1", "cancel-tree-tool-1"}
        if any(actual_tool_rows.get(tool_id) != expected_tool_rows.get(tool_id)
               for tool_id in expected_ids):
            self.record(stage, "provider-retains-tool-result-context", {
                "expected": {key: expected_tool_rows.get(key) for key in sorted(expected_ids)},
                "actual": {key: actual_tool_rows.get(key) for key in sorted(expected_ids)},
            })

        expected_calls: dict[str, tuple[str, object]] = {}
        for kind, tool_id in (("approval-tool", "cancel-approval-tool-1"),
                              ("active-tree-tool", "cancel-tree-tool-1")):
            expected_calls[tool_id] = ("bash", {
                "command": self.model.tool_request_text(kind), "execution": "host",
            })
        actual_calls: dict[str, tuple[str, object]] = {}
        for message in messages:
            if message.get("role") != "assistant":
                continue
            for call in message.get("tool_calls", []):
                function = call.get("function", {})
                arguments = function.get("arguments", "")
                try:
                    decoded_arguments = json.loads(arguments)
                except (ValueError, TypeError):
                    decoded_arguments = arguments
                actual_calls[str(call.get("id"))] = (str(function.get("name")), decoded_arguments)
        if any(actual_calls.get(tool_id) != expected_calls[tool_id]
               for tool_id in expected_ids):
            self.record(stage, "provider-retains-complete-tool-call-context", {
                "expected": expected_calls, "actual": actual_calls,
            })

    def resume_and_reuse(self, previous_exit: dict[str, object]) -> dict[str, object]:
        if self.phase is None or self.phase.state_root is None:
            raise ProbeError("resume has no initial process or shared isolated state root")
        previous_phase = self.phase
        state_root = previous_phase.state_root
        previous_pid = int(previous_exit["pid"])
        if not previous_exit.get("process_dead"):
            self.record("pre-resume", "prior-pluto-process-is-dead", previous_exit)
        prior_entries = self.database("pre-resume")
        self.assert_entries("pre-resume", prior_entries, self.expected_entries)
        prior_session = self.session_id
        prior_request_count = self.model.request_count()

        previous_phase.close()
        bad_cleanup = [item for item in previous_phase.cleanup if cleanup_record_failed(item)]
        if bad_cleanup:
            self.record("pre-resume", "initial-mux-and-pane-cleanup-succeeded", bad_cleanup)
        self.phase = None
        resumed_phase = run_process.ProcessRun(
            self.artifacts / "resume-process", self.server_bin, self.wezterm_bin,
            self.pluto_bin, self.timeout, geometry=(80, 24),
        )
        resumed_phase.artifacts.mkdir(mode=0o700, parents=True)
        self.phase = resumed_phase
        resumed_phase.setup(shared_state_root=state_root, model_server=self.model, resume_latest=True)
        if resumed_phase.state_root != state_root:
            self.record("resume-startup", "reuse-original-private-state-root", {
                "expected": str(state_root),
                "actual": None if resumed_phase.state_root is None else str(resumed_phase.state_root),
            })
        if resumed_phase.runtime_root is None:
            raise ProbeError("resumed process setup has no private runtime root")
        pid_path = resumed_phase.runtime_root / "pluto.pid"
        resumed_pid = int(pid_path.read_text(encoding="ascii").strip())
        if resumed_pid == previous_pid:
            self.record("resume-startup", "resume-uses-distinct-pluto-process", {
                "previous_pid": previous_pid, "resumed_pid": resumed_pid,
            })

        snapshot, history, screen, first_idle, stable_idle = self.wait_idle(
            "resume-restored-idle", self.timeout,
            required_text=INTERRUPTION_NOTICE, minimum_notice_count=2,
        )
        restored_entries = self.database("resume-restored-idle")
        self.assert_entries("resume-restored-idle", restored_entries, self.expected_entries)
        rows = [*history, *screen]
        full_text = "\n".join(rows)
        expected_users = [
            STREAM_PROMPTS["bursty"], FOLLOWUP_PROMPTS["bursty"],
            APPROVAL_PROMPT, TREE_PROMPT,
        ]
        missing_prompts = [prompt for prompt in expected_users if full_text.count(prompt) != 1]
        omitted_prompts = [prompt for prompt in (
            STREAM_PROMPTS["paced"], FOLLOWUP_PROMPTS["paced"],
        ) if prompt in full_text]
        if missing_prompts or omitted_prompts:
            self.record("resume-restored-idle", "restored-visible-user-prompt-sequence", {
                "expected_prompts": expected_users,
                "missing_or_duplicate_prompts": missing_prompts,
                "unexpected_older_prompts": omitted_prompts,
            })
        expected_tokens = [match.group(0)
                           for row in prior_entries if row[0] == "assistant"
                           for match in re.finditer(r"B\d{6}", row[1])]
        observed_tokens = re.findall(r"(?:P|B)\d{6}", full_text)
        if observed_tokens != expected_tokens:
            self.record("resume-restored-idle", "restored-stream-token-sequence-matches-persisted-text", {
                "expected_count": len(expected_tokens), "actual_count": len(observed_tokens),
                "expected_first_last": [expected_tokens[:3], expected_tokens[-3:]],
                "actual_first_last": [observed_tokens[:3], observed_tokens[-3:]],
                "first_difference_index": next((index for index, pair in enumerate(
                    zip(expected_tokens, observed_tokens)) if pair[0] != pair[1]),
                    min(len(expected_tokens), len(observed_tokens))),
            })
        notice_count = full_text.count(INTERRUPTION_NOTICE)
        if notice_count != 2:
            self.record("resume-restored-idle", "restored-interruption-notices-exactly-once", {
                "expected": 2, "actual": notice_count,
            })
        visible_markers = [
            "PACED-PARTIAL-RETAINED", STREAM_PROMPTS["bursty"],
            expected_tokens[0] if expected_tokens else "B000000",
            expected_tokens[-1] if expected_tokens else "B000000",
            INTERRUPTION_NOTICE, FOLLOWUP_PROMPTS["bursty"],
            FOLLOWUP_ANSWERS["bursty-followup"], APPROVAL_PROMPT,
            "user denied host execution", APPROVAL_ACK, TREE_PROMPT,
            "Tool call cancelled because the user interrupted the turn.", INTERRUPTION_NOTICE,
        ]
        marker_positions: list[tuple[str, int]] = []
        cursor = 0
        for marker in visible_markers:
            position = full_text.find(marker, cursor)
            if position < 0:
                marker_positions.append((marker, -1))
                continue
            marker_positions.append((marker, position))
            cursor = position + len(marker)
        if any(position < 0 for _marker, position in marker_positions):
            self.record("resume-restored-idle", "bounded-replay-shows-latest-twelve-blocks-in-order", {
                "expected_markers": visible_markers,
                "marker_positions": marker_positions,
            })
        resumed_phase.write_observation("resume-restored-idle", snapshot, history, screen, {
            "previous_pid": previous_pid,
            "resumed_pid": resumed_pid,
            "previous_session_id": prior_session,
            "restored_session_id": self.session_id,
            "prior_request_count": prior_request_count,
            "restored_user_prompt_count": len(expected_users),
            "restored_stream_token_count": len(observed_tokens),
            "restored_interruption_notice_count": notice_count,
            "bounded_replay_markers": marker_positions,
            "first_idle_monotonic": first_idle,
            "stable_idle_monotonic": stable_idle,
        })

        self.no_followup_window(
            "resume-no-implicit-work", expected_request_count=prior_request_count,
            duration=1.6, required_notice_count=2,
        )
        rejected_marker = self.model.tool_markers.get("rejected")
        tree_marker = self.model.tool_markers.get("tree_started")
        if rejected_marker is not None and rejected_marker.exists():
            self.record("resume-no-implicit-work", "rejected-tool-remains-unexecuted", {
                "path": str(rejected_marker),
                "contents": rejected_marker.read_text(encoding="utf-8", errors="replace"),
            })
        if tree_marker is None or tree_marker.read_text(encoding="utf-8") != "started\n":
            self.record("resume-no-implicit-work", "cancelled-tool-was-not-reexecuted", {
                "path": None if tree_marker is None else str(tree_marker),
                "contents": None if tree_marker is None else tree_marker.read_text(
                    encoding="utf-8", errors="replace"),
            })
        self.verify_tree_exited("resume-no-implicit-work", 0.5)

        request_id = self.model.request_count() + 1
        resumed_phase.send_keys(RESUME_PROMPT + "\r", "resume-submit-reuse-prompt")
        request = self.model.wait_request(request_id, self.timeout)
        if request.get("kind") != "resume-reuse":
            self.record("resume-reuse-request", "model-receives-resumed-prompt", request)
        self.assert_resume_request_context("resume-reuse-request", request, prior_entries)
        if request_id not in self.model.completed:
            deadline = time.monotonic() + self.timeout
            while time.monotonic() < deadline and request_id not in self.model.completed:
                if self.model.errors:
                    raise ProbeError(f"model transport failed after resume reuse prompt: {self.model.errors}")
                time.sleep(POLL_SECONDS)
        if request_id not in self.model.completed:
            self.record("resume-reuse-request", "resumed-prompt-response-completes", request)
        final_snapshot, final_history, final_screen, reuse_first_idle, reuse_stable = self.wait_idle(
            "resume-reuse-idle", self.timeout,
            required_text=RESUME_ANSWER, minimum_notice_count=2,
        )
        if RESUME_ANSWER not in "\n".join([*final_history, *final_screen]):
            self.record("resume-reuse-idle", "resumed-answer-visible", {
                "expected": RESUME_ANSWER, "history": final_history, "screen": final_screen,
            })
        expected_final_entries = [
            *self.expected_entries,
            ("user", RESUME_PROMPT, "message", None),
            ("assistant", RESUME_ANSWER, "message", None),
        ]
        final_entries = self.database("resume-reuse-idle")
        self.assert_entries("resume-reuse-idle", final_entries, expected_final_entries)
        self.expected_entries = expected_final_entries
        resumed_phase.write_observation("resume-reuse-idle", final_snapshot,
                                         final_history, final_screen, {
                                             "request": request,
                                             "request_count": self.model.request_count(),
                                             "first_idle_monotonic": reuse_first_idle,
                                             "stable_idle_monotonic": reuse_stable,
                                         })
        return {
            "previous_pid": previous_pid,
            "resumed_pid": resumed_pid,
            "session_id": self.session_id,
            "prior_request_count": prior_request_count,
            "request_count_after_reuse": self.model.request_count(),
            "restored_token_count": len(observed_tokens),
            "restored_notice_count": notice_count,
            "resume_capture_generation": snapshot["generation"],
            "reuse_request_id": request_id,
            "reuse_answer": RESUME_ANSWER,
        }

    def run_stream_case(self, kind: str) -> dict[str, object]:
        if self.phase is None:
            raise ProbeError("process phase is not initialized")
        prompt = STREAM_PROMPTS[kind]
        followup = FOLLOWUP_PROMPTS[kind]
        request_id = self.model.request_count() + 1
        inject_started = time.monotonic()
        self.phase.send_keys(prompt + "\r", f"{kind}-submit-prompt")
        request = self.model.wait_request(request_id, self.timeout)
        if request["kind"] != f"{kind}-stream":
            self.record(f"{kind}-stream", "expected-stream-request-kind", request)
        if request.get("method") != "POST" or request.get("path") != "/v1/chat/completions" \
                or request.get("model") != "process-fixture-model" or request.get("stream") is not True:
            self.record(f"{kind}-stream", "openai-wire-contract", request)
        progress = self.wait_progress(kind, request_id)
        escape_started = time.monotonic()
        self.phase.send_keys("\x1b", f"{kind}-escape-cancel")
        escape_cli_finished = time.monotonic()
        disconnect = self.model.wait_disconnect(request_id, self.timeout)
        snapshot, history, screen, first_idle, stable_idle = self.wait_idle(
            f"{kind}-cancelled-idle", self.timeout,
            required_text=INTERRUPTION_NOTICE,
            minimum_notice_count=1 if kind == "paced" else 2,
        )
        stream_state = self.model.stream_state(request_id)
        entries = self.database(f"{kind}-cancelled-idle")
        user_rows = [row for row in entries if row[0] == "user"]
        assistant_rows = [row for row in entries if row[0] == "assistant"]
        interruption_rows = [row for row in entries if row[2] == "turn_interrupted"]
        persisted = assistant_rows[-1][1] if assistant_rows else ""
        sent_text = str(stream_state["stream"].get("text_sent", ""))
        visible_text = "\n".join(screen)
        visible_tokens = [f"{'P' if kind == 'paced' else 'B'}{int(match.group(1)):06d}"
                          for match in TOKEN_PATTERN.finditer(visible_text)]
        visible_before_escape = sorted({token for sample in progress
                                        for token in sample["visible_token_ids"]})
        if not persisted or not sent_text.startswith(persisted):
            self.record(f"{kind}-cancelled-idle", "persisted-text-is-nonempty-sent-prefix", {
                "persisted_characters": len(persisted), "provider_sent_characters": len(sent_text),
                "persisted_prefix_matches": bool(sent_text) and sent_text.startswith(persisted),
            })
        missing_visible = [token for token in visible_before_escape if token not in persisted]
        if missing_visible:
            self.record(f"{kind}-cancelled-idle", "persisted-partial-includes-visible-tokens", {
                "pre_escape_visible_tokens": visible_before_escape,
                "post_cancel_visible_tokens": visible_tokens,
                "missing_from_persisted": missing_visible,
            })
        if len(user_rows) != request_id or len(interruption_rows) != (1 if kind == "paced" else 2):
            self.record(f"{kind}-cancelled-idle", "durable-interruption-row", {
                "entries": entries, "user_rows": user_rows, "interruption_rows": interruption_rows,
            })
        if interruption_rows and interruption_rows[-1][3] != "user_cancellation":
            self.record(f"{kind}-cancelled-idle", "user-cancellation-cause", interruption_rows[-1])
        expected_rows = [
            *self.expected_entries,
            ("user", prompt, "message", None),
            ("assistant", persisted, "message", None),
            ("system", "", "turn_interrupted", "user_cancellation"),
        ]
        self.assert_entries(f"{kind}-cancelled-idle", entries, expected_rows)
        self.expected_entries = expected_rows
        if request_id in self.model.completed or stream_state["completed"]:
            self.record(f"{kind}-cancelled-idle", "cancelled-stream-did-not-complete", stream_state)
        if self.model.request_count() != request_id:
            self.record(f"{kind}-cancelled-idle", "no-automatic-provider-followup", {
                "expected_requests": request_id, "actual_requests": self.model.request_count(),
            })
        if first_idle - escape_started > RESPONSIVENESS_BUDGET_SECONDS:
            self.record(f"{kind}-cancelled-idle", "editable-composer-within-two-seconds", {
                "budget_seconds": RESPONSIVENESS_BUDGET_SECONDS,
                "escape_injection_monotonic": escape_started,
                "first_idle_monotonic": first_idle,
                "first_idle_capture": snapshot.get("first_idle_capture"),
                "elapsed_seconds": first_idle - escape_started,
                "provider_disconnect_monotonic": disconnect["observed_at_monotonic"],
            })
        self.phase.write_observation(f"{kind}-cancelled-idle", snapshot, history, screen, {
            "request": request,
            "stream_state": {"chunks_sent": stream_state["stream"].get("chunks_sent"),
                              "text_sent_characters": len(sent_text),
                              "disconnect": disconnect,
                              "completed": stream_state["completed"]},
            "disconnect": disconnect,
            "pre_escape_visible_token_ids": visible_before_escape,
            "progress_capture_count": len(progress),
            "first_idle_monotonic": first_idle,
            "first_idle_capture": snapshot.get("first_idle_capture"),
            "stable_idle_monotonic": stable_idle,
            "elapsed_from_escape_to_disconnect_seconds": disconnect["observed_at_monotonic"] - escape_started,
            "elapsed_from_escape_to_idle_seconds": first_idle - escape_started,
            "persisted_characters": len(persisted),
            "visible_token_count_after_cancel": len(visible_tokens),
        })
        self.no_followup_window(
            f"{kind}-no-automatic-followup", expected_request_count=request_id,
            duration=1.6, required_notice_count=1 if kind == "paced" else 2,
        )
        followup_id = self.model.request_count() + 1
        self.phase.send_keys(followup + "\r", f"{kind}-submit-followup")
        followup_request = self.model.wait_request(followup_id, self.timeout)
        actual_messages = followup_request.get("messages", [])
        actual_assistants = [message.get("content") for message in actual_messages
                             if message.get("role") == "assistant"]
        if persisted not in actual_assistants:
            self.record(f"{kind}-followup", "next-request-includes-exact-durable-partial", {
                "persisted_partial": persisted, "assistant_context": actual_assistants,
            })
        if ANNOTATION not in [message.get("content") for message in actual_messages
                              if message.get("role") == "system"]:
            self.record(f"{kind}-followup", "next-request-includes-user-interruption-annotation", {
                "system_messages": [message for message in actual_messages
                                    if message.get("role") == "system"],
            })
        if followup_request.get("kind") != f"{kind}-followup":
            self.record(f"{kind}-followup", "expected-followup-response-kind", followup_request)
        idle_snapshot, idle_history, idle_screen, _first, _stable = self.wait_idle(
            f"{kind}-followup-idle", self.timeout,
            required_text=FOLLOWUP_ANSWERS[f"{kind}-followup"],
            minimum_notice_count=1 if kind == "paced" else 2,
        )
        expected_answer = FOLLOWUP_ANSWERS[f"{kind}-followup"]
        if expected_answer not in "\n".join([*idle_history, *idle_screen]):
            self.record(f"{kind}-followup-idle", "followup-answer-visible", {
                "expected": expected_answer, "history": idle_history, "screen": idle_screen,
            })
        completed_entries = self.database(f"{kind}-followup-idle")
        expected_entries = [
            *self.expected_entries,
            ("user", followup, "message", None),
            ("assistant", expected_answer, "message", None),
        ]
        self.assert_entries(f"{kind}-followup-idle", completed_entries, expected_entries)
        self.expected_entries = expected_entries
        self.phase.write_observation(f"{kind}-followup-idle", idle_snapshot,
                                     idle_history, idle_screen, {
                                         "request": followup_request,
                                         "model_completed": followup_id in self.model.completed,
                                     })
        return {
            "kind": kind,
            "stream_request_id": request_id,
            "followup_request_id": followup_id,
            "provider_chunks_sent": stream_state["stream"].get("chunks_sent", 0),
            "provider_text_characters_sent": len(sent_text),
            "persisted_partial_characters": len(persisted),
            "visible_tokens_before_escape": progress[-1]["visible_token_count"] if progress else 0,
            "progress_capture_count": len(progress),
            "escape_injected_monotonic": escape_started,
            "escape_cli_finished_monotonic": escape_cli_finished,
            "provider_disconnect_monotonic": disconnect["observed_at_monotonic"],
            "first_idle_monotonic": first_idle,
            "stable_idle_monotonic": stable_idle,
            "escape_to_disconnect_seconds": disconnect["observed_at_monotonic"] - escape_started,
            "escape_to_idle_seconds": first_idle - escape_started,
            "persisted_partial_sha256": hashlib.sha256(persisted.encode("utf-8")).hexdigest(),
            "pre_escape_visible_token_count": len(visible_before_escape),
            "pre_escape_visible_last_token": visible_before_escape[-1] if visible_before_escape else None,
            "provider_last_send_monotonic_before_escape": (
                progress[-1]["provider_last_send_monotonic"] if progress else None
            ),
        }

    def no_followup_window(self, stage: str, *, expected_request_count: int,
                           duration: float, required_notice_count: int) -> dict[str, object]:
        if self.phase is None:
            raise ProbeError("process phase is not initialized")
        started = time.monotonic()
        deadline = started + duration
        last_generation = -1
        observations: list[dict[str, object]] = []
        while time.monotonic() < deadline:
            snapshot, history, screen = self.physical(stage)
            generation = int(snapshot["generation"])
            if generation <= last_generation:
                time.sleep(POLL_SECONDS)
                continue
            last_generation = generation
            rows = [*history, *screen]
            request_count = self.model.request_count()
            composer = self.has_composer(screen, 80)
            idle = not self.has_busy(screen) and not any("Cancelling" in row for row in screen)
            composer_rows = run_process.ProcessRun.composer_rows(80)
            composer_offsets = [index for index in range(max(0, len(screen) - 2))
                                if screen[index:index + 3] == composer_rows]
            cursor = {
                "x": int(snapshot["cursor_stable_x"]),
                "y": int(snapshot["cursor_stable_y"]) - int(snapshot["physical_top"]),
                "visible": snapshot["cursor_visibility"] == "Visible",
            }
            cursor_valid = (len(composer_offsets) == 1
                            and cursor == {"x": 4, "y": composer_offsets[0] + 1, "visible": True})
            notice_count = "\n".join(rows).count(INTERRUPTION_NOTICE)
            observation = {
                "generation": generation,
                "observed_at_monotonic": time.monotonic(),
                "request_count": request_count,
                "composer_present": composer,
                "cursor_valid": cursor_valid,
                "idle": idle,
                "notice_count": notice_count,
            }
            observations.append(observation)
            if (request_count != expected_request_count or not composer or not cursor_valid or not idle
                    or notice_count < required_notice_count):
                self.record(stage, "bounded-idle-no-followup", {
                    "expected_request_count": expected_request_count,
                    "observation": observation,
                })
            time.sleep(POLL_SECONDS)
        receipt = {
            "stage": stage,
            "started_monotonic": started,
            "ended_monotonic": time.monotonic(),
            "duration_seconds": time.monotonic() - started,
            "expected_request_count": expected_request_count,
            "actual_request_count": self.model.request_count(),
            "observations": observations,
        }
        write_json(self.artifacts / f"{stage}.json", receipt)
        if receipt["duration_seconds"] < duration or len(observations) < 8:
            self.record(stage, "bounded-repeated-observation-duration", {
                "minimum_seconds": duration,
                "actual_seconds": receipt["duration_seconds"],
                "capture_count": len(observations),
            })
        return receipt

    def run(self) -> dict[str, object]:
        self.artifacts.mkdir(mode=0o700, parents=True, exist_ok=True)
        self.retain_sources()
        run_process.RUNTIME_BASE.mkdir(mode=0o700, parents=True, exist_ok=True)
        self.shared_state_root = pathlib.Path(tempfile.mkdtemp(
            prefix="cancellation-state-", dir=run_process.RUNTIME_BASE,
        ))
        os.chmod(self.shared_state_root, 0o700)
        self.phase = run_process.ProcessRun(
            self.artifacts / "process", self.server_bin, self.wezterm_bin,
            self.pluto_bin, self.timeout, geometry=(80, 24),
        )
        self.phase.artifacts.mkdir(mode=0o700, parents=True)
        self.phase.setup(shared_state_root=self.shared_state_root, model_server=self.model)
        if self.phase.state_root is None:
            raise ProbeError("process setup did not select an isolated state root")
        self.model.workspace = self.phase.state_root / "workspace"
        self.model.workspace.resolve(strict=True)
        outcomes = [self.retain_case_outcome(self.run_stream_case(kind))
                    for kind in ("paced", "bursty")]
        outcomes.append(self.retain_case_outcome(self.run_approval_rejection()))
        outcomes.append(self.retain_case_outcome(self.run_approved_tree_cancel()))
        pre_resume_exit = self.exit_cleanly("pre-resume-exit")
        resume = self.resume_and_reuse(pre_resume_exit)
        final_exit = self.exit_cleanly()
        contract_failures = list(self.contract_failures)
        contract_path = self.phase.artifacts / "contract-failures.json"
        if contract_path.exists():
            contract_failures.extend(json.loads(contract_path.read_text(encoding="utf-8")))
        if self.model.errors:
            contract_failures.append({"stage": "model-server", "contract": "no-model-transport-errors",
                                      "detail": list(self.model.errors)})
        return {
            "status": "passed" if not contract_failures else "contract-failed",
            "contract_failures": contract_failures,
            "geometry": [80, 24],
            "responsiveness_budget_seconds": RESPONSIVENESS_BUDGET_SECONDS,
            "cases": outcomes,
            "resume_reuse": resume,
            "pre_resume_process_exit": pre_resume_exit,
            "final_process_exit": final_exit,
            "provider_requests": self.model.request_count(),
            "provider_completed_requests": sorted(self.model.completed),
            "provider_disconnects": self.model.disconnects,
            "provider_errors": list(self.model.errors),
        }

    def close(self) -> None:
        cleanup_errors: list[str] = []
        try:
            self.cleanup_owned_process_group()
        except Exception as error:
            cleanup_errors.append(f"owned process group: {type(error).__name__}: {error}")
        if self.phase is not None:
            try:
                self.phase.close()
            except Exception as error:
                cleanup_errors.append(f"current WezTerm phase: {type(error).__name__}: {error}")
            try:
                self.cleanup_owned_process_group()
            except Exception as error:
                cleanup_errors.append(f"owned process group retry: {type(error).__name__}: {error}")
        try:
            self.model.close()
        except Exception as error:
            cleanup_errors.append(f"local model server: {type(error).__name__}: {error}")
        if self.shared_state_root is not None:
            state_root = self.shared_state_root.resolve()
            runtime_base = run_process.RUNTIME_BASE.resolve()
            if (state_root.parent != runtime_base
                    or not state_root.name.startswith("cancellation-state-")):
                cleanup_errors.append(f"refused to remove non-owned shared state root {state_root}")
            else:
                try:
                    shutil.rmtree(state_root)
                    self.cleanup_receipts.append({"operation": "remove-shared-isolated-state", "ok": True})
                except FileNotFoundError:
                    self.cleanup_receipts.append({"operation": "shared-isolated-state-already-absent", "ok": True})
                except OSError as error:
                    cleanup_errors.append(f"remove shared isolated state: {error}")
        self.cleanup_receipts.extend({"operation": "cleanup-error", "error": error}
                                     for error in cleanup_errors)
        write_json(self.artifacts / "cancellation-cleanup.json", self.cleanup_receipts)
        if cleanup_errors:
            raise ProbeError("cleanup errors: " + "; ".join(cleanup_errors))


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="return nonzero on observed contract failures")
    parser.add_argument("--server", required=True, type=pathlib.Path)
    parser.add_argument("--wezterm", required=True, type=pathlib.Path)
    parser.add_argument("--pluto", required=True, type=pathlib.Path)
    parser.add_argument("--artifacts", type=pathlib.Path,
                        default=HERE / "artifacts" / "cancellation-development")
    parser.add_argument("--timeout-seconds", type=float, default=DEFAULT_TIMEOUT)
    parser.add_argument("--minimum-burst-chunks", type=int, default=4096)
    args = parser.parse_args()
    if not 0 < args.timeout_seconds <= 180:
        parser.error("--timeout-seconds must be finite and in (0, 180]")
    if args.minimum_burst_chunks < 128 or args.minimum_burst_chunks % 128 != 0:
        parser.error("--minimum-burst-chunks must be a positive multiple of 128")
    for name in ("server", "wezterm", "pluto"):
        path = getattr(args, name).resolve()
        if not path.is_file() or not os.access(path, os.X_OK):
            parser.error(f"--{name} must name an executable file")
        setattr(args, name, path)
    return args


def main() -> int:
    args = parse_args()
    stamp = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    run_id = f"{stamp}-{os.getpid()}"
    artifacts = args.artifacts.resolve() / run_id
    artifacts.mkdir(mode=0o700, parents=True)
    runner: CancellationRun | None = None
    started = time.monotonic()
    result: dict[str, object]
    try:
        runner = CancellationRun(artifacts, args.server, args.wezterm, args.pluto,
                                 args.timeout_seconds, args.minimum_burst_chunks)
        result = runner.run()
    except Exception as error:
        result = {
            "status": "infrastructure-failed",
            "error": f"{type(error).__name__}: {error}",
            "contract_failures": runner.contract_failures if runner is not None else [],
            "completed_cases": runner.case_outcomes if runner is not None else [],
        }
        (artifacts / "traceback.txt").write_text(__import__("traceback").format_exc(), encoding="utf-8")
    finally:
        if runner is not None:
            try:
                runner.close()
            except Exception as error:
                cleanup = artifacts / "cleanup-errors.json"
                prior = json.loads(cleanup.read_text(encoding="utf-8")) if cleanup.exists() else []
                prior.append(f"{type(error).__name__}: {error}")
                write_json(cleanup, prior)
                result = {**result, "status": "infrastructure-failed",
                          "cleanup_errors": prior}
            if result.get("status") != "infrastructure-failed":
                failures = list(runner.contract_failures)
                if runner.phase is not None:
                    phase_contracts = runner.phase.artifacts / "contract-failures.json"
                    if phase_contracts.exists():
                        failures.extend(json.loads(phase_contracts.read_text(encoding="utf-8")))
                    bad_cleanup = [item for item in runner.phase.cleanup
                                   if cleanup_record_failed(item)]
                    if bad_cleanup:
                        result = {**result, "status": "infrastructure-failed",
                                  "cleanup_records": bad_cleanup}
                unique: list[dict[str, object]] = []
                seen: set[str] = set()
                for failure in failures:
                    key = json.dumps(failure, sort_keys=True, separators=(",", ":"))
                    if key not in seen:
                        seen.add(key)
                        unique.append(failure)
                result["contract_failures"] = unique
                if unique and result.get("status") != "infrastructure-failed":
                    result["status"] = "contract-failed"
                elif not unique and result.get("status") != "infrastructure-failed":
                    result["status"] = "passed"
    result["elapsed_seconds"] = time.monotonic() - started
    result["artifacts"] = str(artifacts)
    write_json(artifacts / "result.json", result)
    print(json.dumps(result, indent=2, sort_keys=True))
    if result["status"] == "infrastructure-failed":
        return 2
    if args.check and result["status"] != "passed":
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
