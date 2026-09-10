"""Dependency-free deterministic OpenAI-compatible streaming server."""

from __future__ import annotations

import json
import os
import socket
import time
from dataclasses import dataclass
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any, ClassVar

AUTHORIZATION = "Bearer mock-integration-secret"
MODEL_ID = "mock/pluto-tool-loop"
# The tools this scenario scripts a call to. It must be a *subset* of what the
# agent registers, not the whole registry: the gate configures no tool filter,
# so the agent runs with `ToolFilter::All` and legitimately carries every tool
# the product ships. An equality check here fails whenever the product gains an
# unrelated tool, which is a coupling the scenario never needed.
# `test_required_tools_match_the_scripted_calls` keeps this in step with the
# turns below.
REQUIRED_TOOLS = {"read_file", "write_file", "edit_file", "bash"}
USAGE_BY_TURN = (
    (101, 11),
    (202, 22),
    (303, 33),
    (404, 44),
    (505, 55),
    (606, 66),
)
FINAL_TEXT = "Mock sidecar workflow completed successfully."
FAILURE_SCENARIOS = {
    "none",
    "auth",
    "rate_limit",
    "malformed_sse",
    "disconnect",
    "delay",
}


class RequestError(ValueError):
    """A client request violated the deterministic scenario."""


@dataclass(frozen=True)
class Turn:
    number: int
    tool_results: dict[str, str]


def _as_dict(value: object, label: str) -> dict[str, Any]:
    if not isinstance(value, dict):
        raise RequestError(f"{label} must be an object")
    return value


def validate_request(payload: object) -> Turn:
    body = _as_dict(payload, "request")
    if body.get("model") != MODEL_ID or body.get("stream") is not True:
        raise RequestError("wrong model or streaming mode")
    tools = body.get("tools")
    if not isinstance(tools, list):
        raise RequestError("tools are required")
    names = {
        str(_as_dict(_as_dict(tool, "tool").get("function"), "function").get("name"))
        for tool in tools
    }
    missing = REQUIRED_TOOLS - names
    if missing:
        raise RequestError("tool registry is missing " + ", ".join(sorted(missing)))
    messages = body.get("messages")
    if not isinstance(messages, list) or not messages:
        raise RequestError("messages are required")
    typed = [_as_dict(message, "message") for message in messages]
    tool_messages = [message for message in typed if message.get("role") == "tool"]
    declared: dict[str, str] = {}
    for message in typed:
        calls = message.get("tool_calls")
        if calls is None:
            continue
        if message.get("role") != "assistant" or not isinstance(calls, list):
            raise RequestError("tool calls must belong to an assistant message")
        for call in calls:
            call_object = _as_dict(call, "tool call")
            function = _as_dict(call_object.get("function"), "tool function")
            call_id = call_object.get("id")
            name = function.get("name")
            if not isinstance(call_id, str) or not isinstance(name, str):
                raise RequestError("malformed assistant tool call")
            declared[call_id] = name
    results: dict[str, str] = {}
    for message in tool_messages:
        call_id = message.get("tool_call_id")
        content = message.get("content")
        if not isinstance(call_id, str) or not isinstance(content, str):
            raise RequestError("malformed tool result")
        if call_id in results:
            raise RequestError("duplicate tool result")
        results[call_id] = content

    ids = set(results)
    if ids - declared.keys():
        raise RequestError("tool result has no matching assistant call")
    if not ids:
        if typed[-1].get("role") != "user":
            raise RequestError("initial turn must end with a user message")
        return Turn(1, results)
    initial = {"read-input", "list-app"}
    create = initial | {"create-result"}
    append = create | {"append-result"}
    edit = append | {"edit-result"}
    verify = edit | {"verify-result"}
    if ids == initial:
        if declared != {"read-input": "read_file", "list-app": "bash"}:
            raise RequestError("initial assistant tool calls do not match")
        return Turn(2, results)
    if ids == create:
        if declared.get("create-result") != "write_file":
            raise RequestError("create assistant tool call does not match")
        return Turn(3, results)
    if ids == append:
        if declared.get("append-result") != "write_file":
            raise RequestError("append assistant tool call does not match")
        return Turn(4, results)
    if ids == edit:
        if declared.get("edit-result") != "edit_file":
            raise RequestError("edit assistant tool call does not match")
        return Turn(5, results)
    if ids == verify:
        if declared.get("verify-result") != "bash":
            raise RequestError("verification assistant tool call does not match")
        return Turn(6, results)
    raise RequestError("wrong tool-result IDs or unexpected turn order")


def _chunk(
    delta: dict[str, Any], *, finish_reason: str | None = None
) -> dict[str, Any]:
    return {
        "id": "chatcmpl-mock",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": MODEL_ID,
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
    }


def _tool_part(
    index: int,
    *,
    call_id: str | None = None,
    name: str | None = None,
    arguments: str | None = None,
) -> dict[str, Any]:
    function: dict[str, str] = {}
    if name is not None:
        function["name"] = name
    if arguments is not None:
        function["arguments"] = arguments
    part: dict[str, Any] = {"index": index, "function": function}
    if call_id is not None:
        part.update({"id": call_id, "type": "function"})
    return part


def response_chunks(turn: Turn) -> list[dict[str, Any]]:
    chunks = [_chunk({"reasoning": f"private-turn-{turn.number}"})]
    prompt, completion = USAGE_BY_TURN[turn.number - 1]
    usage_chunk = {
        "id": "chatcmpl-mock",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": MODEL_ID,
        "choices": [],
        "usage": {
            "prompt_tokens": prompt,
            "completion_tokens": completion,
            "total_tokens": prompt + completion,
        },
    }
    if turn.number == 1:
        chunks.extend(
            [
                _chunk(
                    {
                        "tool_calls": [
                            _tool_part(0, call_id="read-input", name="read_"),
                            _tool_part(1, call_id="list-app", name="ba"),
                        ]
                    }
                ),
                _chunk(
                    {
                        "tool_calls": [
                            _tool_part(
                                0, name="file", arguments='{"absolute_path":"/app/'
                            ),
                            _tool_part(1, name="sh", arguments='{"command":"ls -la /'),
                        ]
                    }
                ),
                _chunk(
                    {
                        "tool_calls": [
                            _tool_part(
                                0,
                                arguments=(
                                    'input.txt","start_line":1,"line_count":1,'
                                    '"include_line_numbers":true,"include_metadata":true}'
                                ),
                            ),
                            _tool_part(1, arguments='app"}'),
                        ]
                    },
                    finish_reason="tool_calls",
                ),
            ]
        )
    elif turn.number == 2:
        chunks.extend(
            [
                _chunk(
                    {
                        "tool_calls": [
                            _tool_part(0, call_id="create-result", name="write_")
                        ]
                    }
                ),
                _chunk(
                    {
                        "tool_calls": [
                            _tool_part(
                                0,
                                name="file",
                                arguments=(
                                    '{"absolute_path":"/app/result.txt",'
                                    '"content":"mock-created\\n","mode":"cre'
                                ),
                            )
                        ]
                    }
                ),
                _chunk(
                    {"tool_calls": [_tool_part(0, arguments='ate"}')]},
                    finish_reason="tool_calls",
                ),
            ]
        )
    elif turn.number == 3:
        chunks.extend(
            [
                _chunk(
                    {
                        "tool_calls": [
                            _tool_part(0, call_id="append-result", name="write_")
                        ]
                    }
                ),
                _chunk(
                    {
                        "tool_calls": [
                            _tool_part(
                                0,
                                name="file",
                                arguments=(
                                    '{"absolute_path":"/app/result.txt","content":"append-me\\n",'
                                    '"mode":"append","expected_sha256":"5dbc24597d0c0285020b5914030833'
                                ),
                            )
                        ]
                    }
                ),
                _chunk(
                    {
                        "tool_calls": [
                            _tool_part(
                                0, arguments='c658d3d8f696abb52594145e57f55ce51d"}'
                            )
                        ]
                    },
                    finish_reason="tool_calls",
                ),
            ]
        )
    elif turn.number == 4:
        chunks.extend(
            [
                _chunk(
                    {"tool_calls": [_tool_part(0, call_id="edit-result", name="edit_")]}
                ),
                _chunk(
                    {
                        "tool_calls": [
                            _tool_part(
                                0,
                                name="file",
                                arguments=(
                                    '{"absolute_path":"/app/result.txt","edits":[{"old_text":"mock-created\\n'
                                    'append-me\\n","new_text":"mock-sidecar-ok\\n"}],"expected_sha256":"'
                                ),
                            )
                        ]
                    }
                ),
                _chunk(
                    {
                        "tool_calls": [
                            _tool_part(
                                0,
                                arguments='7177b4aaff7449c4cedbc808fc4a9a38d50bb6398c69e50b17d4ab4baa4066aa"}',
                            )
                        ]
                    },
                    finish_reason="tool_calls",
                ),
            ]
        )
    elif turn.number == 5:
        command = (
            'test "$(cat /app/result.txt)" = mock-sidecar-ok && '
            'test -z "${MOCK_OPENAI_API_KEY+x}" && '
            "printf 'result-ok credential-unavailable\\n'"
        )
        encoded = json.dumps({"command": command}, separators=(",", ":"))
        midpoint = len(encoded) // 2
        chunks.extend(
            [
                _chunk(
                    {"tool_calls": [_tool_part(0, call_id="verify-result", name="ba")]}
                ),
                _chunk(
                    {
                        "tool_calls": [
                            _tool_part(0, name="sh", arguments=encoded[:midpoint])
                        ]
                    }
                ),
                _chunk(
                    {"tool_calls": [_tool_part(0, arguments=encoded[midpoint:])]},
                    finish_reason="tool_calls",
                ),
            ]
        )
    else:
        chunks.extend(
            [
                _chunk({"content": "Mock sidecar workflow "}),
                usage_chunk,
                _chunk({"content": "completed successfully."}, finish_reason="stop"),
            ]
        )
    if turn.number != 6:
        chunks.append(usage_chunk)
    return chunks


def frame_sse(chunks: list[dict[str, Any]]) -> bytes:
    frames = [
        f"data: {json.dumps(chunk, separators=(',', ':'))}\n\n".encode()
        for chunk in chunks
    ]
    frames.append(b"data: [DONE]\n\n")
    return b"".join(frames)


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "mock-openai"
    sys_version = ""
    failure_scenario: ClassVar[str] = os.environ.get("MOCK_OPENAI_FAILURE", "none")
    delay_seconds: ClassVar[float] = float(
        os.environ.get("MOCK_OPENAI_DELAY_SECONDS", "130")
    )

    def log_message(self, format: str, *args: object) -> None:
        print(f"{self.address_string()} {format % args}", flush=True)

    def _error(self, status: HTTPStatus, message: str) -> None:
        data = json.dumps({"error": {"message": message}}).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self) -> None:
        if self.path != "/healthz":
            self._error(HTTPStatus.NOT_FOUND, "not found")
            return
        data = b"ok\n"
        self.send_response(HTTPStatus.OK)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self) -> None:
        if self.path != "/v1/chat/completions":
            self._error(HTTPStatus.NOT_FOUND, "not found")
            return
        if self.failure_scenario == "auth":
            self._error(HTTPStatus.UNAUTHORIZED, "scripted authentication failure")
            return
        if self.headers.get("Authorization") != AUTHORIZATION:
            self._error(HTTPStatus.UNAUTHORIZED, "incorrect authorization")
            return
        if self.failure_scenario == "rate_limit":
            self._error(HTTPStatus.TOO_MANY_REQUESTS, "scripted rate limit")
            return
        try:
            length = int(self.headers.get("Content-Length", ""))
            payload = json.loads(self.rfile.read(length))
            turn = validate_request(payload)
        except (ValueError, json.JSONDecodeError) as error:
            self._error(HTTPStatus.BAD_REQUEST, str(error))
            return
        if self.failure_scenario == "delay":
            time.sleep(self.delay_seconds)
        if self.failure_scenario == "disconnect":
            self.connection.shutdown(socket.SHUT_RDWR)
            self.connection.close()
            return
        self.send_response(HTTPStatus.OK)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()
        if self.failure_scenario == "malformed_sse":
            self.wfile.write(b"data: {not-json}\n\n")
        else:
            self.wfile.write(frame_sse(response_chunks(turn)))
        self.wfile.flush()


def main() -> None:
    if Handler.failure_scenario not in FAILURE_SCENARIOS:
        raise ValueError(f"unknown failure scenario: {Handler.failure_scenario}")
    server = ThreadingHTTPServer(("0.0.0.0", 8080), Handler)
    server.serve_forever()


if __name__ == "__main__":
    main()
