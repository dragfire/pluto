"""Opt-in container configuration that lets bubblewrap run inside the task.

Nothing here is active by default. `run_gate.py` uses it only when
`--task-sandbox` is passed, and the gate's default invocation produces the same
Harbor command and the same `gate-lock.json` fields it always did.

Why it exists: the scenario's two `bash` calls escalate to host approval and are
denied, because the task container can neither create the namespaces bubblewrap
needs nor, in fact, run bubblewrap at all — the task image installs only
`ca-certificates`. The engine's confinement is therefore never exercised on
Linux, which is the platform that ships. Three things have to be true together:

1. **`CAP_SYS_ADMIN`.** Docker's default profile allows `clone`/`unshare` only
   when the container holds it, so without it namespace creation fails first.
2. **`pivot_root`.** It appears nowhere in the default profile, so it falls to
   `defaultAction: SCMP_ACT_ERRNO` and is denied even with the capability.
   Relaxing seccomp *without* the capability changes nothing, which is why both
   halves are needed and why neither was enough alone when they were tested
   separately (`docs/plans/PLUTO_RENAME_HANDOFF.md`).
3. **A `bwrap` binary.** Supplied by `Dockerfile.sandbox`, selected through the
   overlay's `build.dockerfile`, never by the default build.

## Provenance is fixed, not supplied

The base profile is vendored beside this file with its upstream commit, digest
and license in `PROVENANCE.json`. Neither the file nor its digest is a caller
argument: a checksum chosen by the caller pins nothing, since any base plus its
own digest would satisfy the check. `derive()` reads the vendored base, verifies
it against the digest recorded here, and adds exactly one rule; `validate()`
compares a candidate profile against that derivation in full, so an unrelated
allow rule — an ungated `open_by_handle_at`, say — is rejected wherever it sits
in the document.
"""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
from typing import Any

SANDBOX_DIR = Path(__file__).resolve().parent / "sandbox"
PROVENANCE = SANDBOX_DIR / "PROVENANCE.json"
BASE_PROFILE = SANDBOX_DIR / "seccomp-base.json"
LICENSE = SANDBOX_DIR / "LICENSE.moby-profiles"
# Materialized per run beside the gate's other artifacts. Not committed: a
# second copy of a derived file is a second thing to drift, and the gate has to
# regenerate and re-validate it anyway before Compose reads it.
DERIVED_PROFILE_NAME = "seccomp-pluto-bwrap.json"

# The identity of the base, restated here so a tampered `PROVENANCE.json` and a
# tampered profile cannot agree with each other. Both are checked.
BASE_SHA256 = "536529b665dd0972c37bfb569f5d4ac8a53592e7b00752bc39ff063ca9864c74"
BASE_COMMIT = "836ae4d37ef2ec995c77c99fc55f5b5f3af3a897"
BASE_URL = (
    "https://raw.githubusercontent.com/moby/profiles/"
    f"{BASE_COMMIT}/seccomp/default.json"
)
# Docker Engine 29.6.2's go.mod requires github.com/moby/profiles/seccomp
# v0.2.3, whose tag is the commit above.
ENGINE_VERSION = "29.6.2"

# The one rule the derivation adds, and the capability it is gated on.
ALLOWED_SYSCALL = "pivot_root"
GATING_CAPABILITY = "CAP_SYS_ADMIN"

# The capability the overlay adds. Docker spells it without the `CAP_` prefix.
ADDED_CAPABILITY = "SYS_ADMIN"

COMPOSE_OVERLAY = Path(__file__).resolve().parent / "sandbox-compose.yaml"
SANDBOX_DOCKERFILE_NAME = "Dockerfile.sandbox"
SANDBOX_DOCKERFILE = (
    Path(__file__).resolve().parent
    / "tasks"
    / "tool-loop"
    / "environment"
    / SANDBOX_DOCKERFILE_NAME
)
TASK_DOCKERFILE = SANDBOX_DOCKERFILE.with_name("Dockerfile")
# The one package the sandbox image adds to the task image.
SANDBOX_PACKAGE = "bubblewrap"

PROFILE_ENVIRONMENT_VARIABLE = "PLUTO_MOCK_OPENAI_SECCOMP"

# Apache-2.0 4(b): a modified copy must say that it was changed, and it must say
# so in the file itself rather than only in a sibling document.
DERIVED_HEADER = {
    "source": BASE_URL,
    "source_sha256": BASE_SHA256,
    "source_license": "Apache-2.0, see sandbox/LICENSE.moby-profiles",
    "modification": (
        f"adds one rule: {ALLOWED_SYSCALL} allowed only with {GATING_CAPABILITY}"
    ),
    "generated_by": "mock_openai/task_sandbox.py",
}


class ProfileError(RuntimeError):
    """A profile is not the pinned base plus exactly the approved rule."""


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def _load(path: Path) -> dict[str, Any]:
    document = json.loads(path.read_text())
    if not isinstance(document, dict):
        raise ProfileError(f"{path} is not a seccomp profile object")
    return document


def load_base() -> dict[str, Any]:
    """The vendored base, refused unless it is byte-for-byte the pinned one."""
    digest = sha256(BASE_PROFILE)
    if digest != BASE_SHA256:
        raise ProfileError(
            f"{BASE_PROFILE} has sha256 {digest}, expected {BASE_SHA256}. "
            f"The pinned base is {BASE_URL} (vendored for Docker Engine "
            f"{ENGINE_VERSION}); re-fetch it rather than editing it."
        )
    return _load(BASE_PROFILE)


def derive() -> dict[str, Any]:
    """The pinned base plus the one rule bubblewrap needs, and nothing else."""
    document = load_base()
    syscalls = document.get("syscalls")
    if not isinstance(syscalls, list):
        raise ProfileError(f"{BASE_PROFILE} has no syscalls list")
    for entry in syscalls:
        if isinstance(entry, dict) and ALLOWED_SYSCALL in entry.get("names", []):
            raise ProfileError(
                f"{BASE_PROFILE} already mentions {ALLOWED_SYSCALL}; the rule "
                "below was written for a base that denies it"
            )
    return {
        "_pluto": DERIVED_HEADER,
        **document,
        "syscalls": [
            *syscalls,
            {
                "names": [ALLOWED_SYSCALL],
                "action": "SCMP_ACT_ALLOW",
                "includes": {"caps": [GATING_CAPABILITY]},
            },
        ],
    }


def render(document: dict[str, Any]) -> str:
    """Upstream's own formatting: tab indentation, one key per line.

    Chosen so the vendored base round-trips byte-for-byte through this
    function, which is what lets a reader diff the derived profile against the
    base and see only the added rule instead of a whole-file reformat.
    """
    # No trailing newline: upstream's file has none, and the base has to round
    # trip exactly for the derived profile to read as a one-rule diff.
    return json.dumps(document, indent="\t")


def materialize(directory: Path) -> Path:
    """Write the derived profile for this run and return its path.

    The gate never accepts a profile from the caller. The only profile it can
    use is the one derived here from the vendored, digest-checked base, so
    "which policy did this run apply" has exactly one answer.
    """
    directory.mkdir(parents=True, exist_ok=True)
    path = directory / DERIVED_PROFILE_NAME
    path.write_text(render(derive()))
    validate(path)
    return path


def validate(profile: Path) -> None:
    """Refuse anything that is not exactly the approved derivation.

    Structural equality, not a spot check. A profile that merely *contains* the
    `pivot_root` rule is also satisfied by one that additionally allows
    something else, or that quietly drops a `SCMP_ACT_ERRNO` entry the base
    relies on — and the container would be more permissive than the review said
    while every targeted assertion still passed.
    """
    candidate = _load(profile)
    expected = derive()
    if candidate == expected:
        return

    differences = sorted(
        set(candidate) ^ set(expected)
        | {
            key
            for key in set(candidate) & set(expected)
            if candidate[key] != expected[key]
        }
    )
    raise ProfileError(
        f"{profile} is not the approved derivation of {BASE_URL}: "
        f"differs at {', '.join(differences) or 'an unknown key'}. "
        f"Regenerate it with `python mock_openai/task_sandbox.py --output {profile}`."
    )


def lock_entry(profile: Path) -> dict[str, Any]:
    """What `gate-lock.json` records about the permissions a run actually used.

    Without this the lock says nothing about the container's privileges, so a
    default run and one with `CAP_SYS_ADMIN` and a relaxed profile produce
    indistinguishable provenance.
    """
    return {
        "mode": "task-sandbox",
        "base_commit": BASE_COMMIT,
        "base_url": BASE_URL,
        "base_sha256": BASE_SHA256,
        "engine_version_profile_was_pinned_for": ENGINE_VERSION,
        "applied_profile_sha256": sha256(profile),
        "compose_overlay_sha256": sha256(COMPOSE_OVERLAY),
        "task_dockerfile": SANDBOX_DOCKERFILE_NAME,
        "task_dockerfile_sha256": sha256(SANDBOX_DOCKERFILE),
        "added_capabilities": [ADDED_CAPABILITY],
        "allowed_syscalls": [ALLOWED_SYSCALL],
    }


def main() -> None:
    """Print the profile the gate would apply, for review. Runs no Docker."""
    parser = argparse.ArgumentParser(description=main.__doc__)
    parser.add_argument(
        "--output",
        type=Path,
        help="write the profile here instead of stdout",
    )
    arguments = parser.parse_args()
    if arguments.output is None:
        print(render(derive()), end="")
        return
    arguments.output.write_text(render(derive()))
    validate(arguments.output)
    print(f"wrote {arguments.output} ({sha256(arguments.output)})")


if __name__ == "__main__":
    main()
