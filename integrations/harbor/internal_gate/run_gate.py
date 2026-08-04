"""Run oracle and three-attempt Pluto qualification gates."""

import argparse
import json
import os
import subprocess
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from urllib.parse import urlparse


def run_task(
    task: Path, agent: str, attempts: int, output: Path, extra: list[str]
) -> None:
    subprocess.run(
        [
            "harbor",
            "run",
            "--yes",
            "--path",
            str(task),
            "--agent",
            agent,
            "--n-attempts",
            str(attempts),
            "--n-concurrent",
            "4",
            "--jobs-dir",
            str(output / task.name),
            *extra,
        ],
        check=True,
    )


def run_tasks(
    tasks: list[Path],
    agent: str,
    attempts: int,
    output: Path,
    extra: list[str],
) -> None:
    with ThreadPoolExecutor(max_workers=4) as executor:
        futures = [
            executor.submit(run_task, task, agent, attempts, output, extra)
            for task in tasks
        ]
        for future in futures:
            future.result()


def summarize(root: Path, expected_trials: int, minimum_reward: float) -> None:
    results = [
        path
        for path in root.rglob("result.json")
        if "task_name" in json.loads(path.read_text())
    ]
    if len(results) != expected_trials:
        raise RuntimeError(f"expected {expected_trials} results, found {len(results)}")
    rewards: list[float] = []
    categories: dict[str, list[float]] = {}
    for path in results:
        payload = json.loads(path.read_text())
        if payload.get("exception_info"):
            raise RuntimeError(f"infrastructure failure in {path}")
        reward_values = payload.get("verifier_result", {}).get("rewards", {})
        reward = float(reward_values.get("reward", 0))
        rewards.append(reward)
        task_component = next((part for part in path.parts if "__" in part), "unknown")
        category = task_component.split("__", 1)[0]
        categories.setdefault(category, []).append(reward)
    aggregate = sum(rewards) / len(rewards)
    if aggregate < minimum_reward:
        raise RuntimeError(f"aggregate reward {aggregate:.3f} below {minimum_reward}")
    for category, values in categories.items():
        score = sum(values) / len(values)
        if score < 0.5:
            raise RuntimeError(f"category {category} reward {score:.3f} below 0.5")


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--output", type=Path, default=Path("jobs/pluto-internal"))
    parser.add_argument("--model")
    parser.add_argument("--release-url")
    parser.add_argument("--release-sha256")
    parser.add_argument(
        "--base-url", default="https://api.openai.com/v1/chat/completions"
    )
    parser.add_argument("--api-key-env", default="OPENAI_API_KEY")
    args = parser.parse_args()
    tasks = sorted((Path(__file__).parent / "tasks").iterdir())
    if len(tasks) != 24:
        raise RuntimeError(f"expected 24 internal tasks, found {len(tasks)}")

    oracle_root = args.output / "oracle"
    run_tasks(tasks, "oracle", 1, oracle_root, [])
    summarize(oracle_root, 24, 1.0)

    if not all((args.model, args.release_url, args.release_sha256)):
        raise ValueError(
            "model and pinned release URL/SHA are required for the Pluto gate"
        )
    credential = os.environ.get(args.api_key_env)
    if not credential:
        raise ValueError(f"provider credential {args.api_key_env} is unset")
    pluto_root = args.output / "pluto"
    extra = [
        "--model",
        args.model,
        "--agent-kwarg",
        f"release_url={args.release_url}",
        "--agent-kwarg",
        f"release_sha256={args.release_sha256}",
        "--agent-kwarg",
        f"base_url={args.base_url}",
        "--agent-kwarg",
        f"api_key_env={args.api_key_env}",
        "--agent-env",
        f"{args.api_key_env}={credential}",
    ]
    for url in (args.base_url, args.release_url):
        host = urlparse(url).hostname
        if host:
            extra.extend(["--allow-agent-host", host])
    run_tasks(tasks, "harbor_pluto.agent:PlutoAgent", 3, pluto_root, extra)
    summarize(pluto_root, 72, 0.8)


if __name__ == "__main__":
    main()
