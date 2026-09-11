"""Run the immutable Terminal-Bench 2.1 evaluation funnel."""

import argparse
import hashlib
import json
import os
import subprocess
from pathlib import Path
from typing import Any
from urllib.parse import urlparse

TRANSIENT_EXCEPTIONS = (
    "ApiRateLimitError",
    "ApiInternalServerError",
    "ApiOverloadedError",
    "ApiConnectionClosedError",
    "ApiResponseStalledError",
    "NetworkConnectionError",
)


def load_manifest(path: Path) -> dict[str, Any]:
    # A manifest that is a list or a bare string is a malformed manifest, not a
    # programming error: emptying it here routes it into the `schema_version`
    # rejection below, rather than letting it reach `.get` as an AttributeError.
    loaded = json.loads(path.read_text())
    manifest: dict[str, Any] = loaded if isinstance(loaded, dict) else {}
    if manifest.get("schema_version") != "pluto.evaluation/v1":
        raise ValueError("unsupported evaluation manifest")
    if manifest.get("harbor_commit") != ("97e65926410ba6b9cef15cd5d9bf9a0c700cef26"):
        raise ValueError("manifest Harbor commit differs from the pinned package")
    if len(manifest.get("smoke_tasks", [])) != 5:
        raise ValueError("smoke_tasks must contain exactly five task names")
    if len(manifest.get("stratified_tasks", [])) != 20:
        raise ValueError("stratified_tasks must contain exactly twenty task names")
    serialized = json.dumps(manifest, sort_keys=True, separators=(",", ":")).encode()
    manifest["manifest_sha256"] = hashlib.sha256(serialized).hexdigest()
    return manifest


def base_command(manifest: dict[str, Any], jobs_dir: Path) -> list[str]:
    release = manifest["pluto_release"]
    command = [
        "harbor",
        "run",
        "--yes",
        "--dataset",
        manifest["dataset"],
        "--agent",
        manifest["agent_import_path"],
        "--model",
        manifest["model"],
        "--n-concurrent",
        str(manifest["concurrency"]),
        "--jobs-dir",
        str(jobs_dir),
        "--max-retries",
        str(manifest["transient_retries"]),
        "--agent-kwarg",
        f"release_url={release['url']}",
        "--agent-kwarg",
        f"release_sha256={release['sha256']}",
        "--agent-kwarg",
        f"base_url={manifest['base_url']}",
        "--agent-kwarg",
        f"api_key_env={manifest['api_key_env']}",
    ]
    credential_name = manifest["api_key_env"]
    credential = os.environ.get(credential_name)
    if not credential:
        raise RuntimeError(f"required provider credential {credential_name} is unset")
    command.extend(["--agent-env", f"{credential_name}={credential}"])
    provider_host = urlparse(manifest["base_url"]).hostname
    release_host = urlparse(release["url"]).hostname
    for host in dict.fromkeys((provider_host, release_host)):
        if host:
            command.extend(["--allow-agent-host", host])
    for exception in TRANSIENT_EXCEPTIONS:
        command.extend(["--retry-include", exception])
    return command


def run_gate(
    name: str,
    manifest: dict[str, Any],
    jobs_dir: Path,
    tasks: list[str] | None,
    attempts: int,
    dry_run: bool,
) -> None:
    command = base_command(manifest, jobs_dir / name)
    command.extend(["--n-attempts", str(attempts)])
    for task in tasks or []:
        command.extend(["--include-task-name", task])
    if dry_run:
        redacted = [
            f"{manifest['api_key_env']}=[REDACTED]"
            if value.startswith(f"{manifest['api_key_env']}=")
            else value
            for value in command
        ]
        print(json.dumps(redacted))
        return
    subprocess.run(command, check=True, env=os.environ.copy())
    validate_job(jobs_dir / name)


def validate_job(root: Path) -> None:
    results = [
        path
        for path in root.rglob("result.json")
        if "task_name" in json.loads(path.read_text())
    ]
    trajectories = list(root.rglob("trajectory.json"))
    if not results:
        raise RuntimeError(f"{root}: no Harbor results found")
    if len(trajectories) < len(results):
        raise RuntimeError(f"{root}: missing ATIF trajectories")
    failures: list[str] = []
    for path in results:
        payload = json.loads(path.read_text())
        if payload.get("exception_info"):
            failures.append(str(path))
    if failures:
        raise RuntimeError(f"{root}: infrastructure failures: {failures}")
    for path in trajectories:
        payload = json.loads(path.read_text())
        if payload.get("schema_version") != "ATIF-v1.7":
            raise RuntimeError(f"{path}: invalid ATIF schema")


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("manifest", type=Path)
    parser.add_argument("--jobs-dir", type=Path, default=Path("jobs/pluto-funnel"))
    parser.add_argument(
        "--through",
        choices=("smoke", "stratified", "full-once", "submission"),
        default="submission",
    )
    parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args()
    manifest = load_manifest(args.manifest)
    args.jobs_dir.mkdir(parents=True, exist_ok=True)
    (args.jobs_dir / "locked-manifest.json").write_text(
        json.dumps(manifest, indent=2) + "\n"
    )

    gates = [
        ("01-smoke", manifest["smoke_tasks"], 1, "smoke"),
        ("02-stratified", manifest["stratified_tasks"], 1, "stratified"),
        ("03-full-once", None, 1, "full-once"),
        ("04-submission", None, 5, "submission"),
    ]
    for name, tasks, attempts, boundary in gates:
        run_gate(name, manifest, args.jobs_dir, tasks, attempts, args.dry_run)
        if args.through == boundary:
            break


if __name__ == "__main__":
    main()
