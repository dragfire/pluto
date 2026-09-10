import json
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest
from harbor.models.agent.context import AgentContext

from harbor_pluto.agent import (
    LocalPlutoAgent,
    PlutoAgent,
    sha256_file,
    trajectory_from_events,
)


def write_events(path: Path) -> None:
    common: dict[str, Any] = {
        "schema_version": "pluto.events/v2",
        "session_id": "session-1",
        "pluto_version": "0.1.0",
        "provider_id": "openai-compatible",
        "model_id": "provider/model",
    }
    events: list[dict[str, Any]] = [
        {"kind": "session_started"},
        {"kind": "user_prompt", "content": "fix it"},
        {"kind": "assistant_delta", "content": "Inspecting."},
        {
            "kind": "tool_started",
            "id": "c1",
            "name": "bash",
            "args": '{"command":"ls"}',
        },
        {
            "kind": "tool_result",
            "id": "c1",
            "name": "bash",
            "output": "ok",
            "status": "ok",
        },
        {"kind": "usage", "input_tokens": 10, "output_tokens": 4},
        {"kind": "assistant_delta", "content": "Done."},
        {"kind": "usage", "input_tokens": 20, "output_tokens": 3},
        {"kind": "terminal", "status": "completed"},
    ]
    records = []
    for sequence, event in enumerate(events, start=1):
        records.append(
            {
                **common,
                "sequence": sequence,
                "timestamp": f"2026-08-03T00:00:0{min(sequence, 9)}Z",
                **event,
            }
        )
    path.write_text("\n".join(json.dumps(record) for record in records) + "\n")


def test_event_conversion_is_atif_17_and_totals_usage(tmp_path: Path) -> None:
    path = tmp_path / "pluto-events.jsonl"
    write_events(path)
    trajectory = trajectory_from_events(
        path,
        instruction=None,
        agent_version="0.1.0",
        model_name="provider/model",
    )
    assert trajectory.schema_version == "ATIF-v1.7"
    assert trajectory.final_metrics
    assert trajectory.final_metrics.total_prompt_tokens == 30
    assert trajectory.final_metrics.total_completion_tokens == 7
    assert trajectory.steps[1].tool_calls
    assert trajectory.steps[1].observation
    assert trajectory.steps[1].reasoning_content is None


def test_event_conversion_rejects_sequence_gap(tmp_path: Path) -> None:
    path = tmp_path / "pluto-events.jsonl"
    write_events(path)
    records = [json.loads(line) for line in path.read_text().splitlines()]
    records[2]["sequence"] = 99
    path.write_text("\n".join(json.dumps(record) for record in records))
    with pytest.raises(ValueError, match="contiguous"):
        trajectory_from_events(
            path,
            instruction=None,
            agent_version="0.1.0",
            model_name="model",
        )


def test_populate_context_writes_trajectory(tmp_path: Path) -> None:
    write_events(tmp_path / "pluto-events.jsonl")
    agent = PlutoAgent(
        logs_dir=tmp_path,
        model_name="provider/model",
        version="0.1.0",
        release_url="https://example.test/pluto",
        release_sha256="a" * 64,
    )
    agent._instruction = "fix it"
    context = AgentContext()
    agent.populate_context_post_run(context)
    assert context.n_input_tokens == 30
    assert context.n_output_tokens == 7
    assert context.metadata
    assert context.metadata["atif_schema"] == "ATIF-v1.7"
    assert (tmp_path / "trajectory.json").exists()


def test_populate_context_tolerates_run_failure_before_events(tmp_path: Path) -> None:
    agent = PlutoAgent(
        logs_dir=tmp_path,
        model_name="provider/model",
        version="0.1.0",
        release_url="https://example.test/pluto",
        release_sha256="a" * 64,
    )
    context = AgentContext()
    agent.populate_context_post_run(context)
    assert context.is_empty()


def test_sha256_file(tmp_path: Path) -> None:
    path = tmp_path / "artifact"
    path.write_bytes(b"pluto")
    assert (
        sha256_file(path)
        == "c48b4df565b0c96f84fedf18f26596ed40aa9f46f11021af7125d34d1d3acffe"
    )


class FakeEnvironment:
    def __init__(self) -> None:
        self.commands: list[dict[str, Any]] = []
        self.default_user = None
        self.task_env_config = SimpleNamespace(workdir="/workspace")

    async def exec(self, **kwargs: Any) -> SimpleNamespace:
        self.commands.append(kwargs)
        return SimpleNamespace(return_code=0, stdout="", stderr="")

    async def upload_file(self, source: Path, target: str) -> None:
        self.commands.append({"upload": target, "content": source.read_text()})


@pytest.mark.asyncio
async def test_install_requires_pinned_artifact(tmp_path: Path) -> None:
    agent = PlutoAgent(logs_dir=tmp_path, model_name="model")
    with pytest.raises(ValueError, match="PLUTO_RELEASE_URL"):
        await agent.install(FakeEnvironment())


@pytest.mark.asyncio
async def test_run_uploads_instruction_and_constructs_headless_command(
    tmp_path: Path,
) -> None:
    agent = PlutoAgent(
        logs_dir=tmp_path,
        model_name="provider/model",
        release_url="https://example.test/pluto",
        release_sha256="a" * 64,
        base_url="https://api.example.test/v1/chat/completions",
    )
    environment = FakeEnvironment()
    await agent.run("do work", environment, AgentContext())
    assert any(
        command.get("upload") == "/logs/agent/instruction.md"
        for command in environment.commands
    )
    execution = next(
        command for command in environment.commands if "command" in command
    )
    assert "pluto run" in execution["command"]
    assert "--workspace /workspace" in execution["command"]
    assert "provider/model" in execution["command"]
    assert "a" * 64 not in execution["command"]
    # The budget dimensions are passed explicitly, and the removed flag is gone
    # rather than aliased — the binary rejects it by name.
    assert "--max-round-trips 800" in execution["command"]
    assert "--max-active-secs 14400" in execution["command"]
    assert "--max-turns" not in execution["command"]
    # Absent by default: an unset token cap must not become a zero or a
    # spuriously large number on the command line.
    assert "--max-total-tokens" not in execution["command"]


async def test_a_configured_token_cap_reaches_the_command_line(tmp_path: Path) -> None:
    agent = PlutoAgent(
        logs_dir=tmp_path,
        model_name="provider/model",
        release_url="https://example.test/pluto",
        release_sha256="a" * 64,
        max_total_tokens=1_000_000,
    )
    environment = FakeEnvironment()
    await agent.run("do work", environment, AgentContext())
    execution = next(
        command for command in environment.commands if "command" in command
    )
    assert "--max-total-tokens 1000000" in execution["command"]


def test_budget_exhaustion_becomes_a_system_step(tmp_path: Path) -> None:
    """A run that stops on its budget must say so in the trajectory.

    The terminal status alone is not enough: a reader comparing runs needs to
    know which dimension ran out, or "stopped early" is indistinguishable from
    "finished".
    """
    path = tmp_path / "pluto-events.jsonl"
    common: dict[str, Any] = {
        "schema_version": "pluto.events/v2",
        "session_id": "session-1",
        "pluto_version": "0.1.0",
        "provider_id": "openai-compatible",
        "model_id": "provider/model",
    }
    events: list[dict[str, Any]] = [
        {"kind": "session_started"},
        {"kind": "user_prompt", "content": "fix it"},
        {"kind": "assistant_delta", "content": "Working."},
        {
            "kind": "warning",
            "warning": "token_usage_unavailable",
            "message": "no usage",
        },
        {
            "kind": "budget_exhausted",
            "budget": "round_trips",
            "limit": 800,
            "usage": {
                "round_trips": 800,
                "active_millis": 1234,
                "tool_calls": 42,
                "reported_input_tokens": 10,
                "reported_output_tokens": 5,
            },
        },
        {"kind": "terminal", "status": "budget_exhausted"},
    ]
    records = []
    for sequence, event in enumerate(events, start=1):
        records.append(
            {
                **common,
                "sequence": sequence,
                "timestamp": f"2026-08-03T00:00:0{min(sequence, 9)}Z",
                **event,
            }
        )
    path.write_text("\n".join(json.dumps(record) for record in records) + "\n")

    trajectory = trajectory_from_events(
        path,
        instruction=None,
        agent_version="0.1.0",
        model_name="provider/model",
    )
    assert trajectory.final_metrics
    assert trajectory.final_metrics.extra["terminal_status"] == "budget_exhausted"
    messages = [step.message for step in trajectory.steps if step.source == "system"]
    assert any("round_trips budget exhausted" in str(message) for message in messages)
    assert any("limit 800" in str(message) for message in messages)
    assert any("no usage" in str(message) for message in messages)


def test_local_agent_rejects_wrong_host_checksum(tmp_path: Path) -> None:
    binary = tmp_path / "pluto"
    binary.write_bytes(b"pluto")
    with pytest.raises(ValueError, match="checksum mismatch"):
        LocalPlutoAgent(
            logs_dir=tmp_path,
            model_name="model",
            local_binary_path=str(binary),
            local_binary_sha256="a" * 64,
        )


@pytest.mark.asyncio
async def test_local_agent_uploads_and_revalidates_binary(tmp_path: Path) -> None:
    binary = tmp_path / "pluto"
    binary.write_bytes(b"pluto")
    environment = FakeEnvironment()
    agent = LocalPlutoAgent(
        logs_dir=tmp_path,
        model_name="model",
        local_binary_path=str(binary),
    )
    await agent.install(environment)
    upload = next(item for item in environment.commands if "upload" in item)
    assert upload["upload"] == "/tmp/pluto-local-upload"
    execution = next(item for item in environment.commands if "command" in item)
    command = execution["command"]
    assert 'arch="$(uname -m)"' in command
    assert agent.local_binary_sha256 in command
    assert "install -m 0555" in command
    assert "/installed-agent/pluto --version" in command


def test_local_agent_reuses_production_run_and_conversion() -> None:
    assert LocalPlutoAgent.run is PlutoAgent.run
    assert (
        LocalPlutoAgent.populate_context_post_run
        is PlutoAgent.populate_context_post_run
    )
