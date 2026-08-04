"""Cross-build the release-equivalent Linux AMD64 Pluto test artifact."""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import tempfile
from pathlib import Path


def repository_root() -> Path:
    return Path(__file__).resolve().parents[3]


def source_commit(root: Path) -> str:
    return subprocess.run(
        ["git", "rev-parse", "HEAD"],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()


def build(output: Path) -> None:
    root = repository_root()
    commit = source_commit(root)
    output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="pluto-buildx-") as temporary:
        exported = Path(temporary)
        subprocess.run(
            [
                "docker",
                "buildx",
                "build",
                "--platform",
                "linux/amd64",
                "--file",
                str(Path(__file__).with_name("builder.Dockerfile")),
                "--build-arg",
                f"SOURCE_COMMIT={commit}",
                "--output",
                f"type=local,dest={exported}",
                str(root),
            ],
            check=True,
        )
        for name in ("pluto", "pluto.sha256", "build-metadata.txt"):
            staging = output / f".{name}.tmp"
            shutil.copy2(exported / name, staging)
            os.replace(staging, output / name)
    (output / "build.json").write_text(
        json.dumps(
            {
                "source_commit": commit,
                "target": "x86_64-unknown-linux-musl",
                "builder_image": (
                    "rust:alpine@"
                    "sha256:3c38f3f82c2f3d73da3b38e18d279393a04cb43ddded0e35088a8c3324d40900"
                ),
            },
            indent=2,
        )
        + "\n"
    )


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--output",
        type=Path,
        default=Path(__file__).resolve().parents[1] / "artifacts",
    )
    build(parser.parse_args().output.resolve())


if __name__ == "__main__":
    main()
