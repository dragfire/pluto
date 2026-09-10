import http.client
import json
import threading
import urllib.error
import urllib.request
from http.server import ThreadingHTTPServer
from pathlib import Path
from typing import Any

import pytest
from harbor.models.task.config import NetworkMode, TaskConfig

from mock_openai.run_gate import (
    CREDENTIAL,
    harbor_command,
    local_selection,
    release_selection,
    scenario_hash,
)
from mock_openai.server import (
    AUTHORIZATION,
    FINAL_TEXT,
    MODEL_ID,
    REQUIRED_TOOLS,
    Handler,
    Turn,
    frame_sse,
    response_chunks,
    validate_request,
)


def tool_registry() -> list[dict[str, Any]]:
    return [
        {"type": "function", "function": {"name": name, "parameters": {}}}
        for name in sorted(REQUIRED_TOOLS)
    ]


def assistant_call(call_id: str, name: str, arguments: str = "{}") -> dict[str, Any]:
    return {
        "role": "assistant",
        "tool_calls": [
            {
                "id": call_id,
                "type": "function",
                "function": {"name": name, "arguments": arguments},
            }
        ],
    }


def request(messages: list[dict[str, Any]]) -> dict[str, Any]:
    return {
        "model": MODEL_ID,
        "stream": True,
        "tools": tool_registry(),
        "messages": messages,
    }


def tool_result(call_id: str, content: str = "ok") -> dict[str, str]:
    return {"role": "tool", "tool_call_id": call_id, "content": content}


def first_results() -> list[dict[str, Any]]:
    return [
        {"role": "user", "content": "do work"},
        {
            "role": "assistant",
            "tool_calls": [
                {
                    "id": "read-input",
                    "type": "function",
                    "function": {
                        "name": "read_file",
                        "arguments": (
                            '{"absolute_path":"/app/input.txt","start_line":1,'
                            '"line_count":1,"include_line_numbers":true,'
                            '"include_metadata":true}'
                        ),
                    },
                },
                {
                    "id": "list-app",
                    "type": "function",
                    "function": {
                        "name": "bash",
                        "arguments": '{"command":"ls -la /app"}',
                    },
                },
            ],
        },
        tool_result("read-input", "deterministic mock input\n"),
        tool_result("list-app", "input.txt\n"),
    ]


def scripted_tool_names() -> set[str]:
    """Every tool name the scenario drives, read off the turns themselves."""
    messages = first_results()
    messages.extend(
        [
            assistant_call("create-result", "write_file"),
            assistant_call("append-result", "write_file"),
            assistant_call("edit-result", "edit_file"),
            assistant_call("verify-result", "bash"),
        ]
    )
    return {
        str(call["function"]["name"])
        for message in messages
        for call in message.get("tool_calls", [])
    }


def test_required_tools_match_the_scripted_calls() -> None:
    """`REQUIRED_TOOLS` is what the scenario calls, derived rather than restated.

    Without this, adding a turn that calls a fifth tool would leave
    `REQUIRED_TOOLS` behind and the registry check would stop guarding it.
    """
    assert REQUIRED_TOOLS == scripted_tool_names()


def test_a_registry_missing_a_scripted_tool_is_rejected_by_name() -> None:
    """The defect the check exists to catch: a build whose agent cannot run the
    scenario, because a tool it scripts is not registered."""
    for absent in sorted(REQUIRED_TOOLS):
        payload = request([{"role": "user", "content": "do work"}])
        payload["tools"] = [
            tool for tool in tool_registry() if tool["function"]["name"] != absent
        ]
        with pytest.raises(ValueError, match=f"missing {absent}"):
            validate_request(payload)


def test_a_registry_carrying_extra_tools_is_accepted() -> None:
    """The gate configures no tool filter, so the agent runs with every tool the
    product ships. Requiring an exact set made this scenario fail whenever an
    unrelated tool was added, which is what it did."""
    payload = request([{"role": "user", "content": "do work"}])
    payload["tools"] = tool_registry() + [
        {"type": "function", "function": {"name": name, "parameters": {}}}
        for name in ("list_directory", "search_files", "update_plan", "web_search")
    ]
    assert validate_request(payload) == Turn(1, {})


def test_initial_request_and_idempotent_retry() -> None:
    payload = request([{"role": "user", "content": "do work"}])
    assert validate_request(payload) == Turn(1, {})
    assert validate_request(payload) == Turn(1, {})


def test_request_history_drives_all_turns() -> None:
    messages = first_results()
    assert validate_request(request(messages)).number == 2
    messages.extend(
        [
            assistant_call("create-result", "write_file"),
            tool_result("create-result"),
        ]
    )
    assert validate_request(request(messages)).number == 3
    messages.extend(
        [assistant_call("append-result", "write_file"), tool_result("append-result")]
    )
    assert validate_request(request(messages)).number == 4
    messages.extend(
        [assistant_call("edit-result", "edit_file"), tool_result("edit-result")]
    )
    assert validate_request(request(messages)).number == 5
    messages.extend(
        [assistant_call("verify-result", "bash"), tool_result("verify-result")]
    )
    assert validate_request(request(messages)).number == 6


@pytest.mark.parametrize(
    "mutation,match",
    [
        (lambda body: body.update(model="wrong"), "wrong model"),
        (lambda body: body.pop("tools"), "tools are required"),
        (
            lambda body: body["messages"].append(tool_result("unknown")),
            "no matching assistant",
        ),
    ],
)
def test_request_validation_rejects_malformed_history(
    mutation: Any, match: str
) -> None:
    payload = request([{"role": "user", "content": "do work"}])
    mutation(payload)
    with pytest.raises(ValueError, match=match):
        validate_request(payload)


def test_sse_is_framed_split_and_done() -> None:
    chunks = response_chunks(Turn(1, {}))
    payload = frame_sse(chunks).decode()
    assert payload.endswith("data: [DONE]\n\n")
    assert '"name":"read_"' in payload
    assert '"name":"file"' in payload
    assert '"arguments":"{\\"absolute_path\\":\\"/app/' in payload
    assert "private-turn-1" in payload
    assert '"usage":' in payload


def test_final_response_is_streamed() -> None:
    payload = frame_sse(response_chunks(Turn(6, {}))).decode()
    assert FINAL_TEXT not in payload
    assert "Mock sidecar workflow " in payload
    assert "completed successfully." in payload


def _serve_once(
    scenario: str, *, authorization: str = AUTHORIZATION, timeout: float = 1
) -> tuple[int, bytes]:
    handler = type(
        "ScenarioHandler",
        (Handler,),
        {"failure_scenario": scenario, "delay_seconds": 0.05},
    )
    server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    payload = json_bytes(request([{"role": "user", "content": "do work"}]))
    request_object = urllib.request.Request(
        f"http://127.0.0.1:{server.server_port}/v1/chat/completions",
        data=payload,
        headers={
            "Authorization": authorization,
            "Content-Type": "application/json",
        },
    )
    try:
        with urllib.request.urlopen(request_object, timeout=timeout) as response:
            return response.status, response.read()
    except urllib.error.HTTPError as error:
        return error.code, error.read()
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


def json_bytes(value: object) -> bytes:
    return json.dumps(value).encode()


def test_http_authorization_and_rate_limit_failures() -> None:
    assert _serve_once("none", authorization="Bearer wrong")[0] == 401
    assert _serve_once("auth")[0] == 401
    assert _serve_once("rate_limit")[0] == 429


def test_http_malformed_stream_scenario() -> None:
    status, body = _serve_once("malformed_sse")
    assert status == 200
    assert body == b"data: {not-json}\n\n"


def test_http_disconnect_scenario() -> None:
    with pytest.raises(http.client.RemoteDisconnected):
        _serve_once("disconnect")


def test_http_delay_scenario_times_out() -> None:
    with pytest.raises(TimeoutError):
        _serve_once("delay", timeout=0.001)


def test_local_selection_locks_checksum_and_agent_command(tmp_path: Path) -> None:
    binary = tmp_path / "pluto"
    binary.write_bytes(b"binary")
    selection = local_selection(binary)
    command = harbor_command(selection, tmp_path / "jobs", False)
    assert selection.agent.endswith(":LocalPlutoAgent")
    assert any(item == f"local_binary_sha256={selection.checksum}" for item in command)
    assert not any(
        CREDENTIAL in item
        for item in command
        if item != f"MOCK_OPENAI_API_KEY={CREDENTIAL}"
    )
    assert "--no-delete" not in command


def test_release_selection_requires_https_and_checksum() -> None:
    with pytest.raises(ValueError, match="HTTPS"):
        release_selection("http://example.test/pluto", "a" * 64)
    with pytest.raises(ValueError, match="64 hexadecimal"):
        release_selection("https://example.test/pluto", "invalid")
    selection = release_selection("https://example.test/pluto", "A" * 64)
    assert selection.checksum == "a" * 64


def test_scenario_hash_is_stable() -> None:
    assert scenario_hash() == scenario_hash()


def test_mock_task_keeps_agent_network_public() -> None:
    task_path = (
        Path(__file__).parents[1] / "mock_openai" / "tasks" / "tool-loop" / "task.toml"
    )
    config = TaskConfig.model_validate_toml(task_path.read_text())
    assert config.agent.network_mode is NetworkMode.PUBLIC
    assert config.verifier.network_mode is NetworkMode.PUBLIC
    assert config.environment.network_mode is NetworkMode.PUBLIC
