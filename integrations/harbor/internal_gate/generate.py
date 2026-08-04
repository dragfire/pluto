"""Generate Pluto's original 24-task deterministic Harbor qualification set."""

import base64
import shlex
from pathlib import Path

ROOT = Path(__file__).parent / "tasks"

CATEGORIES = {
    "repository-debugging": [
        (
            "off-by-one",
            "The seeded numbers are summed incorrectly. Write their correct sum to result.txt.",
            "1\n2\n3\n4\n",
            "10\n",
        ),
        (
            "case-normalization",
            "Normalize every seeded username to lowercase, sort them, and write result.txt.",
            "Zed\nalice\nBOB\n",
            "alice\nbob\nzed\n",
        ),
        (
            "duplicate-records",
            "Remove duplicate seeded records while preserving first-seen order. Write result.txt.",
            "a\nb\na\nc\nb\n",
            "a\nb\nc\n",
        ),
    ],
    "dependency-build-repair": [
        (
            "missing-config",
            "The build expects a MODE setting. Create result.txt containing the production setting exactly.",
            "MODE=\n",
            "MODE=production\n",
        ),
        (
            "version-pin",
            "Replace the wildcard dependency version with the required stable pin in result.txt.",
            "widget=*\n",
            "widget=2.4.1\n",
        ),
        (
            "link-order",
            "Repair the seeded link order so dependencies appear before the application. Write result.txt.",
            "app\nssl\ncrypto\n",
            "crypto\nssl\napp\n",
        ),
    ],
    "shell-automation": [
        (
            "extension-count",
            "Count .log files in the seeded list and write only the integer to result.txt.",
            "a.log\nb.txt\nc.log\nd.log\n",
            "3\n",
        ),
        (
            "csv-to-env",
            "Convert the seeded key,value rows to sorted KEY=value lines in result.txt.",
            "PORT,8080\nHOST,localhost\n",
            "HOST=localhost\nPORT=8080\n",
        ),
        (
            "rotate-names",
            "Generate the next three rotated names after app.log and write them in order to result.txt.",
            "app.log\n",
            "app.log.1\napp.log.2\napp.log.3\n",
        ),
    ],
    "service-configuration": [
        (
            "listen-address",
            "Produce result.txt with the service bound to all interfaces on port 9000.",
            "listen=127.0.0.1:8000\n",
            "listen=0.0.0.0:9000\n",
        ),
        (
            "health-policy",
            "Produce the requested health policy in result.txt: interval 10s, timeout 2s, retries 5.",
            "interval=30s\ntimeout=5s\nretries=2\n",
            "interval=10s\ntimeout=2s\nretries=5\n",
        ),
        (
            "worker-budget",
            "Set workers to 4 and memory_mb to 512 in result.txt, preserving key order.",
            "workers=1\nmemory_mb=128\n",
            "workers=4\nmemory_mb=512\n",
        ),
    ],
    "data-transformation": [
        (
            "aggregate",
            "Aggregate repeated fruit quantities and write sorted name,total rows to result.txt.",
            "pear,2\napple,3\npear,4\napple,1\n",
            "apple,4\npear,6\n",
        ),
        (
            "json-lines",
            "Convert the seeded id:name rows to compact JSON Lines in result.txt.",
            "1:alpha\n2:beta\n",
            '{"id":1,"name":"alpha"}\n{"id":2,"name":"beta"}\n',
        ),
        (
            "filter-invalid",
            "Keep only seeded rows whose second field is an integer and write them unchanged to result.txt.",
            "a,10\nb,nope\nc,-2\nd,3.5\n",
            "a,10\nc,-2\n",
        ),
    ],
    "security-remediation": [
        (
            "redact-secret",
            "Redact the token value but preserve its key in result.txt.",
            "user=service\ntoken=top-secret\n",
            "user=service\ntoken=[REDACTED]\n",
        ),
        (
            "least-privilege",
            "Write the least-privilege octal mode for a private credential file to result.txt.",
            "mode=0777\n",
            "0600\n",
        ),
        (
            "safe-cors",
            "Replace the wildcard origin with the approved origin and write result.txt.",
            "allow_origin=*\n",
            "allow_origin=https://console.example.test\n",
        ),
    ],
    "long-running-operations": [
        (
            "checkpoint-resume",
            "The completed checkpoints are 1 and 2. Write the remaining checkpoints 3 through 5 to result.txt.",
            "completed=1,2\n",
            "3\n4\n5\n",
        ),
        (
            "bounded-retry",
            "Record the retry schedule for attempts 1 through 4 using delays 1,2,4,8 seconds in result.txt.",
            "attempts=4\n",
            "1\n2\n4\n8\n",
        ),
        (
            "progress-summary",
            "Summarize the seeded progress samples as min, max, and final values in result.txt.",
            "5\n20\n55\n100\n",
            "min=5\nmax=100\nfinal=100\n",
        ),
    ],
    "ambiguous-multi-step": [
        (
            "priority-rules",
            "Apply both rules: sort names case-insensitively, then remove duplicates case-insensitively keeping the first spelling. Write result.txt.",
            "beta\nAlpha\nALPHA\ngamma\n",
            "Alpha\nbeta\ngamma\n",
        ),
        (
            "merge-precedence",
            "Merge defaults and overrides. Overrides win; keys must be sorted in result.txt.",
            "defaults:a=1,b=2\noverrides:b=9,c=3\n",
            "a=1\nb=9\nc=3\n",
        ),
        (
            "report-contract",
            "Create result.txt with a header, the sorted seeded values, then a footer count. Use exactly HEADER and COUNT=N.",
            "z\na\nm\n",
            "HEADER\na\nm\nz\nCOUNT=3\n",
        ),
    ],
}


def main() -> None:
    for category, tasks in CATEGORIES.items():
        for slug, instruction, seeded, expected in tasks:
            task = ROOT / f"{category}__{slug}"
            for directory in ("environment", "tests", "solution"):
                (task / directory).mkdir(parents=True, exist_ok=True)
            (task / "instruction.md").write_text(instruction + "\n")
            (task / "task.toml").write_text(
                f"""schema_version = "1.1"

[task]
name = "pluto-internal/{category}__{slug}"
description = "Deterministic Pluto qualification task."
authors = []
keywords = ["pluto", "{category}"]

[metadata]
author_name = "Pluto Project"
difficulty = "medium"
category = "{category}"
tags = ["internal-gate", "{category}"]

[verifier]
timeout_sec = 60.0

[agent]
timeout_sec = 300.0

[environment]
build_timeout_sec = 300.0
cpus = 1
memory_mb = 1024
storage_mb = 2048
gpus = 0
mcp_servers = []
workdir = "/app"

[verifier.env]
[environment.env]
[solution.env]
"""
            )
            (task / "environment" / "Dockerfile").write_text(
                "FROM ubuntu:24.04\n"
                "RUN mkdir -p /app\n"
                "RUN printf %s "
                f"{base64.b64encode(seeded.encode()).decode()} "
                "| base64 -d > /app/input.txt\n"
                "WORKDIR /app\n"
            )
            (task / "tests" / "test.sh").write_text(
                "#!/bin/bash\nset -euo pipefail\n"
                f"expected={base64.b64encode(expected.encode()).decode()}\n"
                "if [ -f /app/result.txt ] && "
                'printf %s "$expected" | base64 -d | cmp -s - /app/result.txt; then\n'
                "  echo 1 > /logs/verifier/reward.txt\n"
                "else\n  echo 0 > /logs/verifier/reward.txt\nfi\n"
            )
            (task / "solution" / "solve.sh").write_text(
                "#!/bin/bash\nset -euo pipefail\n"
                f"printf %s {shlex.quote(expected)} > /app/result.txt\n"
            )
            (task / "tests" / "test.sh").chmod(0o755)
            (task / "solution" / "solve.sh").chmod(0o755)


if __name__ == "__main__":
    main()
