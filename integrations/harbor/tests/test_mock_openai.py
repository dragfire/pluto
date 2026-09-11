import http.client
import json
import subprocess
import sys
import threading
import urllib.error
import urllib.request
from functools import partial
from http.server import ThreadingHTTPServer
from pathlib import Path
from typing import Any

import pytest
import yaml
from harbor.models.task.config import NetworkMode, TaskConfig

from mock_openai import build_local, task_sandbox
from mock_openai.run_gate import (
    CREDENTIAL,
    OVERLAY,
    harbor_command,
    local_selection,
    release_selection,
    scenario_hash,
    write_lock,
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
                            '"end_line":1,"include_line_numbers":true,'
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


def test_the_vendored_base_is_the_pinned_upstream_profile_byte_for_byte() -> None:
    """The load-bearing pin. Everything else about the derived policy is only
    as good as the base being Docker's actual default at the recorded commit."""
    provenance = json.loads(task_sandbox.PROVENANCE.read_text())
    base = provenance["base_profile"]

    assert task_sandbox.sha256(task_sandbox.BASE_PROFILE) == task_sandbox.BASE_SHA256
    assert base["sha256"] == task_sandbox.BASE_SHA256
    assert base["commit"] == task_sandbox.BASE_COMMIT
    assert base["url"] == task_sandbox.BASE_URL
    assert task_sandbox.BASE_COMMIT in task_sandbox.BASE_URL
    assert task_sandbox.BASE_PROFILE.stat().st_size == base["bytes"]
    # Apache-2.0 4(a): redistributing the base means shipping its license.
    license_record = provenance["license"]
    assert task_sandbox.sha256(task_sandbox.LICENSE) == license_record["sha256"]
    assert "Apache License" in task_sandbox.LICENSE.read_text()


def test_the_base_round_trips_through_render_so_the_derivation_reads_as_a_diff() -> (
    None
):
    base = task_sandbox.load_base()
    assert task_sandbox.render(base) == task_sandbox.BASE_PROFILE.read_text()


def test_an_edited_base_is_refused_rather_than_derived_from(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    tampered = tmp_path / "seccomp-base.json"
    document = task_sandbox.load_base()
    document["syscalls"].append(
        {"names": ["open_by_handle_at"], "action": "SCMP_ACT_ALLOW"}
    )
    tampered.write_text(task_sandbox.render(document))
    monkeypatch.setattr(task_sandbox, "BASE_PROFILE", tampered)
    with pytest.raises(task_sandbox.ProfileError, match="expected"):
        task_sandbox.derive()


def test_the_derivation_adds_one_capability_gated_rule_and_nothing_else() -> None:
    base = task_sandbox.load_base()
    derived = task_sandbox.derive()

    # Every key except `syscalls` is the base's, untouched, plus the header
    # Apache-2.0 4(b) requires on a modified file.
    assert set(derived) == set(base) | {"_pluto"}
    assert all(derived[key] == base[key] for key in base if key != "syscalls")
    assert derived["_pluto"]["source_sha256"] == task_sandbox.BASE_SHA256
    # The rule is appended; no existing entry is reordered, edited or dropped.
    assert derived["syscalls"][: len(base["syscalls"])] == base["syscalls"]
    assert derived["syscalls"][len(base["syscalls"]) :] == [
        {
            "names": ["pivot_root"],
            "action": "SCMP_ACT_ALLOW",
            "includes": {"caps": ["CAP_SYS_ADMIN"]},
        }
    ]


@pytest.mark.parametrize(
    "mutate",
    [
        pytest.param(
            lambda profile: profile["syscalls"].append(
                {"names": ["open_by_handle_at"], "action": "SCMP_ACT_ALLOW"}
            ),
            id="an extra unrelated allow rule",
        ),
        pytest.param(
            lambda profile: profile["syscalls"][-1].__setitem__("includes", {}),
            id="the pivot_root rule ungated",
        ),
        pytest.param(
            lambda profile: profile.__setitem__("defaultAction", "SCMP_ACT_ALLOW"),
            id="deny-by-default flipped",
        ),
        pytest.param(
            lambda profile: profile["syscalls"].pop(0),
            id="a base rule removed",
        ),
        pytest.param(
            lambda profile: profile["syscalls"][0]["names"].append("mount"),
            id="a base rule widened",
        ),
        pytest.param(
            lambda profile: profile.pop("archMap"),
            id="an unrelated top-level key dropped",
        ),
    ],
)
def test_validate_refuses_any_profile_that_is_not_the_approved_derivation(
    tmp_path: Path, mutate: Any
) -> None:
    document = task_sandbox.derive()
    mutate(document)
    path = tmp_path / "candidate.json"
    path.write_text(task_sandbox.render(document))
    with pytest.raises(task_sandbox.ProfileError, match="not the approved derivation"):
        task_sandbox.validate(path)


def test_materialize_writes_a_profile_that_validates(tmp_path: Path) -> None:
    path = task_sandbox.materialize(tmp_path / "jobs")
    assert path.parent == tmp_path / "jobs"
    task_sandbox.validate(path)
    assert json.loads(path.read_text()) == task_sandbox.derive()


def test_the_sandbox_overlay_grants_exactly_the_three_controls() -> None:
    document = yaml.safe_load(task_sandbox.COMPOSE_OVERLAY.read_text())
    main = document["services"]["main"]
    assert set(document["services"]) == {"main"}
    assert main["cap_add"] == [task_sandbox.ADDED_CAPABILITY]
    variable = task_sandbox.PROFILE_ENVIRONMENT_VARIABLE
    assert main["security_opt"] == [f"seccomp=${{{variable}:?{variable} is required}}"]
    # Without this the container has the privileges but no `bwrap` to use them.
    assert main["build"] == {"dockerfile": task_sandbox.SANDBOX_DOCKERFILE_NAME}
    assert "privileged" not in main
    # Harbor pins build.context to the task's environment/ directory, so the
    # Dockerfile named above has to live there.
    assert task_sandbox.SANDBOX_DOCKERFILE.parent == task_sandbox.TASK_DOCKERFILE.parent
    assert task_sandbox.SANDBOX_DOCKERFILE.is_file()


def test_the_sandbox_image_is_the_task_image_plus_bubblewrap() -> None:
    """The two Dockerfiles must not drift: the sandbox one exists to add a
    package, not to become a second definition of the task environment."""
    task_lines = task_sandbox.TASK_DOCKERFILE.read_text().splitlines()
    sandbox = task_sandbox.SANDBOX_DOCKERFILE.read_text()
    sandbox_lines = [
        line for line in sandbox.splitlines() if not line.startswith("#") and line
    ]

    assert task_sandbox.SANDBOX_PACKAGE not in "\n".join(task_lines)
    assert sandbox_lines[: len(task_lines)] == task_lines
    added = sandbox_lines[len(task_lines) :]
    assert any(task_sandbox.SANDBOX_PACKAGE in line for line in added)
    # One package, not a second environment.
    assert not any("COPY" in line or "ENTRYPOINT" in line for line in added)


def test_the_task_sandbox_is_opt_in_and_absent_by_default(tmp_path: Path) -> None:
    binary = tmp_path / "pluto"
    binary.write_bytes(b"binary")
    selection = local_selection(binary)

    default = harbor_command(selection, tmp_path / "jobs", False)
    assert default.count("--extra-docker-compose") == 1
    assert str(task_sandbox.COMPOSE_OVERLAY) not in default

    opted_in = harbor_command(
        selection, tmp_path / "jobs", False, task_sandbox.COMPOSE_OVERLAY
    )
    assert opted_in.count("--extra-docker-compose") == 2
    # Order matters: Harbor merges overlays in the order given, so the sandbox
    # overlay must follow the scenario's own.
    assert opted_in.index(str(task_sandbox.COMPOSE_OVERLAY)) > opted_in.index(
        str(OVERLAY)
    )
    # Dropping the flag and its value recovers the default command exactly, so
    # the opt-in adds the overlay and changes nothing else.
    overlay_index = opted_in.index(str(task_sandbox.COMPOSE_OVERLAY))
    assert opted_in[overlay_index - 1] == "--extra-docker-compose"
    remainder = opted_in[: overlay_index - 1] + opted_in[overlay_index + 1 :]
    assert remainder == default


def test_the_lock_distinguishes_the_two_permission_sets(tmp_path: Path) -> None:
    binary = tmp_path / "pluto"
    binary.write_bytes(b"binary")
    selection = local_selection(binary)

    default_dir = tmp_path / "default"
    write_lock(default_dir, selection, "sha256:sidecar")
    default_lock = json.loads((default_dir / "gate-lock.json").read_text())
    assert set(default_lock) == {
        "binary_sha256",
        "source_commit",
        "harbor_commit",
        "model_id",
        "sidecar_image_digest",
        "scenario_sha256",
    }

    sandbox_dir = tmp_path / "sandbox"
    profile = task_sandbox.materialize(sandbox_dir)
    write_lock(
        sandbox_dir, selection, "sha256:sidecar", task_sandbox.lock_entry(profile)
    )
    sandbox_lock = json.loads((sandbox_dir / "gate-lock.json").read_text())

    # The scenario hash is blind to the container's privileges, which is the
    # whole reason the block below exists.
    assert sandbox_lock["scenario_sha256"] == default_lock["scenario_sha256"]
    assert sandbox_lock != default_lock
    recorded = sandbox_lock["task_sandbox"]
    assert recorded["mode"] == "task-sandbox"
    assert recorded["base_commit"] == task_sandbox.BASE_COMMIT
    assert recorded["base_sha256"] == task_sandbox.BASE_SHA256
    assert recorded["applied_profile_sha256"] == task_sandbox.sha256(profile)
    assert recorded["compose_overlay_sha256"] == task_sandbox.sha256(
        task_sandbox.COMPOSE_OVERLAY
    )
    assert recorded["task_dockerfile_sha256"] == task_sandbox.sha256(
        task_sandbox.SANDBOX_DOCKERFILE
    )
    assert recorded["added_capabilities"] == [task_sandbox.ADDED_CAPABILITY]


def _gate_run(tmp_path: Path, base_override: Path | None) -> tuple[str, bool]:
    """Drive `run_gate.py --task-sandbox` with a recording `docker` stand-in.

    The stand-in is the only `docker` on PATH and it touches a marker instead of
    talking to a daemon, so "did this run reach Docker?" is answerable without
    one — and without ever launching a container.
    """
    binary = tmp_path / "pluto"
    binary.write_bytes(b"binary")
    # A `build.json` beside the binary keeps `local_selection` from shelling out
    # to git, so `docker` is the only external command the run could reach.
    (tmp_path / "build.json").write_text(json.dumps({"source_commit": "deadbeef"}))

    fake_bin = tmp_path / "bin"
    fake_bin.mkdir()
    marker = tmp_path / "docker-was-called"
    docker = fake_bin / "docker"
    docker.write_text(f'#!/bin/sh\necho "$@" >> "{marker}"\nexit 0\n')
    docker.chmod(0o755)

    override = (
        f"task_sandbox.BASE_PROFILE = pathlib.Path({str(base_override)!r});"
        if base_override is not None
        else ""
    )
    script = Path(__file__).parents[1] / "mock_openai" / "run_gate.py"
    result = subprocess.run(
        [
            sys.executable,
            "-c",
            "import sys, pathlib, runpy;"
            f"sys.path.insert(0, {str(script.parent)!r});"
            "import task_sandbox;" + override + "sys.argv = sys.argv[1:];"
            "runpy.run_path(sys.argv[0], run_name='__main__')",
            str(script),
            "--local-binary",
            str(binary),
            "--output",
            str(tmp_path / "jobs"),
            "--task-sandbox",
        ],
        capture_output=True,
        text=True,
        check=False,
        env={"PATH": str(fake_bin), "HOME": str(tmp_path)},
    )
    assert result.returncode != 0
    return result.stdout + result.stderr, marker.exists()


def test_the_profile_is_settled_before_any_docker_command_runs(tmp_path: Path) -> None:
    tampered = tmp_path / "seccomp-base.json"
    document = task_sandbox.load_base()
    document["syscalls"].append(
        {"names": ["open_by_handle_at"], "action": "SCMP_ACT_ALLOW"}
    )
    tampered.write_text(task_sandbox.render(document))

    output, docker_called = _gate_run(tmp_path, tampered)
    assert "ProfileError" in output, output
    assert not docker_called, output


def test_the_control_that_the_same_run_would_otherwise_reach_docker(
    tmp_path: Path,
) -> None:
    """The control for the test above. "Docker was not called" is also satisfied
    by a run that failed for some unrelated reason before it could be, so the
    identical invocation with a profile that validates must reach Docker."""
    output, docker_called = _gate_run(tmp_path, None)
    assert docker_called, output
    assert "ProfileError" not in output, output


def _gate_run_against_a_used_jobs_directory(tmp_path: Path) -> str:
    """Drive `run_gate.py` to completion with stand-ins for `docker` and
    `harbor`, against a jobs directory that already holds an earlier run.

    Both stand-ins are the only ones on PATH. `harbor` creates a new run
    directory the way the real one does, so the gate has to pick this run's
    directory out of two rather than assume the jobs directory holds one.
    """
    binary = tmp_path / "pluto"
    binary.write_bytes(b"binary")
    (tmp_path / "build.json").write_text(json.dumps({"source_commit": "deadbeef"}))
    jobs = tmp_path / "jobs"
    # An earlier run, complete enough to be picked up by `rglob("result.json")`.
    stale = jobs / "2026-01-01__00-00-00" / "tool-loop__stale"
    stale.mkdir(parents=True)
    (stale / "result.json").write_text(json.dumps({"task_name": "tool-loop"}))

    fake_bin = tmp_path / "bin"
    fake_bin.mkdir()
    docker = fake_bin / "docker"
    docker.write_text(
        "#!/bin/sh\n"
        'case "$*" in *"image inspect"*) echo sha256:feedface ;; esac\n'
        "exit 0\n"
    )
    docker.chmod(0o755)
    harbor = fake_bin / "harbor"
    # Mirrors Harbor: one new timestamped directory per run, siblings kept.
    harbor.write_text(
        "#!/bin/sh\n"
        'while [ $# -gt 0 ]; do [ "$1" = "--jobs-dir" ] && jobs="$2"; shift; done\n'
        'mkdir -p "$jobs/2026-09-11__11-11-11/tool-loop__fresh"\n'
        'printf \'{"task_name":"tool-loop"}\' '
        '> "$jobs/2026-09-11__11-11-11/tool-loop__fresh/result.json"\n'
        "exit 0\n"
    )
    harbor.chmod(0o755)

    script = Path(__file__).parents[1] / "mock_openai" / "run_gate.py"
    result = subprocess.run(
        [
            sys.executable,
            str(script),
            "--local-binary",
            str(binary),
            "--output",
            str(jobs),
        ],
        capture_output=True,
        text=True,
        check=False,
        # The stand-ins come first, so they shadow any real `docker`/`harbor`;
        # the system directories are here only so the shell scripts above have
        # `mkdir` and `printf`.
        env={"PATH": f"{fake_bin}:/usr/bin:/bin", "HOME": str(tmp_path)},
    )
    assert result.returncode != 0
    return result.stdout + result.stderr


def test_a_second_run_validates_its_own_run_directory_not_the_whole_jobs_dir(
    tmp_path: Path,
) -> None:
    """Harbor keeps every previous run under the jobs directory, so validating
    the jobs directory made the gate pass only on one that had never been used.
    The real 2026-09-11 run aborted on `found 2` after Harbor had already
    reported reward 1.0 and every tool result had succeeded."""
    output = _gate_run_against_a_used_jobs_directory(tmp_path)

    assert "found 2" not in output, output
    assert "expected one Harbor result" not in output, output
    # It must fail on *this* run's artifacts, which the stand-in leaves
    # incomplete — proving validation reached the new directory rather than
    # stopping short at the count.
    assert "reward was not 1.0" in output, output


def test_the_gate_script_still_runs_the_way_the_gate_invokes_it() -> None:
    """The documented gate command is `python mock_openai/run_gate.py`, which
    imports `task_sandbox` by the non-package path. A package-only import would
    pass every test here and break the gate at its first line."""
    script = Path(__file__).parents[1] / "mock_openai" / "run_gate.py"
    result = subprocess.run(
        [sys.executable, str(script), "--help"],
        capture_output=True,
        text=True,
        check=True,
    )
    assert "--task-sandbox" in result.stdout


def _repository_with_one_commit(root: Path) -> str:
    root.mkdir(parents=True, exist_ok=True)
    run = partial(subprocess.run, cwd=root, check=True, capture_output=True, text=True)
    run(["git", "init", "--quiet"])
    run(["git", "config", "user.email", "gate@example.invalid"])
    run(["git", "config", "user.name", "gate"])
    (root / "tracked.txt").write_text("committed\n")
    run(["git", "add", "tracked.txt"])
    run(["git", "commit", "--quiet", "-m", "initial"])
    return run(["git", "rev-parse", "HEAD"]).stdout.strip()


@pytest.mark.parametrize(
    "dirty",
    [
        pytest.param(
            lambda root: (root / "tracked.txt").write_text("edited\n"), id="modified"
        ),
        pytest.param(
            lambda root: (root / "extra.txt").write_text("new\n"), id="untracked"
        ),
    ],
)
def test_a_build_from_an_uncommitted_tree_is_not_attributed_to_head(
    tmp_path: Path, dirty: Any
) -> None:
    """The build context is the working tree, so an unmarked SHA in the lock
    would credit a commit that does not contain what was compiled."""
    root = tmp_path / "repo"
    head = _repository_with_one_commit(root)

    assert build_local.source_commit(root) == head
    dirty(root)
    assert build_local.source_commit(root) == f"{head}-dirty"


def test_mock_task_keeps_agent_network_public() -> None:
    task_path = (
        Path(__file__).parents[1] / "mock_openai" / "tasks" / "tool-loop" / "task.toml"
    )
    config = TaskConfig.model_validate_toml(task_path.read_text())
    assert config.agent.network_mode is NetworkMode.PUBLIC
    assert config.verifier.network_mode is NetworkMode.PUBLIC
    assert config.environment.network_mode is NetworkMode.PUBLIC
