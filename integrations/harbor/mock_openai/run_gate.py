"""Run and validate the deterministic mock OpenAI Harbor gate."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Any
from urllib.parse import urlparse

from harbor_pluto.agent import ATIF_SCHEMA, EVENT_SCHEMA, HARBOR_COMMIT, sha256_file

if TYPE_CHECKING or __package__:
    from mock_openai import task_sandbox
    from mock_openai.server import FINAL_TEXT, MODEL_ID, USAGE_BY_TURN
else:
    import task_sandbox
    from server import FINAL_TEXT, MODEL_ID, USAGE_BY_TURN

ROOT = Path(__file__).resolve().parent
TASK = ROOT / "tasks" / "tool-loop"
OVERLAY = ROOT / "docker-compose.yaml"
CREDENTIAL_NAME = "MOCK_OPENAI_API_KEY"
CREDENTIAL = "mock-integration-secret"
BASE_URL = "http://mock-openai:8080/v1/chat/completions"
# The single line the task image writes to /app/input.txt, which the scenario's
# first read_file call asks for by range.
EXPECTED_READ_CONTENT = "deterministic mock input"
EXPECTED_PROMPT_TOKENS = sum(item[0] for item in USAGE_BY_TURN)
EXPECTED_COMPLETION_TOKENS = sum(item[1] for item in USAGE_BY_TURN)


@dataclass(frozen=True)
class BinarySelection:
    agent: str
    kwargs: tuple[tuple[str, str], ...]
    checksum: str
    source_commit: str


def run(
    command: list[str],
    *,
    cwd: Path | None = None,
    capture_output: bool = False,
    env: dict[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        command,
        cwd=cwd,
        check=True,
        capture_output=capture_output,
        text=True,
        env=env,
    )


def git_commit(path: Path) -> str:
    return run(
        ["git", "rev-parse", "HEAD"], cwd=path, capture_output=True
    ).stdout.strip()


def scenario_hash() -> str:
    digest = hashlib.sha256()
    for path in sorted(
        [
            ROOT / "Dockerfile",
            ROOT / "server.py",
            OVERLAY,
            *[item for item in TASK.rglob("*") if item.is_file()],
        ]
    ):
        relative = path.relative_to(ROOT).as_posix().encode()
        content = path.read_bytes()
        digest.update(len(relative).to_bytes(8, "big"))
        digest.update(relative)
        digest.update(len(content).to_bytes(8, "big"))
        digest.update(content)
    return digest.hexdigest()


def verify_docker() -> None:
    run(["docker", "version"], capture_output=True)
    result = run(
        [
            "docker",
            "run",
            "--rm",
            "--platform",
            "linux/amd64",
            "alpine:3.22",
            "sh",
            "-c",
            '[ "$(uname -m)" = x86_64 ]',
        ],
        capture_output=True,
    )
    if result.returncode:
        raise RuntimeError("Docker AMD64 emulation is unavailable")


def sidecar_image_name() -> str:
    return f"pluto-mock-openai:{scenario_hash()[:16]}"


def build_sidecar() -> str:
    compose_environment = os.environ.copy()
    compose_environment["PLUTO_MOCK_OPENAI_CONTEXT"] = str(ROOT)
    compose_environment["PLUTO_MOCK_OPENAI_IMAGE"] = sidecar_image_name()
    with tempfile.TemporaryDirectory(prefix="pluto-compose-") as temporary:
        base = Path(temporary) / "base.yaml"
        base.write_text(
            "services:\n"
            "  main:\n"
            "    image: alpine:3.22\n"
            "    command: [sleep, infinity]\n"
        )
        run(
            ["docker", "compose", "-f", str(base), "-f", str(OVERLAY), "config"],
            cwd=ROOT,
            env=compose_environment,
        )
    image_name = sidecar_image_name()
    run(
        [
            "docker",
            "build",
            "--platform",
            "linux/amd64",
            "--tag",
            image_name,
            "--file",
            str(ROOT / "Dockerfile"),
            str(ROOT),
        ],
        cwd=ROOT,
    )
    image_id = run(
        ["docker", "image", "inspect", "--format", "{{.Id}}", image_name],
        capture_output=True,
    ).stdout.strip()
    if not isinstance(image_id, str) or not image_id.startswith("sha256:"):
        raise RuntimeError("mock sidecar image has no immutable digest")
    return image_id


def local_selection(path: Path) -> BinarySelection:
    resolved = path.resolve()
    checksum = sha256_file(resolved)
    metadata_path = resolved.with_name("build.json")
    if metadata_path.exists():
        metadata = json.loads(metadata_path.read_text())
        source = str(metadata["source_commit"])
    else:
        source = git_commit(ROOT.parents[2])
    return BinarySelection(
        agent="harbor_pluto.agent:LocalPlutoAgent",
        kwargs=(
            ("local_binary_path", str(resolved)),
            ("local_binary_sha256", checksum),
        ),
        checksum=checksum,
        source_commit=source,
    )


def release_selection(url: str, checksum: str) -> BinarySelection:
    parsed = urlparse(url)
    if parsed.scheme != "https" or not parsed.netloc:
        raise ValueError("release URL must be immutable HTTPS")
    normalized = checksum.lower()
    if len(normalized) != 64 or any(
        char not in "0123456789abcdef" for char in normalized
    ):
        raise ValueError("release SHA-256 must contain 64 hexadecimal characters")
    return BinarySelection(
        agent="harbor_pluto.agent:PlutoAgent",
        kwargs=(("release_url", url), ("release_sha256", normalized)),
        checksum=normalized,
        source_commit="published-release",
    )


def write_lock(
    output: Path,
    selection: BinarySelection,
    sidecar_digest: str,
    sandbox: dict[str, Any] | None = None,
) -> None:
    output.mkdir(parents=True, exist_ok=True)
    payload: dict[str, Any] = {
        "binary_sha256": selection.checksum,
        "source_commit": selection.source_commit,
        "harbor_commit": HARBOR_COMMIT,
        "model_id": MODEL_ID,
        "sidecar_image_digest": sidecar_digest,
        "scenario_sha256": scenario_hash(),
    }
    # `scenario_sha256` covers the scenario, not the container's privileges.
    # `TASK.rglob` does digest `Dockerfile.sandbox`, so adding that file moved
    # the hash once — but it is the same hash whether or not a run selects it,
    # because which Dockerfile is built, the overlay and the profile are all
    # outside the digest. Two runs with different container permissions are
    # therefore indistinguishable without the block below. Absent means the
    # default, which is what every lock written before the opt-in also means.
    if sandbox is not None:
        payload["task_sandbox"] = sandbox
    (output / "gate-lock.json").write_text(json.dumps(payload, indent=2) + "\n")


def harbor_command(
    selection: BinarySelection,
    output: Path,
    keep_containers: bool,
    sandbox_overlay: Path | None = None,
) -> list[str]:
    harbor = shutil.which("harbor")
    if harbor is None:
        sibling = Path(sys.executable).with_name("harbor")
        if not sibling.is_file():
            raise RuntimeError("Harbor executable is unavailable")
        harbor = str(sibling)
    command = [
        harbor,
        "run",
        "--yes",
        "--path",
        str(TASK),
        "--agent",
        selection.agent,
        "--model",
        MODEL_ID,
        "--n-attempts",
        "1",
        "--n-concurrent",
        "1",
        "--jobs-dir",
        str(output),
        "--extra-docker-compose",
        str(OVERLAY),
        "--agent-kwarg",
        f"base_url={BASE_URL}",
        "--agent-kwarg",
        f"api_key_env={CREDENTIAL_NAME}",
        "--agent-env",
        f"{CREDENTIAL_NAME}={CREDENTIAL}",
    ]
    # Appended after the scenario's own overlay, because Harbor merges the
    # `--extra-docker-compose` paths in the order they are given. Absent this
    # flag the command is byte-identical to what the gate has always run.
    if sandbox_overlay is not None:
        command.extend(["--extra-docker-compose", str(sandbox_overlay)])
    for key, value in selection.kwargs:
        command.extend(["--agent-kwarg", f"{key}={value}"])
    if keep_containers:
        command.append("--no-delete")
    return command


def _read_json(path: Path) -> dict[str, Any]:
    value = json.loads(path.read_text())
    if not isinstance(value, dict):
        raise TypeError(f"expected object in {path}")
    return value


def _artifact_texts(output: Path) -> list[tuple[Path, str]]:
    texts = []
    for path in output.rglob("*"):
        if path.is_file() and path.suffix in {".json", ".jsonl", ".txt", ".md"}:
            texts.append((path, path.read_text(errors="replace")))
    return texts


def run_directories(output: Path) -> set[Path]:
    """Harbor's per-run directories under the jobs directory.

    Harbor writes one timestamped directory per run and keeps the previous
    ones. Every assertion below is about *this* run, so the directory has to be
    identified rather than assumed to be the only one present.
    """
    return {path for path in output.glob("*") if path.is_dir()}


def validate_output(output: Path, also_scan: Sequence[Path] = ()) -> None:
    """Assert everything this run must have done. `output` is one run directory.

    `also_scan` names files this invocation wrote *beside* the run directory —
    the lock and the derived profile — so the leak scan at the end still covers
    everything the gate produced, without reaching into an earlier run's
    artifacts and reporting its contents as this run's.
    """
    results = [
        path for path in output.rglob("result.json") if "task_name" in _read_json(path)
    ]
    if len(results) != 1:
        raise RuntimeError(f"expected one Harbor result, found {len(results)}")
    result = _read_json(results[0])
    if result.get("exception_info"):
        raise RuntimeError(f"Harbor reported an exception in {results[0]}")
    rewards = result.get("verifier_result", {}).get("rewards", {})
    if float(rewards.get("reward", 0)) != 1.0:
        raise RuntimeError("mock OpenAI gate reward was not 1.0")

    event_paths = list(output.rglob("pluto-events.jsonl"))
    trajectory_paths = list(output.rglob("trajectory.json"))
    if len(event_paths) != 1 or len(trajectory_paths) != 1:
        raise RuntimeError("expected exactly one events file and one trajectory")
    events = [
        json.loads(line)
        for line in event_paths[0].read_text().splitlines()
        if line.strip()
    ]
    if not events or any(item.get("schema_version") != EVENT_SCHEMA for item in events):
        raise RuntimeError("invalid Pluto event schema")
    terminal = [item for item in events if item.get("kind") == "terminal"]
    if len(terminal) != 1 or terminal[0].get("status") != "completed":
        raise RuntimeError("Pluto did not terminate as completed")
    usage = [item for item in events if item.get("kind") == "usage"]
    if len(usage) != 6:
        raise RuntimeError(f"expected six LLM calls, found {len(usage)}")
    if sum(int(item["input_tokens"]) for item in usage) != EXPECTED_PROMPT_TOKENS:
        raise RuntimeError("unexpected aggregate prompt-token count")
    if sum(int(item["output_tokens"]) for item in usage) != EXPECTED_COMPLETION_TOKENS:
        raise RuntimeError("unexpected aggregate completion-token count")
    starts = [item for item in events if item.get("kind") == "tool_started"]
    tool_results = [item for item in events if item.get("kind") == "tool_result"]
    expected_tools = {"read_file", "write_file", "edit_file", "bash"}
    if {item.get("name") for item in starts} != expected_tools:
        raise RuntimeError("tool-start set does not match the scenario")
    if {item.get("name") for item in tool_results} != expected_tools:
        raise RuntimeError("tool-result set does not match the scenario")
    # The name sets above are satisfied by a tool that ran and *failed*, which
    # is how a stale `line_count` argument reached a reward-1.0 run unnoticed.
    failed = [
        f"{item.get('id')}({item.get('name')}): {str(item.get('output'))[:120]}"
        for item in tool_results
        if item.get("status") != "ok"
    ]
    if failed:
        raise RuntimeError("tool calls did not succeed: " + "; ".join(failed))
    read_result = next(
        (item for item in tool_results if item.get("id") == "read-input"), None
    )
    if read_result is None or EXPECTED_READ_CONTENT not in str(
        read_result.get("output")
    ):
        raise RuntimeError(
            f"read_file did not return {EXPECTED_READ_CONTENT!r}: "
            f"{str(read_result and read_result.get('output'))[:200]}"
        )
    initial_starts = [
        item for item in starts if item.get("id") in {"read-input", "list-app"}
    ]
    first_usage_sequence = int(usage[0]["sequence"])
    second_usage_sequence = int(usage[1]["sequence"])
    if len(initial_starts) != 2 or any(
        not first_usage_sequence < int(item["sequence"]) < second_usage_sequence
        for item in initial_starts
    ):
        raise RuntimeError("initial tools were not dispatched in the same tool turn")
    bash_results = [item for item in tool_results if item.get("name") == "bash"]
    if len(bash_results) != 2:
        raise RuntimeError("expected directory inspection and verification Bash calls")
    bash_result = next(
        item for item in bash_results if item.get("id") == "verify-result"
    )
    # Both halves, from the one command, in the same run. "credential-unavailable"
    # alone is satisfied by a Bash that never reached the workspace at all —
    # a denied call, a broken sandbox, an empty environment. `result-ok` is the
    # control that proves the command really ran and could read what it should.
    verify_output = str(bash_result.get("output"))
    for token, claim in (
        ("result-ok", "Bash could not read the workspace file it wrote"),
        ("credential-unavailable", "Bash did not confirm credential isolation"),
    ):
        if token not in verify_output:
            raise RuntimeError(f"{claim} (missing {token!r} in: {verify_output[:160]})")
    if FINAL_TEXT not in "".join(
        str(item.get("content", ""))
        for item in events
        if item.get("kind") == "assistant_delta"
    ):
        raise RuntimeError("final assistant text is absent")

    trajectory = _read_json(trajectory_paths[0])
    if trajectory.get("schema_version") != ATIF_SCHEMA:
        raise RuntimeError("invalid ATIF schema")
    metrics = trajectory.get("final_metrics", {})
    if metrics.get("total_prompt_tokens") != EXPECTED_PROMPT_TOKENS:
        raise RuntimeError("ATIF prompt-token total is incorrect")
    if metrics.get("total_completion_tokens") != EXPECTED_COMPLETION_TOKENS:
        raise RuntimeError("ATIF completion-token total is incorrect")
    extra = [
        (path, path.read_text(errors="replace")) for path in also_scan if path.is_file()
    ]
    for path, text in [*_artifact_texts(output), *extra]:
        if CREDENTIAL in text:
            raise RuntimeError(f"dummy credential leaked into {path}")
        if "private-turn-" in text:
            raise RuntimeError(f"reasoning leaked into {path}")


def main() -> None:
    parser = argparse.ArgumentParser()
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--local-binary", type=Path)
    mode.add_argument("--release-url")
    parser.add_argument("--release-sha256")
    parser.add_argument("--output", type=Path, default=ROOT / "jobs" / "mock-openai")
    parser.add_argument("--keep-containers", action="store_true")
    # Opt-in, and deliberately a bare switch: the profile is derived here from
    # the vendored, digest-checked base, so there is no caller-supplied policy
    # to accept. See task_sandbox.py.
    parser.add_argument(
        "--task-sandbox",
        action="store_true",
        help=(
            "build the task image with bubblewrap and run it with SYS_ADMIN "
            "and the derived seccomp profile, so bash is confined in-container"
        ),
    )
    args = parser.parse_args()
    if args.local_binary:
        if args.release_sha256:
            parser.error("--release-sha256 is only valid with --release-url")
        selection = local_selection(args.local_binary)
    else:
        if not args.release_sha256:
            parser.error("--release-sha256 is required with --release-url")
        selection = release_selection(args.release_url, args.release_sha256)

    output = args.output.resolve()
    sandbox_overlay: Path | None = None
    sandbox_profile: Path | None = None
    sandbox_lock: dict[str, Any] | None = None
    if args.task_sandbox:
        # Derived and validated before the first Docker call of any kind.
        # Compose inlines the profile's bytes at `up` time, so a profile that
        # is wrong would otherwise surface as bubblewrap failing — which is
        # indistinguishable from the state the gate is already in.
        sandbox_profile = task_sandbox.materialize(output).resolve()
        sandbox_overlay = task_sandbox.COMPOSE_OVERLAY
        sandbox_lock = task_sandbox.lock_entry(sandbox_profile)

    verify_docker()
    sidecar_digest = build_sidecar()
    write_lock(output, selection, sidecar_digest, sandbox_lock)
    environment = os.environ.copy()
    environment["MOCK_OPENAI_FAILURE"] = "none"
    environment["PLUTO_MOCK_OPENAI_CONTEXT"] = str(ROOT)
    environment["PLUTO_MOCK_OPENAI_IMAGE"] = sidecar_image_name()
    if sandbox_profile is not None:
        # Absolute: Compose resolves a relative seccomp path against the
        # project directory, which Harbor sets to the task's environment/ dir.
        environment[task_sandbox.PROFILE_ENVIRONMENT_VARIABLE] = str(sandbox_profile)
    # A jobs directory accumulates one directory per run, so the run this
    # invocation produced is the one that was not there before it. Validating
    # the whole jobs directory made the gate pass only on a directory that had
    # never been used, and fail with "found 2" on the second run ever.
    before = run_directories(output)
    run(
        harbor_command(selection, output, args.keep_containers, sandbox_overlay),
        cwd=ROOT.parent,
        env=environment,
    )
    created = sorted(run_directories(output) - before)
    if len(created) != 1:
        raise RuntimeError(
            f"expected Harbor to create one run directory under {output}, "
            f"found {len(created)}: {', '.join(path.name for path in created)}"
        )
    beside = [output / "gate-lock.json"]
    if sandbox_profile is not None:
        beside.append(sandbox_profile)
    validate_output(created[0], beside)


if __name__ == "__main__":
    main()
