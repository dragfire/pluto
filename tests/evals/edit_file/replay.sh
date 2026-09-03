#!/usr/bin/env bash
#
# Replay a recorded bench trial against the current `edit_file`, end to end.
#
# Takes a trial directory and does the rest: converts its events log to a
# mock-llm turn fixture, starts the server on a free port, runs the bench
# against it, and shuts the server down. No ports, no PIDs, no temp files.
#
# The point is regression testing. A recorded run is the only fixture whose tool
# calls and argument shapes are ones a real model actually produced; replaying
# one is deterministic and free, so an `edit_file` change that breaks a
# previously-working anchor shows up immediately.
#
# Usage:
#   tests/evals/edit_file/replay.sh openrouter-free/trial-1
#   tests/evals/edit_file/replay.sh <any dir containing events.jsonl>
#   tests/evals/edit_file/replay.sh <a whole bench run dir> # replays every trial
#
# A bare `openrouter-free/trial-1` is resolved against the most recent run in
# target/edit-bench, so the usual case needs no path at all.
#
# What a replay cannot tell you: whether a better diagnostic changes the model's
# *next* move. That turn is already recorded. Only a live run answers that.

set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd -- "$script_dir/../../.." && pwd)"
bench_root="$repo_root/target/edit-bench"

die() { printf 'error: %s\n' "$1" >&2; exit 1; }

[[ $# -ge 1 ]] || { sed -n '2,24p' "$0" | sed 's/^# \{0,1\}//'; exit 2; }
target="$1"

# ---------------------------------------------------------------------------
# Resolve the argument to a directory.
#
# Three spellings accepted, cheapest first: a path as given, a path relative to
# the newest bench run, and finally a search across every run. The search is
# last because two runs can hold the same trial name and the newest is almost
# always the one meant.
# ---------------------------------------------------------------------------
resolve_target() {
    local candidate="$1"
    if [[ -d "$candidate" ]]; then
        (cd "$candidate" && pwd); return 0
    fi
    local latest
    latest="$(ls -1d "$bench_root"/*/ 2>/dev/null | sort | tail -1 || true)"
    if [[ -n "$latest" && -d "$latest/$candidate" ]]; then
        (cd "$latest/$candidate" && pwd); return 0
    fi
    local found
    found="$(find "$bench_root" -type d -path "*/$candidate" 2>/dev/null | sort | tail -1 || true)"
    if [[ -n "$found" ]]; then
        (cd "$found" && pwd); return 0
    fi
    return 1
}

resolved="$(resolve_target "$target")" \
    || die "cannot find '$target' — pass a directory, or a trial name present under $bench_root"

# One trial, or every trial beneath a run directory.
trials=()
if [[ -f "$resolved/events.jsonl" ]]; then
    trials=("$resolved")
else
    while IFS= read -r log; do
        trials+=("$(dirname "$log")")
    done < <(find "$resolved" -name events.jsonl -type f | sort)
fi
[[ ${#trials[@]} -gt 0 ]] || die "no events.jsonl under $resolved"

mock_bin="$repo_root/target/debug/mock-llm"
printf 'building mock-llm...\n' >&2
cargo build -p pluto-cli --bin mock-llm --manifest-path "$repo_root/Cargo.toml" >&2
[[ -x "$mock_bin" ]] || die "build succeeded but $mock_bin is missing"

work="$(mktemp -d)"
mock_pid=""

# ---------------------------------------------------------------------------
# An isolated HOME with the no-progress budget switched off.
#
# That budget stops a live model that has stopped making progress, and it is
# right to have on. A replay is not a live model: it reissues a recorded
# sequence, and the early turns of a real session are often a long run of reads
# and searches that the heuristic scores as futile. One recorded run that
# finished cleanly in 17 requests with 6 edits was cut off at request 12 on
# replay, before it reached its first edit — the harness reported zero edits and
# a WRONG verdict for a transcript that had been correct. A replay that silently
# diverges from what it is replaying is worse than no replay.
#
# Built from the real config rather than written from scratch, because
# `[runtime]` has required fields and a minimal file fails to parse with
# "missing field `model`".
# ---------------------------------------------------------------------------
real_home="${HOME:?HOME must be set}"
replay_home="$work/home"
mkdir -p "$replay_home/.pluto"
python3 - "$real_home/.pluto/config.toml" "$replay_home/.pluto/config.toml" <<'PY'
import sys, pathlib

source, destination = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
KEY = "max_no_progress_model_requests"
SECTION = "[runtime.budget]"

lines = source.read_text(encoding="utf-8").splitlines() if source.exists() else []
# Drop any existing setting so ours is the only one; a duplicate key is a TOML
# parse error, not a last-one-wins.
lines = [line for line in lines if not line.strip().startswith(KEY)]

if any(line.strip() == SECTION for line in lines):
    at = next(i for i, line in enumerate(lines) if line.strip() == SECTION)
    lines.insert(at + 1, f"{KEY} = false")
else:
    # Appended at end of file, where a new table cannot capture keys that
    # belong to another one.
    lines += ["", SECTION, f"{KEY} = false"]

destination.write_text("\n".join(lines) + "\n", encoding="utf-8")
PY

# Credentials and the model catalogue come along so the isolated HOME behaves
# like the real one in every respect except the budget.
for extra in credentials.toml models.toml; do
    [[ -f "$real_home/.pluto/$extra" ]] && cp "$real_home/.pluto/$extra" "$replay_home/.pluto/$extra"
done
# The Rust toolchain resolves both of these through HOME, so moving HOME without
# pinning them makes cargo re-download everything and makes rustup fail outright
# with "could not choose a version of cargo to run". Only Pluto's own
# configuration is meant to be isolated here, not the build.
export CARGO_HOME="${CARGO_HOME:-$real_home/.cargo}"
export RUSTUP_HOME="${RUSTUP_HOME:-$real_home/.rustup}"
# Kill the server on *any* exit, including the failure paths and Ctrl-C. A
# replay that dies leaving a listener bound is a port leak the next run inherits
# as a confusing "connection refused" against a stale transcript.
cleanup() {
    [[ -n "$mock_pid" ]] && kill "$mock_pid" 2>/dev/null || true
    rm -rf "$work"
}
trap cleanup EXIT INT TERM

printf 'replaying %s trial(s)\n' "${#trials[@]}" >&2

for trial in "${trials[@]}"; do
    label="$(basename "$(dirname "$trial")")/$(basename "$trial")"
    printf '\n=== %s ===\n' "$label" >&2

    fixture="$work/replay.json"
    python3 "$script_dir/events_to_replay.py" "$trial/events.jsonl" "$fixture" >&2 \
        || die "converting $trial/events.jsonl failed"

    # `--port 0` lets the OS choose and mock-llm prints the result on stdout.
    # Picking a port here instead would be a race: it can be taken between the
    # probe and the bind, after which requests reach a stranger.
    log="$work/mock.log"
    : > "$log"
    "$mock_bin" --fixture "$fixture" --untamed --port 0 > "$log" 2>"$work/mock.err" &
    mock_pid=$!

    port=""
    for _ in $(seq 1 100); do
        port="$(sed -n 's/^listening 127\.0\.0\.1:\([0-9]*\)$/\1/p' "$log" | head -1)"
        [[ -n "$port" ]] && break
        kill -0 "$mock_pid" 2>/dev/null || break
        sleep 0.1
    done
    if [[ -z "$port" ]]; then
        cat "$work/mock.err" >&2
        die "mock-llm did not report a port"
    fi
    printf 'mock-llm on port %s\n' "$port" >&2

    # `--untamed` above is load-bearing: taming redirects edit_file at a scratch
    # directory, which is right for replaying against a real tree and exactly
    # wrong when edit_file is the thing being measured.
    HOME="$replay_home" MOCK_KEY=unused "$script_dir/bench.sh" \
        --models mock/replay \
        --trials 1 \
        --max-requests 60 \
        --provider-id openai-compatible \
        --base-url "http://127.0.0.1:$port/v1" \
        --api-key-env MOCK_KEY \
        --out "$bench_root/replay-$(basename "$(dirname "$trial")")-$(basename "$trial")"

    kill "$mock_pid" 2>/dev/null || true
    wait "$mock_pid" 2>/dev/null || true
    mock_pid=""
done
