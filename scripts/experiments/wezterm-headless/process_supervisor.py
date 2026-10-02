#!/usr/bin/env python3
"""Keep a PTY pane alive briefly after the real Pluto process exits."""

from __future__ import annotations

import json
import os
import pathlib
import subprocess
import sys
import time


def main() -> int:
    if len(sys.argv) != 2:
        return 64
    status_path = pathlib.Path(os.environ["PLUTO_PROCESS_STATUS"])
    release_path = pathlib.Path(os.environ["PLUTO_PROCESS_EXIT_RELEASE"])
    resume_latest = os.environ.get("PLUTO_PROCESS_RESUME_LATEST", "0")
    if resume_latest not in {"0", "1"}:
        raise ValueError("PLUTO_PROCESS_RESUME_LATEST must be 0 or 1")
    arguments = [sys.argv[1]]
    if resume_latest == "1":
        arguments.append("--resume")
    process = subprocess.Popen(arguments, close_fds=True)
    pid_path = status_path.with_name("pluto.pid")
    pid_temporary = pid_path.with_suffix(".tmp")
    pid_temporary.write_text(f"{process.pid}\n", encoding="ascii")
    os.replace(pid_temporary, pid_path)
    returncode = process.wait()
    temporary = status_path.with_suffix(".tmp")
    temporary.write_text(
        json.dumps({"returncode": returncode, "finished_monotonic": time.monotonic()}) + "\n",
        encoding="utf-8",
    )
    os.replace(temporary, status_path)
    deadline = time.monotonic() + 30
    while not release_path.exists() and time.monotonic() < deadline:
        time.sleep(0.04)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
