import hashlib
import json
import shlex
import tempfile
from pathlib import Path, PurePosixPath
from typing import Any, ClassVar, override

from harbor.agents.installed.base import (
    AgentAuthenticationError,
    ApiConnectionClosedError,
    ApiRateLimitError,
    BaseInstalledAgent,
    ErrorPattern,
    NetworkConnectionError,
    NonZeroAgentExitCodeError,
    with_prompt_template,
)
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext
from harbor.models.trajectories import (
    Agent,
    FinalMetrics,
    Metrics,
    Observation,
    ObservationResult,
    Step,
    ToolCall,
    Trajectory,
)

HARBOR_COMMIT = "97e65926410ba6b9cef15cd5d9bf9a0c700cef26"
EVENT_SCHEMA = "pluto.events/v3"
ATIF_SCHEMA = "ATIF-v1.7"


class PlutoAgent(BaseInstalledAgent):
    SUPPORTS_ATIF = True
    SUPPORTS_WINDOWS = False
    ERROR_PATTERNS: ClassVar[list[ErrorPattern]] = [
        ErrorPattern(
            r"missing provider credential|401|unauthorized|authentication failed",
            AgentAuthenticationError,
        ),
        ErrorPattern(r"429|rate.?limit|too many requests", ApiRateLimitError),
        ErrorPattern(
            r"stream closed|connection reset|connection closed",
            ApiConnectionClosedError,
        ),
        ErrorPattern(
            r"could not resolve|connection refused|timed out|TLS|certificate",
            NetworkConnectionError,
        ),
        *BaseInstalledAgent.ERROR_PATTERNS,
    ]

    _BINARY = PurePosixPath("/installed-agent/pluto")
    _EVENTS = PurePosixPath("/logs/agent/pluto-events.jsonl")
    _PROMPT = PurePosixPath("/logs/agent/instruction.md")
    _STATE = PurePosixPath("/logs/agent/state")

    def __init__(
        self,
        *args: Any,
        release_url: str | None = None,
        release_sha256: str | None = None,
        base_url: str | None = None,
        api_key_env: str = "OPENAI_API_KEY",
        max_round_trips: int = 800,
        max_active_secs: int = 14400,
        max_total_tokens: int | None = None,
        command_timeout_secs: int = 120,
        max_output_bytes: int = 65536,
        max_file_bytes: int = 16777216,
        **kwargs: Any,
    ) -> None:
        super().__init__(*args, **kwargs)
        self.release_url = release_url or self._get_env("PLUTO_RELEASE_URL")
        self.release_sha256 = release_sha256 or self._get_env("PLUTO_RELEASE_SHA256")
        self.base_url = (
            base_url
            or self._get_env("OPENAI_BASE_URL")
            or "https://api.openai.com/v1/chat/completions"
        )
        self.api_key_env = api_key_env
        self.max_round_trips = max_round_trips
        self.max_active_secs = max_active_secs
        # Opt-in: provider usage reporting is not universal, so a default cap
        # would look like a guarantee it cannot keep.
        self.max_total_tokens = max_total_tokens
        self.command_timeout_secs = command_timeout_secs
        self.max_output_bytes = max_output_bytes
        self.max_file_bytes = max_file_bytes
        self._instruction: str | None = None

    @staticmethod
    @override
    def name() -> str:
        return "pluto"

    @override
    def get_version_command(self) -> str | None:
        return f"{self._BINARY} --version"

    @override
    async def install(self, environment: BaseEnvironment) -> None:
        if not self.release_url or not self.release_sha256:
            raise ValueError(
                "PLUTO_RELEASE_URL and PLUTO_RELEASE_SHA256 must pin a published artifact"
            )
        await self.ensure_system_dependencies(environment, ("curl", "ca_certificates"))
        url = shlex.quote(self.release_url)
        checksum = shlex.quote(self.release_sha256.lower())
        await self.exec_as_root(
            environment,
            command=(
                "set -euo pipefail; "
                'arch="$(uname -m)"; '
                '[ "$arch" = x86_64 ] || { '
                'echo "Pluto supports Linux x86-64 only, got $arch" >&2; exit 1; }; '
                f"curl --fail --location --proto '=https' --tlsv1.2 "
                f"--output {self._BINARY} {url}; "
                f'actual="$(sha256sum {self._BINARY} | cut -d" " -f1)"; '
                f'[ "$actual" = {checksum} ] || {{ '
                'echo "Pluto checksum mismatch" >&2; exit 1; }; '
                f"chmod 0555 {self._BINARY}; {self._BINARY} --version"
            ),
        )

    @with_prompt_template
    @override
    async def run(
        self,
        instruction: str,
        environment: BaseEnvironment,
        context: AgentContext,
    ) -> None:
        del context
        if not self.model_name:
            raise ValueError("Pluto requires Harbor model_name")
        self._instruction = instruction
        with tempfile.TemporaryDirectory(prefix="pluto-instruction-") as temp:
            local_prompt = Path(temp) / "instruction.md"
            local_prompt.write_text(instruction)
            await environment.upload_file(local_prompt, str(self._PROMPT))

        workspace = environment.task_env_config.workdir or "."
        arguments = [
            str(self._BINARY),
            "run",
            "--prompt-file",
            str(self._PROMPT),
            "--workspace",
            workspace,
            "--state-dir",
            str(self._STATE),
            "--events",
            str(self._EVENTS),
            "--model",
            self.model_name,
            "--base-url",
            self.base_url,
            "--api-key-env",
            self.api_key_env,
            "--max-round-trips",
            str(self.max_round_trips),
            "--max-active-secs",
            str(self.max_active_secs),
            "--command-timeout-secs",
            str(self.command_timeout_secs),
            "--max-output-bytes",
            str(self.max_output_bytes),
            "--max-file-bytes",
            str(self.max_file_bytes),
        ]
        # Omitted when unset rather than passed as a sentinel: the binary reads
        # an absent flag as "no token cap", which is the default.
        if self.max_total_tokens is not None:
            arguments.extend(["--max-total-tokens", str(self.max_total_tokens)])
        command = shlex.join(arguments)
        result = await self.exec_as_agent(
            environment,
            command=command,
            cwd=workspace,
        )
        (self.logs_dir / "pluto-stdout.txt").write_text(result.stdout or "")
        (self.logs_dir / "pluto-stderr.txt").write_text(result.stderr or "")

    @override
    def populate_context_post_run(self, context: AgentContext) -> None:
        events_path = self.logs_dir / self._EVENTS.name
        if not events_path.exists():
            return
        trajectory = trajectory_from_events(
            events_path,
            instruction=self._instruction,
            agent_version=self.version() or "unknown",
            model_name=self.model_name,
        )
        (self.logs_dir / "trajectory.json").write_text(
            json.dumps(trajectory.to_json_dict(), indent=2) + "\n"
        )
        metrics = trajectory.final_metrics
        if metrics:
            context.n_input_tokens = metrics.total_prompt_tokens
            context.n_output_tokens = metrics.total_completion_tokens
        context.metadata = {
            "pluto_event_schema": EVENT_SCHEMA,
            "atif_schema": ATIF_SCHEMA,
            "harbor_commit": HARBOR_COMMIT,
            "pluto_release_sha256": self.release_sha256,
        }


class LocalPlutoAgent(PlutoAgent):
    """Test-only agent that installs a host-built Linux AMD64 Pluto binary."""

    def __init__(
        self,
        *args: Any,
        local_binary_path: str,
        local_binary_sha256: str | None = None,
        **kwargs: Any,
    ) -> None:
        super().__init__(*args, **kwargs)
        self.local_binary_path = Path(local_binary_path).resolve()
        if not self.local_binary_path.is_file():
            raise ValueError(
                f"local Pluto binary does not exist: {self.local_binary_path}"
            )
        actual = sha256_file(self.local_binary_path)
        if local_binary_sha256 and actual != local_binary_sha256.lower():
            raise ValueError("local Pluto binary checksum mismatch")
        self.local_binary_sha256 = actual
        self.release_sha256 = actual

    @override
    async def install(self, environment: BaseEnvironment) -> None:
        upload_path = PurePosixPath("/tmp/pluto-local-upload")
        await environment.upload_file(self.local_binary_path, str(upload_path))
        checksum = shlex.quote(self.local_binary_sha256)
        await self.exec_as_root(
            environment,
            command=(
                "set -euo pipefail; "
                'arch="$(uname -m)"; '
                '[ "$arch" = x86_64 ] || { '
                'echo "Pluto supports Linux x86-64 only, got $arch" >&2; exit 1; }; '
                f'actual="$(sha256sum {upload_path} | cut -d" " -f1)"; '
                f'[ "$actual" = {checksum} ] || {{ '
                'echo "Pluto checksum mismatch after upload" >&2; exit 1; }; '
                "install -d -m 0755 /installed-agent; "
                f"install -m 0555 {upload_path} {self._BINARY}; "
                f"rm -f {upload_path}; "
                f"{self._BINARY} --version"
            ),
        )


def trajectory_from_events(
    path: Path,
    *,
    instruction: str | None,
    agent_version: str,
    model_name: str | None,
) -> Trajectory:
    records = [
        json.loads(line) for line in path.read_text().splitlines() if line.strip()
    ]
    if not records:
        raise ValueError("Pluto event stream is empty")
    for expected, record in enumerate(records, start=1):
        if record.get("schema_version") != EVENT_SCHEMA:
            raise ValueError("unsupported Pluto event schema")
        if record.get("sequence") != expected:
            raise ValueError("Pluto event sequence is not contiguous")

    session_id = str(records[0]["session_id"])
    user_record = next((r for r in records if r["kind"] == "user_prompt"), None)
    user_text = str(user_record["content"]) if user_record else instruction or ""
    timestamp = user_record.get("timestamp") if user_record else records[0]["timestamp"]
    steps: list[Step] = [
        Step(step_id=1, timestamp=timestamp, source="user", message=user_text)
    ]
    text_parts: list[str] = []
    calls: list[ToolCall] = []
    results: list[ObservationResult] = []
    prompt_tokens = 0
    completion_tokens = 0
    turn_prompt_tokens = 0
    turn_completion_tokens = 0
    turn_timestamp: str | None = None

    def flush() -> None:
        nonlocal text_parts, calls, results
        nonlocal turn_prompt_tokens, turn_completion_tokens, turn_timestamp
        if not text_parts and not calls and not results:
            return
        metrics = None
        if turn_prompt_tokens or turn_completion_tokens:
            metrics = Metrics(
                prompt_tokens=turn_prompt_tokens,
                completion_tokens=turn_completion_tokens,
            )
        steps.append(
            Step(
                step_id=len(steps) + 1,
                timestamp=turn_timestamp,
                source="agent",
                model_name=model_name,
                message="".join(text_parts),
                tool_calls=calls or None,
                observation=Observation(results=results) if results else None,
                metrics=metrics,
                llm_call_count=1,
            )
        )
        text_parts = []
        calls = []
        results = []
        turn_prompt_tokens = 0
        turn_completion_tokens = 0
        turn_timestamp = None

    saw_results = False
    for record in records:
        kind = record["kind"]
        if kind == "assistant_delta":
            if saw_results:
                flush()
                saw_results = False
            turn_timestamp = turn_timestamp or record["timestamp"]
            text_parts.append(str(record["content"]))
        elif kind == "tool_started":
            turn_timestamp = turn_timestamp or record["timestamp"]
            raw_args = record.get("args", "{}")
            try:
                arguments = json.loads(raw_args)
            except json.JSONDecodeError:
                arguments = {"raw": raw_args}
            if not isinstance(arguments, dict):
                arguments = {"value": arguments}
            calls.append(
                ToolCall(
                    tool_call_id=str(record["id"]),
                    function_name=str(record["name"]),
                    arguments=arguments,
                )
            )
        elif kind == "tool_result":
            saw_results = True
            results.append(
                ObservationResult(
                    source_call_id=str(record["id"]),
                    content=str(record.get("output", "")),
                    extra={"status": record.get("status")},
                )
            )
        elif kind == "usage":
            value_in = int(record.get("input_tokens", 0))
            value_out = int(record.get("output_tokens", 0))
            prompt_tokens += value_in
            completion_tokens += value_out
            turn_prompt_tokens += value_in
            turn_completion_tokens += value_out
        elif kind in ("error", "warning"):
            # Both carry a ready-to-read message and both belong in the
            # transcript as system steps. They differ only in whether the run
            # continued, which the terminal status already records.
            flush()
            steps.append(
                Step(
                    step_id=len(steps) + 1,
                    timestamp=record["timestamp"],
                    source="system",
                    message=str(record["message"]),
                )
            )
        elif kind == "budget_exhausted":
            # Recorded as a system step rather than dropped into the terminal
            # status alone: a reader comparing runs needs to know the task ran
            # out of allowance, and which dimension, not just that it stopped.
            flush()
            usage = record.get("usage", {})
            steps.append(
                Step(
                    step_id=len(steps) + 1,
                    timestamp=record["timestamp"],
                    source="system",
                    message=(
                        f"stopped: {record.get('budget')} budget exhausted "
                        f"(limit {record.get('limit')}, "
                        f"{usage.get('round_trips', 0)} round trips, "
                        f"{usage.get('tool_calls', 0)} tool calls)"
                    ),
                )
            )
    flush()
    terminal = next((r for r in reversed(records) if r["kind"] == "terminal"), None)
    return Trajectory(
        schema_version=ATIF_SCHEMA,
        session_id=session_id,
        agent=Agent(
            name="pluto",
            version=agent_version,
            model_name=model_name,
            extra={"event_schema": EVENT_SCHEMA},
        ),
        steps=steps,
        notes="Reasoning chunks are intentionally excluded from public artifacts.",
        final_metrics=FinalMetrics(
            total_prompt_tokens=prompt_tokens,
            total_completion_tokens=completion_tokens,
            total_steps=len(steps),
            extra={"terminal_status": terminal.get("status") if terminal else None},
        ),
    )


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


__all__ = [
    "LocalPlutoAgent",
    "NonZeroAgentExitCodeError",
    "PlutoAgent",
    "sha256_file",
    "trajectory_from_events",
]
