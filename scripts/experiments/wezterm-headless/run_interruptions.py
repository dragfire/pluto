#!/usr/bin/env python3
"""Exercise cancellation, active shutdown, and a fresh-process resume in WezTerm."""

from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import http.server
import json
import os
import pathlib
import platform
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import uuid
import select

import run_process


HERE = pathlib.Path(__file__).resolve().parent
RUNTIME_BASE = run_process.RUNTIME_BASE
POLL_SECONDS = run_process.POLL_SECONDS
DEFAULT_TIMEOUT = 45.0
HOLD_TIMEOUT = 180.0
NO_REPLAY_SECONDS = 1.6

PROMPTS = [
    "interruptible first request",
    "continue after cancellation",
    "continue after restart",
]
PARTIALS = [
    "CANCEL-PARTIAL: draft saved",
    "EXIT-PARTIAL: keep draft",
]
COMPLETION = "RESUME-COMPLETED-SENTINEL"
ANNOTATIONS = [
    "The preceding assistant reasoning, content, and tool activity was interrupted by the user and may be incomplete.",
    "The preceding assistant reasoning, content, and tool activity was interrupted because the process ended and may be incomplete.",
]
NOTICES = ["Interrupted by user", "Interrupted because Pluto exited"]
PROMPT_ROWS = [f"❯ {prompt}" for prompt in PROMPTS]
SYNTHETIC_AUTH = "Bearer synthetic-process-fixture-key"
CONTROLLED_TEXT = [*PROMPTS, *PARTIALS, *NOTICES, COMPLETION, "UNEXPECTED-AUTOMATIC-REPLAY"]


class ProbeError(RuntimeError):
    pass


def write_json(path: pathlib.Path, value: object) -> None:
    path.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n", encoding="utf-8")


class InterruptionModel:
    """Private SSE server that holds partial answers until Pluto drops the stream."""

    def __init__(self, artifacts: pathlib.Path):
        self.artifacts = artifacts
        self.lock = threading.RLock()
        self.requests: list[dict[str, object]] = []
        self.completed: set[int] = set()
        self.disconnects: dict[int, dict[str, object]] = {}
        self.errors: list[str] = []
        self.unexpected: list[int] = []
        self.force_stop = threading.Event()
        self.held_started: dict[str, threading.Event] = {
            "cancel-partial": threading.Event(),
            "exit-partial": threading.Event(),
        }
        self.disconnect_events: dict[int, threading.Event] = {}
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
                    owner.fail("model request omitted Content-Length")
                    self.send_error(411)
                    return
                try:
                    payload = json.loads(self.rfile.read(int(length_text)))
                except (ValueError, json.JSONDecodeError) as error:
                    owner.fail(f"model request body was invalid JSON: {error}")
                    self.send_error(400)
                    return
                raw_messages = payload.get("messages")
                if not isinstance(raw_messages, list):
                    owner.fail("model request omitted the messages array")
                    self.send_error(400)
                    return
                messages = [
                    {"role": message.get("role"), "content": message.get("content")}
                    for message in raw_messages if isinstance(message, dict)
                ]
                auth = self.headers.get("Authorization", "")
                with owner.lock:
                    request_id = len(owner.requests) + 1
                    user_messages = [
                        message.get("content") for message in messages if message.get("role") == "user"
                    ]
                    kind = owner.classify_request(messages, user_messages)
                    record = {
                        "index": request_id,
                        "kind": kind,
                        "method": self.command,
                        "path": self.path,
                        "model": payload.get("model"),
                        "stream": payload.get("stream"),
                        "messages": messages,
                        "user_messages": user_messages,
                        "message_roles": [message.get("role") for message in messages],
                        "authorization_present": bool(auth),
                        "authorization_matches_synthetic": auth == SYNTHETIC_AUTH,
                        "received_at_monotonic": time.monotonic(),
                    }
                    owner.requests.append(record)
                    owner.disconnect_events[request_id] = threading.Event()
                    if kind == "unexpected-replay":
                        owner.unexpected.append(request_id)
                    owner.flush_requests()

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
                    self.wfile.write(owner.frame(request_id, {"role": "assistant"}, None))
                    self.wfile.flush()
                    if kind == "cancel-partial":
                        owner.write_partial(self, request_id, PARTIALS[0], kind)
                        owner.await_disconnect(self, request_id)
                        return
                    if kind == "exit-partial":
                        owner.write_partial(self, request_id, PARTIALS[1], kind)
                        owner.await_disconnect(self, request_id)
                        return
                    if kind == "resume-completion":
                        answer = COMPLETION
                    else:
                        answer = f"UNEXPECTED-AUTOMATIC-REPLAY-{request_id}"
                    self.wfile.write(owner.frame(request_id, {"content": answer}, None))
                    self.wfile.write(owner.frame(request_id, {}, "stop"))
                    self.wfile.write(b"data: [DONE]\n\n")
                    self.wfile.flush()
                    owner.mark_completed(request_id)
                except (BrokenPipeError, ConnectionResetError, OSError) as error:
                    owner.fail(f"client disconnected after unheld response {request_id}: {error}")

        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.httpd.daemon_threads = True
        self.thread = threading.Thread(target=self.httpd.serve_forever,
                                       name="interrupt-local-model", daemon=True)

    def classify_request(self, messages: list[dict[str, object]],
                         user_messages: list[object]) -> str:
        last_user = user_messages[-1] if user_messages else None
        assistant_contents = [message.get("content") for message in messages
                              if message.get("role") == "assistant"]
        if last_user == PROMPTS[0] and PARTIALS[0] not in assistant_contents:
            return "cancel-partial"
        if last_user == PROMPTS[1] and PARTIALS[1] not in assistant_contents:
            return "exit-partial"
        if last_user == PROMPTS[2]:
            return "resume-completion"
        return "unexpected-replay"

    def frame(self, request_id: int, delta: dict[str, str], finish: str | None) -> bytes:
        payload = {
            "id": f"interrupt-fixture-{request_id}",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "process-fixture-model",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
        }
        return ("data: " + json.dumps(payload, separators=(",", ":")) + "\n\n").encode("utf-8")

    def write_partial(self, handler: http.server.BaseHTTPRequestHandler, request_id: int,
                      partial: str, kind: str) -> None:
        handler.wfile.write(self.frame(request_id, {"content": partial}, None))
        handler.wfile.flush()
        self.held_started[kind].set()
        self.flush_requests()

    def await_disconnect(self, handler: http.server.BaseHTTPRequestHandler, request_id: int) -> None:
        deadline = time.monotonic() + HOLD_TIMEOUT
        connection = handler.connection
        while time.monotonic() < deadline and not self.force_stop.is_set():
            try:
                readable, _writable, exceptional = select.select([connection], [], [connection], POLL_SECONDS)
                if exceptional:
                    self.record_disconnect(request_id, "socket-exception")
                    return
                if not readable:
                    continue
                try:
                    data = connection.recv(1, socket.MSG_PEEK)
                except (ConnectionResetError, BrokenPipeError) as error:
                    self.record_disconnect(request_id, f"reset:{type(error).__name__}")
                    return
                except BlockingIOError:
                    continue
                if data == b"":
                    self.record_disconnect(request_id, "peer-eof")
                    return
                self.fail(f"unexpected client data while SSE {request_id} was held")
                return
            except OSError as error:
                if error.errno in {54, 57, 104, 107}:
                    self.record_disconnect(request_id, f"socket-error:{error.errno}")
                    return
                self.fail(f"could not observe held SSE disconnect {request_id}: {error}")
                return
        if not self.force_stop.is_set():
            self.fail(f"held SSE request {request_id} exceeded {HOLD_TIMEOUT}s watchdog")

    def mark_completed(self, request_id: int) -> None:
        with self.lock:
            self.completed.add(request_id)
            self.flush_requests()

    def record_disconnect(self, request_id: int, kind: str) -> None:
        with self.lock:
            self.disconnects[request_id] = {"kind": kind, "observed_at_monotonic": time.monotonic()}
            event = self.disconnect_events.get(request_id)
            self.flush_requests()
        if event is not None:
            event.set()

    def fail(self, message: str) -> None:
        with self.lock:
            self.errors.append(message)
            self.flush_requests()

    def flush_requests(self) -> None:
        with self.lock:
            write_json(self.artifacts / "model-requests.json", {
                "requests": self.requests,
                "completed": sorted(self.completed),
                "disconnects": self.disconnects,
                "unexpected_replays": self.unexpected,
                "errors": self.errors,
            })

    def start(self) -> int:
        if not self._started:
            self.port = int(self.httpd.server_address[1])
            self.thread.start()
            self._started = True
        assert self.port is not None
        return self.port

    def request_count(self) -> int:
        with self.lock:
            return len(self.requests)

    def request_for_kind(self, kind: str) -> dict[str, object] | None:
        with self.lock:
            return next((dict(item) for item in self.requests if item.get("kind") == kind), None)

    def errors_snapshot(self) -> list[str]:
        with self.lock:
            return list(self.errors)

    def wait_for_kind(self, kind: str, timeout: float) -> dict[str, object]:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            errors = self.errors_snapshot()
            if errors:
                raise ProbeError(f"local model transport errors: {errors}")
            request = self.request_for_kind(kind)
            if request is not None:
                return request
            time.sleep(POLL_SECONDS)
        raise TimeoutError(f"transport: model request kind {kind!r} did not arrive")

    def wait_disconnect(self, request_id: int, timeout: float) -> dict[str, object]:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            with self.lock:
                record = self.disconnects.get(request_id)
                event = self.disconnect_events.get(request_id)
                errors = list(self.errors)
            if record is not None:
                return dict(record)
            if errors:
                raise ProbeError(f"local model transport errors: {errors}")
            if event is not None:
                event.wait(POLL_SECONDS)
            else:
                time.sleep(POLL_SECONDS)
        raise TimeoutError(f"transport: held SSE request {request_id} did not disconnect")

    def request_record(self, request_id: int) -> dict[str, object] | None:
        with self.lock:
            return next((dict(item) for item in self.requests
                         if item.get("index") == request_id), None)

    def is_completed(self, request_id: int) -> bool:
        with self.lock:
            return request_id in self.completed

    def held_stream_state(self, request_id: int) -> dict[str, object]:
        with self.lock:
            return {
                "completed": request_id in self.completed,
                "disconnect": self.disconnects.get(request_id),
            }

    def close(self) -> None:
        self.force_stop.set()
        if self._started:
            self.httpd.shutdown()
        self.httpd.server_close()
        if self._started:
            self.thread.join(timeout=2)
        self.flush_requests()


class InterruptionProcess(run_process.ProcessRun):
    def projection(self, snapshot: dict[str, object], expected_size: tuple[int, int] | None,
                   stage: str) -> tuple[dict[str, object], list[str], list[str]]:
        neutral, history, screen = super().projection(snapshot, expected_size, stage)
        rows = [*history, *screen]
        indices = [index for index, row in enumerate(rows)
                   if any(text in row for text in CONTROLLED_TEXT)]
        controlled = rows[min(indices):max(indices) + 1] if indices else []
        width = int(snapshot["columns"])
        busy = any(f"{glyph} writing" in row for row in screen for glyph in "◇◈◆")
        neutral["controlled_transcript_rows"] = controlled
        neutral["busy"] = busy
        neutral["notice_rows"] = [row for row in rows if any(notice in row for notice in NOTICES)]
        neutral["screen_geometry"] = {"width": width, "height": int(snapshot["viewport_rows"])}
        return neutral, history, screen


class InterruptionRun:
    def __init__(self, artifacts: pathlib.Path, server_bin: pathlib.Path,
                 wezterm_bin: pathlib.Path, pluto_bin: pathlib.Path, timeout: float):
        self.artifacts = artifacts
        self.server_bin = server_bin
        self.wezterm_bin = wezterm_bin
        self.pluto_bin = pluto_bin
        self.timeout = timeout
        self.model = InterruptionModel(artifacts)
        self.phases: list[InterruptionProcess] = []
        self.contract_failures: list[dict[str, object]] = []
        self.state_root: pathlib.Path | None = None
        self.session_id: str | None = None
        self.process_ids: list[int] = []
        self.cleanup: list[dict[str, object]] = []

    def record_contract(self, phase: InterruptionProcess, stage: str, name: str,
                        detail: object) -> None:
        phase.record_contract(stage, name, detail)
        record = {"phase": len(self.phases), "stage": stage, "contract": name, "detail": detail}
        self.contract_failures.append(record)
        write_json(self.artifacts / "contract-failures.json", self.contract_failures)

    def new_phase(self, label: str, *, resume_latest: bool = False) -> InterruptionProcess:
        phase_dir = self.artifacts / label
        phase_dir.mkdir(mode=0o700, parents=True)
        phase = InterruptionProcess(phase_dir, self.server_bin, self.wezterm_bin,
                                    self.pluto_bin, self.timeout)
        self.phases.append(phase)
        assert self.state_root is not None
        phase.setup(shared_state_root=self.state_root, model_server=self.model,
                    resume_latest=resume_latest)
        return phase

    @staticmethod
    def has_composer(screen: list[str], width: int) -> bool:
        expected = run_process.ProcessRun.composer_rows(width)
        return any(screen[index:index + 3] == expected
                   for index in range(max(0, len(screen) - 2)))

    @staticmethod
    def has_busy(screen: list[str]) -> bool:
        return any(f"{glyph} writing" in row for row in screen for glyph in "◇◈◆")

    @staticmethod
    def exact_row_offsets(rows: list[str], text: str, width: int) -> list[int]:
        expected = text.ljust(width)
        return [index for index, row in enumerate(rows) if row == expected]

    def assert_expected_rows(self, phase: InterruptionProcess, stage: str,
                             snapshot: dict[str, object], history: list[str], screen: list[str],
                             expected_texts: list[str]) -> None:
        width = int(snapshot["columns"])
        rows = [*history, *screen]
        row_results = {text: self.exact_row_offsets(rows, text, width) for text in expected_texts}
        bad_rows = {text: offsets for text, offsets in row_results.items() if len(offsets) != 1}
        if bad_rows:
            self.record_contract(phase, stage, "exact-interruption-physical-rows", {
                "expected": [text.ljust(width) for text in expected_texts],
                "actual_offsets": row_results,
                "history_rows": history,
                "screen_rows": screen,
            })
        positions = [row_results[text][0] for text in expected_texts
                     if len(row_results.get(text, [])) == 1]
        if len(positions) == len(expected_texts) and positions != sorted(positions):
            self.record_contract(phase, stage, "interruption-transcript-order", {
                "expected_order": expected_texts, "positions": positions,
            })
        if len(positions) == len(expected_texts) and positions == sorted(positions):
            start = positions[0]
            end = positions[-1] + 1
            expected_block: list[str] = []
            for index, text in enumerate(expected_texts):
                expected_block.append(text.ljust(width))
                if index + 1 < len(expected_texts):
                    expected_block.append(" " * width)
            actual_block = rows[start:end]
            if actual_block != expected_block:
                self.record_contract(phase, stage, "exact-interruption-physical-block", {
                    "first_row_index": start,
                    "expected_rows": expected_block,
                    "actual_rows": actual_block,
                    "history_rows": history,
                    "screen_rows": screen,
                })

    def assert_stage(self, phase: InterruptionProcess, stage: str,
                     snapshot: dict[str, object], history: list[str], screen: list[str],
                     expected_texts: list[str], *, busy: bool) -> None:
        width = int(snapshot["columns"])
        height = int(snapshot["viewport_rows"])
        self.assert_expected_rows(phase, stage, snapshot, history, screen, expected_texts)
        actual_busy = self.has_busy(screen)
        if actual_busy != busy:
            self.record_contract(phase, stage, "busy-idle-state", {
                "expected_busy": busy, "actual_busy": actual_busy, "screen_rows": screen,
            })
        if any("Cancelling" in row for row in screen):
            self.record_contract(phase, stage, "cancellation-settled", {"screen_rows": screen})
        if not self.has_composer(screen, width):
            self.record_contract(phase, stage, "editable-composer-present", {"screen_rows": screen})
        phase.assert_composer(snapshot, screen, (width, height), stage)
        phase.assert_no_composer_in_history(history, stage)

    def assert_stream_still_held(self, phase: InterruptionProcess, stage: str,
                                 request: dict[str, object]) -> None:
        request_id = int(request["index"])
        state = self.model.held_stream_state(request_id)
        if state["completed"] or state["disconnect"] is not None:
            self.record_contract(phase, stage, "held-http-stream-open-before-input", {
                "request_id": request_id, "stream_state": state,
            })

    def capture_stage(self, phase: InterruptionProcess, stage: str,
                      expected_texts: list[str], *, busy: bool,
                      require_text_for_ready: list[str] | None = None,
                      timeout: float | None = None) -> tuple[dict[str, object], list[str], list[str]]:
        def ready(rows: list[str], _snapshot: dict[str, object]) -> bool:
            screen = rows[-10:]
            if not self.has_composer(screen, 40) or self.has_busy(screen) != busy:
                return False
            return all(len(self.exact_row_offsets(rows, text, 40)) >= 1
                       for text in (require_text_for_ready or []))

        snapshot, history, screen = phase.capture_until(
            stage, ready, timeout=timeout or self.timeout, expected_size=(40, 10),
        )
        self.assert_stage(phase, stage, snapshot, history, screen, expected_texts, busy=busy)
        phase.write_observation(stage, snapshot, history, screen, {
            "expected_rows": expected_texts,
            "busy_expected": busy,
            "model_request_count": self.model.request_count(),
            "capture_generations": [
                item for checkpoint in json.loads((phase.artifacts / "checkpoints.json").read_text())
                if checkpoint["stage"] == stage
                for item in checkpoint["capture_generations"]
            ],
        })
        return snapshot, history, screen

    def assert_request_context(self, phase: InterruptionProcess, request: dict[str, object],
                               prior_entries: list[tuple[str, str, str, str | None]],
                               next_prompt: str, stage: str) -> None:
        messages = request.get("messages")
        expected: list[dict[str, object]] = []
        if self.phases and self.model.requests:
            first_messages = self.model.requests[0].get("messages", [])
            if isinstance(first_messages, list) and first_messages:
                expected.append(dict(first_messages[0]))
        for role, content, entry_kind, cause in prior_entries:
            if entry_kind == "turn_interrupted":
                if cause not in {"user_cancellation", "process_ended"}:
                    self.record_contract(phase, stage, "known-interruption-cause", cause)
                    continue
                cause_index = 0 if cause == "user_cancellation" else 1
                expected.append({"role": "system", "content": ANNOTATIONS[cause_index]})
            else:
                expected.append({"role": role, "content": content})
        expected.append({"role": "user", "content": next_prompt})
        if messages != expected:
            self.record_contract(phase, stage, "exact-model-message-context", {
                "expected": expected, "actual": messages,
            })
        if request.get("method") != "POST" or request.get("path") != "/v1/chat/completions" \
                or request.get("model") != "process-fixture-model" or request.get("stream") is not True \
                or request.get("authorization_matches_synthetic") is not True:
            self.record_contract(phase, stage, "model-request-wire-contract", {
                "method": request.get("method"), "path": request.get("path"),
                "model": request.get("model"), "stream": request.get("stream"),
                "authorization_matches_synthetic": request.get("authorization_matches_synthetic"),
            })

    def database_snapshot(self, phase: InterruptionProcess, label: str,
                          expected_entries: list[tuple[str, str, str, str | None]]) -> dict[str, object]:
        assert self.state_root is not None
        database = self.state_root / "home" / ".pluto" / "pluto.db"
        if not database.is_file():
            self.record_contract(phase, label, "isolated-database-exists", str(database))
            return {"database_path": str(database), "exists": False}
        backup = phase.artifacts / f"{label}.sqlite"
        source = sqlite3.connect(f"file:{database}?mode=ro", uri=True, timeout=4)
        destination: sqlite3.Connection | None = None
        try:
            entries = source.execute(
                "SELECT role, content, entry_kind, interruption_cause FROM messages ORDER BY id"
            ).fetchall()
            sessions = source.execute("SELECT session_id, workspace FROM sessions ORDER BY rowid").fetchall()
            states = source.execute("SELECT session_id, state_json FROM agent_states ORDER BY session_id").fetchall()
            destination = sqlite3.connect(backup)
            source.backup(destination)
        finally:
            if destination is not None:
                destination.close()
            source.close()
        actual_entries = [(str(role), str(content), str(kind), cause)
                          for role, content, kind, cause in entries]
        if actual_entries != expected_entries:
            self.record_contract(phase, label, "exact-persisted-interruption-entries", {
                "expected": expected_entries, "actual": actual_entries,
            })
        expected_session_id = self.session_id
        if len(sessions) != 1 or (expected_session_id is not None and sessions[0][0] != expected_session_id):
            self.record_contract(phase, label, "same-isolated-session-identity", {
                "expected_session_id": expected_session_id, "actual_sessions": sessions,
            })
        expected_workspace = str(self.state_root / "workspace")
        if len(sessions) == 1 and pathlib.Path(str(sessions[0][1])).resolve() != pathlib.Path(expected_workspace).resolve():
            self.record_contract(phase, label, "same-isolated-workspace", {
                "expected": expected_workspace, "actual": sessions[0][1],
            })
        decoded_states = []
        for session_id, serialized in states:
            try:
                decoded = json.loads(serialized)
            except (ValueError, TypeError):
                decoded = serialized
            decoded_states.append({"session_id": session_id, "serialized": serialized, "decoded": decoded})
        if len(states) != 1 or states[0][0] != self.session_id:
            self.record_contract(phase, label, "single-session-state-record", states)
        elif decoded_states[0]["decoded"] != "Idle":
            self.record_contract(phase, label, "persisted-agent-state-idle", decoded_states[0])
        receipt = {
            "database_path": str(database),
            "backup_path": str(backup),
            "database_sha256": hashlib.sha256(backup.read_bytes()).hexdigest(),
            "entries": actual_entries,
            "sessions": sessions,
            "states": decoded_states,
        }
        write_json(phase.artifacts / f"{label}.json", receipt)
        return receipt

    def read_session_id(self, phase: InterruptionProcess) -> str | None:
        assert self.state_root is not None
        database = self.state_root / "home" / ".pluto" / "pluto.db"
        if not database.is_file():
            return None
        connection = sqlite3.connect(f"file:{database}?mode=ro", uri=True, timeout=4)
        try:
            sessions = connection.execute("SELECT session_id FROM sessions ORDER BY rowid").fetchall()
        finally:
            connection.close()
        if len(sessions) != 1:
            self.record_contract(phase, "session-identity", "one-session", sessions)
            return str(sessions[0][0]) if sessions else None
        return str(sessions[0][0])

    def assert_requests_count(self, phase: InterruptionProcess, stage: str, expected: int) -> None:
        actual = self.model.request_count()
        if actual != expected:
            self.record_contract(phase, stage, "exact-provider-request-count", {
                "expected": expected, "actual": actual,
                "unexpected_request_ids": list(self.model.unexpected),
            })

    def bounded_no_request_window(self, phase: InterruptionProcess, stage: str,
                                  expected_count: int, seconds: float) -> dict[str, object]:
        started = time.monotonic()
        captures: list[dict[str, object]] = []
        while time.monotonic() - started < seconds:
            index = len(captures) + 1
            remaining = seconds - (time.monotonic() - started)
            _snapshot, history, screen = self.capture_stage(
                phase, f"{stage}-{index}",
                ([PROMPT_ROWS[0], PARTIALS[0], NOTICES[0], PROMPT_ROWS[1], PARTIALS[1], NOTICES[1]]
                 if stage == "resumed-no-replay"
                 else [PROMPT_ROWS[0], PARTIALS[0], NOTICES[0]]),
                busy=False, timeout=max(1.0, min(self.timeout, remaining + 1.0)),
            )
            count = self.model.request_count()
            captures.append({"index": index, "observed_at_monotonic": time.monotonic(),
                             "request_count": count, "history_rows": len(history),
                             "screen_rows": len(screen)})
            if count != expected_count:
                self.record_contract(phase, stage, "bounded-no-replay-request-count", {
                    "expected": expected_count, "actual": count, "captures": captures,
                })
        ended = time.monotonic()
        receipt = {"stage": stage, "started_monotonic": started, "ended_monotonic": ended,
                   "duration_seconds": ended - started, "expected_request_count": expected_count,
                   "actual_request_count": self.model.request_count(), "captures": captures}
        write_json(phase.artifacts / f"{stage}-window.json", receipt)
        if ended - started < seconds or len(captures) < 2:
            self.record_contract(phase, stage, "bounded-observation-duration", {
                "expected_at_least_seconds": seconds, "actual_seconds": ended - started,
                "stable_capture_sets": len(captures),
            })
        self.assert_requests_count(phase, stage, expected_count)
        return receipt

    def wait_for_process_exit(self, phase: InterruptionProcess, stage: str) -> tuple[int | None, dict[str, object] | None]:
        assert phase.runtime_root is not None
        status_path = phase.runtime_root / "process-status.json"
        pid_path = phase.runtime_root / "pluto.pid"
        deadline = time.monotonic() + self.timeout
        while time.monotonic() < deadline and not status_path.exists():
            time.sleep(POLL_SECONDS)
        status = json.loads(status_path.read_text(encoding="utf-8")) if status_path.exists() else None
        if status is None:
            raise TimeoutError(f"process exit: {stage} did not produce process-status.json")
        pid = int(pid_path.read_text(encoding="ascii").strip()) if pid_path.exists() else None
        if pid is None:
            self.record_contract(phase, stage, "actual-pluto-pid-recorded", None)
        else:
            if pid not in self.process_ids:
                self.record_contract(phase, stage, "pid-was-recorded-at-launch", {
                    "recorded_process_ids": self.process_ids, "exited_pid": pid,
                })
            if phase.process_alive(pid):
                self.record_contract(phase, stage, "pluto-process-exited", {"pid": pid, "alive": True})
        if status.get("returncode") != 0:
            self.record_contract(phase, stage, "clean-pluto-exit", status)
        return pid, status

    def release_phase_pane(self, phase: InterruptionProcess, label: str) -> None:
        assert phase.runtime_root is not None
        (phase.runtime_root / "exit-release").write_text(f"release {label}\n", encoding="ascii")
        deadline = time.monotonic() + min(self.timeout, 10)
        while time.monotonic() < deadline:
            listed = phase.wez_cli("list", "--format", "json", label=f"{label}-pane-list")
            panes = json.loads(listed.stdout.decode("utf-8"))
            if all(str(pane.get("pane_id")) != str(phase.pane_ids["target_pane_id"]) for pane in panes):
                return
            time.sleep(POLL_SECONDS)
        self.record_contract(phase, label, "owned-process-pane-closes-after-release", {
            "pane_id": phase.pane_ids.get("target_pane_id"),
        })

    def run_lifecycle(self) -> dict[str, object]:
        RUNTIME_BASE.mkdir(mode=0o700, parents=True, exist_ok=True)
        self.state_root = pathlib.Path(tempfile.mkdtemp(prefix="interrupt-state-", dir=RUNTIME_BASE))
        os.chmod(self.state_root, 0o700)
        run_process.write_json(self.artifacts / "fixture.json", {
            "prompts": PROMPTS, "partial_answers": PARTIALS, "completion": COMPLETION,
            "interruption_annotations": ANNOTATIONS, "visible_notices": NOTICES,
            "hold_watchdog_seconds": HOLD_TIMEOUT,
            "no_replay_observation_seconds": NO_REPLAY_SECONDS,
        })

        first = self.new_phase("phase1")
        first_pid_path = first.runtime_root / "pluto.pid" if first.runtime_root else None
        if first_pid_path is None:
            raise ProbeError("phase one has no private runtime root")
        first_pid = int(first_pid_path.read_text(encoding="ascii").strip())
        self.process_ids.append(first_pid)
        first.send_keys(PROMPTS[0] + "\r", "phase1-keyboard-submit-first")
        cancel_request = self.model.wait_for_kind("cancel-partial", self.timeout)
        cancel_snapshot, cancel_history, cancel_screen = self.capture_stage(
            first, "cancel-stream-held", [PROMPT_ROWS[0], PARTIALS[0]], busy=True,
            require_text_for_ready=[PARTIALS[0]],
        )
        self.assert_stream_still_held(first, "cancel-stream-held", cancel_request)
        self.assert_request_context(first, cancel_request, [], PROMPTS[0], "request-cancel-partial")
        first.write_observation("cancel-stream-held", cancel_snapshot, cancel_history, cancel_screen, {
            "request": cancel_request, "http_stream_open": True,
        })
        self.assert_stream_still_held(first, "before-escape", cancel_request)
        first.send_keys("\x1b", "phase1-keyboard-escape-cancel")
        cancel_disconnect = self.model.wait_disconnect(int(cancel_request["index"]), self.timeout)
        cancelled_snapshot, cancelled_history, cancelled_screen = self.capture_stage(
            first, "cancelled-idle", [PROMPT_ROWS[0], PARTIALS[0], NOTICES[0]], busy=False,
        )
        self.assert_requests_count(first, "cancelled-idle", 1)
        expected_after_cancel = [
            ("user", PROMPTS[0], "message", None),
            ("assistant", PARTIALS[0], "message", None),
            ("system", "", "turn_interrupted", "user_cancellation"),
        ]
        self.session_id = self.read_session_id(first)
        cancel_db = self.database_snapshot(first, "cancelled-idle", expected_after_cancel)
        first.write_observation("cancelled-idle", cancelled_snapshot, cancelled_history, cancelled_screen, {
            "client_disconnect": cancel_disconnect, "database": cancel_db,
            "session_id": self.session_id,
        })
        self.bounded_no_request_window(first, "cancelled-idle-no-follow-up", 1, NO_REPLAY_SECONDS)

        first.send_keys(PROMPTS[1] + "\r", "phase1-keyboard-submit-second")
        exit_request = self.model.wait_for_kind("exit-partial", self.timeout)
        self.assert_request_context(first, exit_request, expected_after_cancel, PROMPTS[1],
                                    "request-exit-partial")
        second_snapshot, second_history, second_screen = self.capture_stage(
            first, "second-stream-held",
            [PROMPT_ROWS[0], PARTIALS[0], NOTICES[0], PROMPT_ROWS[1], PARTIALS[1]],
            busy=True, require_text_for_ready=[PARTIALS[1]],
        )
        self.assert_stream_still_held(first, "second-stream-held", exit_request)
        first.write_observation("second-stream-held", second_snapshot, second_history, second_screen, {
            "request": exit_request, "http_stream_open": True,
        })

        self.assert_stream_still_held(first, "before-active-ctrl-c", exit_request)
        first.send_keys("\x03", "phase1-active-double-ctrl-c-first")
        confirmation_snapshot, confirmation_history, confirmation_screen = first.capture_until(
            "active-exit-confirmation", lambda rows, _snapshot: any(
                "Press Ctrl+C again to exit" in row for row in rows[-10:]
            ), timeout=self.timeout, expected_size=(40, 10),
        )
        first.write_observation("active-exit-confirmation", confirmation_snapshot,
                                confirmation_history, confirmation_screen, {
                                    "request_index": exit_request["index"],
                                    "http_stream_open": True,
                                })
        self.assert_stream_still_held(first, "before-active-ctrl-c-confirmation", exit_request)
        first.send_keys("\x03", "phase1-active-double-ctrl-c-second")
        first_pid_result, first_status = self.wait_for_process_exit(first, "process-ended-exit")
        exit_disconnect = self.model.wait_disconnect(int(exit_request["index"]), self.timeout)
        ended_snapshot, ended_history, ended_screen = first.capture_until(
            "process-ended-exit", lambda _rows, _snapshot: True,
            timeout=self.timeout, expected_size=(40, 10),
        )
        self.assert_expected_rows(first, "process-ended-exit", ended_snapshot,
                                  ended_history, ended_screen,
                                  [PROMPT_ROWS[0], PARTIALS[0], NOTICES[0],
                                   PROMPT_ROWS[1], PARTIALS[1]])
        first.write_observation("process-ended-exit", ended_snapshot, ended_history, ended_screen, {
            "process_status": first_status, "pluto_pid": first_pid_result,
            "client_disconnect": exit_disconnect,
        })
        first_entries = [
            *expected_after_cancel,
            ("user", PROMPTS[1], "message", None),
            ("assistant", PARTIALS[1], "message", None),
            ("system", "", "turn_interrupted", "process_ended"),
        ]
        first_db = self.database_snapshot(first, "process-ended-exit", first_entries)
        first.write_observation("process-ended-exit", ended_snapshot, ended_history, ended_screen, {
            "process_status": first_status, "pluto_pid": first_pid_result,
            "client_disconnect": exit_disconnect, "database": first_db,
        })
        self.release_phase_pane(first, "phase1-exit")
        first.close()

        second = self.new_phase("phase2", resume_latest=True)
        second_pid_path = second.runtime_root / "pluto.pid" if second.runtime_root else None
        if second_pid_path is None:
            raise ProbeError("phase two has no private runtime root")
        second_pid = int(second_pid_path.read_text(encoding="ascii").strip())
        if second_pid == first_pid:
            self.record_contract(second, "resume-process-identity", "distinct-pluto-pid", {
                "first_pid": first_pid, "resume_pid": second_pid,
            })
        self.process_ids.append(second_pid)
        resumed_snapshot, resumed_history, resumed_screen = self.capture_stage(
            second, "resumed-no-replay",
            [PROMPT_ROWS[0], PARTIALS[0], NOTICES[0], PROMPT_ROWS[1], PARTIALS[1], NOTICES[1]],
            busy=False,
        )
        self.assert_requests_count(second, "resumed-no-replay", 2)
        resumed_db = self.database_snapshot(second, "resumed-no-replay", first_entries)
        second_session = self.read_session_id(second)
        if second_session != self.session_id:
            self.record_contract(second, "resumed-no-replay", "same-session-resumed", {
                "first_session_id": self.session_id, "second_session_id": second_session,
            })
        second.write_observation("resumed-no-replay", resumed_snapshot,
                                 resumed_history, resumed_screen, {
                                     "process_pid": second_pid,
                                     "session_id": second_session,
                                     "database": resumed_db,
                                     "provider_requests": self.model.request_count(),
                                 })
        no_replay = self.bounded_no_request_window(second, "resumed-no-replay", 2,
                                                   NO_REPLAY_SECONDS)

        second.send_keys(PROMPTS[2] + "\r", "phase2-keyboard-submit-third")
        complete_request = self.model.wait_for_kind("resume-completion", self.timeout)
        self.assert_request_context(second, complete_request, first_entries, PROMPTS[2],
                                    "request-resumed-completion")
        complete_snapshot, complete_history, complete_screen = self.capture_stage(
            second, "resumed-third-stream-complete",
            [PROMPT_ROWS[0], PARTIALS[0], NOTICES[0], PROMPT_ROWS[1], PARTIALS[1],
             NOTICES[1], PROMPT_ROWS[2], COMPLETION],
            busy=False, require_text_for_ready=[COMPLETION],
        )
        if not self.model.is_completed(int(complete_request["index"])):
            self.record_contract(second, "resumed-third-stream-complete", "completion-sse-finished",
                                 complete_request)
        expected_final = [
            *first_entries,
            ("user", PROMPTS[2], "message", None),
            ("assistant", COMPLETION, "message", None),
        ]
        complete_db = self.database_snapshot(second, "resumed-third-stream-complete", expected_final)
        self.assert_requests_count(second, "resumed-third-stream-complete", 3)
        second.write_observation("resumed-third-stream-complete", complete_snapshot,
                                 complete_history, complete_screen, {
                                     "request": complete_request,
                                     "database": complete_db,
                                     "process_pid": second_pid,
                                     "no_replay_window": no_replay,
                                 })

        second.send_keys("\x03\x03", "phase2-clean-double-ctrl-c")
        second_pid_result, second_status = self.wait_for_process_exit(second, "phase2-clean-exit")
        self.release_phase_pane(second, "phase2-exit")
        second.close()
        self.assert_requests_count(second, "final-request-count", 3)
        model_errors = self.model.errors_snapshot()
        if model_errors:
            self.record_contract(second, "final-request-count", "no-fixture-transport-errors", model_errors)
        self.model.flush_requests()

        contract_failures = list(self.contract_failures)
        for phase in self.phases:
            path = phase.artifacts / "contract-failures.json"
            if path.exists():
                contract_failures.extend(json.loads(path.read_text(encoding="utf-8")))
        deduplicated: list[dict[str, object]] = []
        seen_failures: set[str] = set()
        for failure in contract_failures:
            key = json.dumps(failure, sort_keys=True, separators=(",", ":"))
            if key not in seen_failures:
                seen_failures.add(key)
                deduplicated.append(failure)
        return {
            "status": "passed" if not deduplicated else "contract-failed",
            "contract_failures": deduplicated,
            "requests": self.model.request_count(),
            "completed_requests": sorted(self.model.completed),
            "client_disconnects": self.model.disconnects,
            "unexpected_replays": self.model.unexpected,
            "process_ids": self.process_ids,
            "first_process_status": first_status,
            "resumed_process_status": second_status,
            "session_id": self.session_id,
            "no_replay_window": no_replay,
            "database_entries": expected_final,
        }

    def close(self) -> None:
        for phase in reversed(self.phases):
            try:
                phase.close()
            except Exception as error:
                self.cleanup.append({"operation": "close-process-phase", "error":
                                     f"{type(error).__name__}: {error}"})
        try:
            self.model.close()
            self.cleanup.append({"operation": "model-server-shutdown", "ok": True})
        except Exception as error:
            self.cleanup.append({"operation": "model-server-shutdown", "error":
                                 f"{type(error).__name__}: {error}"})
        if self.state_root is not None and self.state_root.exists():
            try:
                shutil.rmtree(self.state_root)
                self.cleanup.append({"operation": "remove-shared-state-root", "ok": True})
            except OSError as error:
                self.cleanup.append({"operation": "remove-shared-state-root", "error": str(error)})
        for phase in self.phases:
            self.cleanup.extend({"phase": phase.artifacts.name, **entry} for entry in phase.cleanup)
        write_json(self.artifacts / "cleanup.json", self.cleanup)


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", required=True)
    parser.add_argument("--server", required=True, type=pathlib.Path)
    parser.add_argument("--wezterm", required=True, type=pathlib.Path)
    parser.add_argument("--pluto", required=True, type=pathlib.Path)
    parser.add_argument("--artifacts", type=pathlib.Path,
                        default=HERE / "artifacts" / "interruptions")
    parser.add_argument("--timeout-seconds", type=float, default=DEFAULT_TIMEOUT)
    args = parser.parse_args(argv)
    if not 0 < args.timeout_seconds <= 300:
        parser.error("--timeout-seconds must be between 0 and 300")
    return args


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    binaries: dict[str, pathlib.Path] = {}
    for label, path in (("server", args.server), ("wezterm", args.wezterm), ("pluto", args.pluto)):
        try:
            binaries[label] = path.resolve(strict=True)
        except OSError as error:
            print(f"{label} binary is unavailable: {path}: {error}", file=sys.stderr)
            return 2
    run_id = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ") + f"-{os.getpid()}-{uuid.uuid4().hex[:8]}"
    artifact_dir = args.artifacts.resolve() / run_id
    artifact_dir.mkdir(mode=0o700, parents=True)
    result: dict[str, object] = {
        "run_id": run_id,
        "status": "failed",
        "artifact_dir": str(artifact_dir),
        "server_binary": str(binaries["server"]),
        "wezterm_binary": str(binaries["wezterm"]),
        "pluto_binary": str(binaries["pluto"]),
        "pinned_wezterm_version": run_process.PINNED_VERSION,
    }
    probe: InterruptionRun | None = None
    try:
        probe = InterruptionRun(artifact_dir, binaries["server"], binaries["wezterm"],
                                binaries["pluto"], args.timeout_seconds)
        result.update(probe.run_lifecycle())
    except Exception as error:
        result["failure"] = {"kind": type(error).__name__, "message": str(error)}
        print(f"interruption gate failed: {type(error).__name__}: {error}", file=sys.stderr)
    finally:
        if probe is not None:
            probe.close()
        cleanup_failures = [item for item in (probe.cleanup if probe is not None else [])
                            if "error" in item or
                            (item.get("operation") == "wezterm-kill-owned-pane" and
                             item.get("returncode") != 0)]
        if cleanup_failures:
            result["cleanup_failures"] = cleanup_failures
            result["status"] = "failed"
        write_json(artifact_dir / "result.json", result)
        print(f"interruption gate artifacts: {artifact_dir}")
    return 0 if result.get("status") == "passed" else 1


if __name__ == "__main__":
    raise SystemExit(main())
