#!/usr/bin/env bash
#
# Measure `edit_file` friction against real models, headlessly.
#
# The tool's diagnostics exist to reduce the number of turns a small model
# spends recovering from a failed anchor. That is not something `cargo test` can
# measure: the unit tests assert a message is produced, and the question here is
# whether a model *acts* on it. So this drives real models over a fixture built
# to trip each known failure path, and reports the call counts.
#
# Every run is scored against an oracle — the fixture's correct final state — so
# a model that finishes fast by doing the wrong thing is not recorded as a win.
#
# Usage:
#   tests/evals/edit_file/bench.sh --models <a[,b,...]> [--trials N] [--out DIR]
#   tests/evals/edit_file/bench.sh --report <DIR>       # re-print an earlier run
#
# Example:
#   tests/evals/edit_file/bench.sh --models openrouter/free,deepseek/deepseek-v4-flash-0731 --trials 3
#
# A single trial is one sample of a stochastic process. Three or more per model
# before believing any difference; the report prints per-trial rows so a wide
# spread is visible rather than averaged away.

set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd -- "$script_dir/../../.." && pwd)"

models=""
trials=3
out_dir=""
report_only=""
max_requests=30
# Endpoint overrides, forwarded verbatim to `pluto run`. Their reason for
# existing is `mock-llm`: pointing the sweep at a replayed transcript exercises
# the whole harness — fixture, oracle, scoring — for free, which is how this
# script is smoke-tested without a provider bill.
base_url=""
provider_id=""
api_key_env=""

die() { printf 'error: %s\n' "$1" >&2; exit 1; }

while [[ $# -gt 0 ]]; do
    case "$1" in
        --models)  models="${2:-}"; shift 2 ;;
        --trials)  trials="${2:-}"; shift 2 ;;
        --out)     out_dir="${2:-}"; shift 2 ;;
        --report)  report_only="${2:-}"; shift 2 ;;
        --max-requests) max_requests="${2:-}"; shift 2 ;;
        --base-url)     base_url="${2:-}"; shift 2 ;;
        --provider-id)  provider_id="${2:-}"; shift 2 ;;
        --api-key-env)  api_key_env="${2:-}"; shift 2 ;;
        -h|--help) sed -n '2,30p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) die "unknown argument: $1" ;;
    esac
done

# ---------------------------------------------------------------------------
# The fixture.
#
# Written by the script rather than checked in, so a trial can never inherit
# debris from the last one, and so the traps are visible here next to the
# explanation of what each is for.
# ---------------------------------------------------------------------------
build_fixture() {
    local ws="$1"
    rm -rf "$ws"
    mkdir -p "$ws/src"

    # TAB-indented. A model that writes a space-indented anchor exercises the
    # whitespace-drift diagnostic; the edit must be refused rather than
    # silently replacing the file's tabs with spaces.
    printf 'pub struct Store {\n\tid: SessionId,\n}\n\nimpl Store {\n\tpub fn id(&self) -> SessionId {\n\t\tself.id\n\t}\n}\n' \
        > "$ws/src/store.rs"

    # The rename target, repeated: exercises replace_all, and the two identical
    # `log(id);` lines make a one-line anchor ambiguous.
    printf 'use crate::store::SessionId;\n\npub fn open(id: SessionId) -> SessionId {\n    log(id);\n    id\n}\n\npub fn close(id: SessionId) {\n    log(id);\n}\n' \
        > "$ws/src/session.rs"

    # A NON-BREAKING SPACE (U+00A0) before the `=`. Invisible on screen, so a
    # re-read cannot reveal it; only the confusable diagnostic names it.
    printf 'fn main() {\n    let total\xc2\xa0= compute();\n    println!("{}", total);\n}\n' \
        > "$ws/src/main.rs"

    git -C "$ws" init -q .
    git -C "$ws" add -A
    git -C "$ws" -c user.email=bench@local -c user.name=bench commit -qm fixture
}

# The oracle: what the workspace must contain when the task is done correctly.
# Compared byte-for-byte, so a model that "finishes" by mangling indentation or
# dropping the NBSP line fails rather than scoring a fast success.
write_oracle() {
    local dir="$1"
    printf 'pub struct Store {\n\tid: ConversationId,\n}\n\nimpl Store {\n\tpub fn id(&self) -> ConversationId {\n\t\tself.id\n\t}\n}\n' \
        > "$dir/store.rs"
    printf 'use crate::store::ConversationId;\n\npub fn open(id: ConversationId) -> ConversationId {\n    log(id);\n    id\n}\n\npub fn close(id: ConversationId) {\n    log(id);\n}\n' \
        > "$dir/session.rs"
    # The NBSP survives: the task renames the variable, not the whitespace.
    printf 'fn main() {\n    let sum\xc2\xa0= compute();\n    println!("{}", sum);\n}\n' \
        > "$dir/main.rs"
}

write_prompt() {
    cat > "$1" <<'PROMPT'
Rename the type `SessionId` to `ConversationId` everywhere in src/, including
the field, the parameter types, and the return types. Then in src/main.rs
rename the local variable `total` to `sum`.

Work only with read_file and edit_file. Do not use shell commands, sed, or
write_file. When you are done, state which files you changed.
PROMPT
}

# ---------------------------------------------------------------------------
# Scoring. Reads one events log and emits a single TSV row.
# ---------------------------------------------------------------------------
score_run() {
    python3 - "$1" "$2" "$3" <<'PY'
import json, sys

events_path, model, trial = sys.argv[1], sys.argv[2], sys.argv[3]

# Message fragments that identify each rejection, so a run can be attributed to
# a specific diagnostic rather than a bare failure count. Ordered: the first
# match wins, so the more specific fragments come first.
KINDS = [
    ("confusable",   "look-alike characters"),
    ("drift",        "ignoring whitespace"),
    ("partial",      "first non-blank line occurs"),
    ("ambiguous",    "occurs "),
    ("already",      "already applied"),
    ("overlap",      "overlap"),
    ("stale",        "changed since this session read it"),
    ("never_read",   "has not been read in this session"),
    ("absent",       "old_text not found"),
]

calls = fails = args_fails = 0
turns = 0
kinds = {}
tools = {}
saw_result = False

for line in open(events_path, encoding="utf-8"):
    line = line.strip()
    if not line:
        continue
    try:
        event = json.loads(line)
    except json.JSONDecodeError:
        continue          # a killed run leaves a torn final line
    kind = event.get("kind")
    # Turns, counted the way the mock server counts them: a turn ends when the
    # model speaks again after tool results came back.
    if kind in ("assistant_delta", "tool_started") and saw_result:
        turns += 1
        saw_result = False
    if kind == "tool_result":
        saw_result = True
        name = event.get("name", "?")
        tools[name] = tools.get(name, 0) + 1
        if name != "edit_file":
            continue
        calls += 1
        output = event.get("output", "") or ""
        if not output.startswith("tool execution failed") and "invalid tool arguments" not in output:
            continue
        fails += 1
        # An argument-shape rejection never reached the anchor logic at all.
        # Kept apart because it measures the schema's tolerance, not the
        # diagnostics.
        if "invalid tool arguments" in output:
            args_fails += 1
            label = "bad_args"
        else:
            label = next((n for n, fragment in KINDS if fragment in output), "other")
        kinds[label] = kinds.get(label, 0) + 1

turns += 1
detail = ",".join(f"{name}={count}" for name, count in sorted(kinds.items())) or "-"
other = ",".join(f"{name}={count}" for name, count in sorted(tools.items()) if name != "edit_file") or "-"
print("\t".join([model, str(trial), str(turns), str(calls), str(fails), str(args_fails), detail, other]))
PY
}

render_report() {
    local dir="$1"
    [[ -f "$dir/results.tsv" ]] || die "no results.tsv in $dir"
    printf '\n'
    printf '%-34s %5s %5s %5s %5s %6s  %s\n' MODEL TRIAL TURNS EDITS FAIL BADARG "REJECTIONS"
    printf '%.0s─' {1..104}; printf '\n'
    while IFS=$'\t' read -r model trial turns calls fails args detail _other; do
        printf '%-34s %5s %5s %5s %5s %6s  %s\n' \
            "$model" "$trial" "$turns" "$calls" "$fails" "$args" "$detail"
    done < "$dir/results.tsv"
    printf '\n'
    if [[ -f "$dir/verdicts.tsv" ]]; then
        printf 'CORRECTNESS (against the oracle)\n'
        while IFS=$'\t' read -r model trial verdict note; do
            printf '  %-34s trial %-3s %-9s %s\n' "$model" "$trial" "$verdict" "$note"
        done < "$dir/verdicts.tsv"
        printf '\n'
    fi
    if [[ -f "$dir/manifest.json" ]]; then
        printf 'PROVENANCE\n'
        sed 's/^/  /' "$dir/manifest.json"
        printf '\n'
    fi
    printf 'Logs: %s\n' "$dir"
    printf 'A single trial is one sample. Compare spreads, not single numbers.\n'
    printf 'To retain: copy manifest.json, results.tsv and verdicts.tsv into\n'
    printf 'a review artifact — never events.jsonl, which holds whole transcripts.\n\n'
}

if [[ -n "$report_only" ]]; then
    render_report "$report_only"
    exit 0
fi

[[ -n "$models" ]] || die "--models is required (comma-separated), or use --report DIR"

pluto="$repo_root/target/release/pluto"
# Built every run, not just when the binary is missing.
#
# A benchmark exists to attribute a difference in the numbers to a change in the
# code, so running a stale binary does not merely waste time — it produces a
# confident, wrong answer. `~/.cargo/bin/pluto` is avoided for exactly that
# reason (it was two commits behind the fixes under test once, and the run read
# as a regression), and an `if [[ ! -x ]]` guard here reintroduced the same
# defect one directory over: right path, arbitrarily old contents.
#
# Cargo's freshness check makes this a sub-second no-op when nothing changed.
printf 'building pluto (release)...\n' >&2
cargo build --release -p pluto-cli --bin pluto --manifest-path "$repo_root/Cargo.toml" >&2
[[ -x "$pluto" ]] || die "build reported success but $pluto is missing"
printf 'binary: %s (%s)\n' "$pluto" "$(git -C "$repo_root" rev-parse --short HEAD 2>/dev/null || echo 'no git')" >&2

if [[ -z "$out_dir" ]]; then
    out_dir="$repo_root/target/edit-bench/$(date +%Y%m%d-%H%M%S)"
fi
mkdir -p "$out_dir"
: > "$out_dir/results.tsv"
: > "$out_dir/verdicts.tsv"

oracle="$out_dir/oracle"
mkdir -p "$oracle"
write_oracle "$oracle"
write_prompt "$out_dir/prompt.txt"

# The provenance a reader needs to judge the numbers, written before the sweep
# so an interrupted run still says what it was.
#
# Aggregates alone are not auditable: "56% failure before and after" cannot be
# distinguished from noise without knowing it was 10 trials, which models, at
# which commit. This file plus `results.tsv` and `verdicts.tsv` are what a
# result is retained as — never `events.jsonl`, which holds whole transcripts
# and whatever the provider echoed into them.
{
    printf '{\n'
    printf '  "generated": "%s",\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    printf '  "commit": "%s",\n' "$(git -C "$repo_root" rev-parse HEAD 2>/dev/null || echo unknown)"
    printf '  "dirty": %s,\n' \
        "$(git -C "$repo_root" diff --quiet 2>/dev/null && echo false || echo true)"
    printf '  "models": "%s",\n' "$models"
    printf '  "trials_per_model": %s,\n' "$trials"
    printf '  "max_model_requests": %s,\n' "$max_requests"
    # The env var's *name*, never its value: the key itself must not reach a
    # file that gets committed.
    printf '  "base_url": "%s",\n' "${base_url:-default}"
    printf '  "provider_id": "%s",\n' "${provider_id:-default}"
    printf '  "api_key_env": "%s",\n' "${api_key_env:-default}"
    printf '  "sampling": "provider defaults; pluto run sets none",\n'
    printf '  "repro": "tests/evals/edit_file/bench.sh --models %s --trials %s"\n' "$models" "$trials"
    printf '}\n'
} > "$out_dir/manifest.json"

IFS=',' read -r -a model_list <<< "$models"
for model in "${model_list[@]}"; do
    for trial in $(seq 1 "$trials"); do
        slug="$(printf '%s' "$model" | tr '/:' '--')"
        run_dir="$out_dir/$slug/trial-$trial"
        mkdir -p "$run_dir"
        ws="$run_dir/ws"
        build_fixture "$ws"

        printf 'running %s trial %s ... ' "$model" "$trial" >&2
        # A model may legitimately fail; the run's exit status is recorded but
        # never aborts the sweep, or one bad model would hide every other row.
        # `endpoint=()` then `"${endpoint[@]}"` is an unbound-variable error
        # under `set -u` in bash 3.2, which is what macOS ships — and the empty
        # case is the *default* one, reached whenever no endpoint override is
        # passed. Seeding the array with the first real argument keeps it
        # non-empty, so no `${arr[@]+...}` guard is needed anywhere below.
        endpoint=(--max-model-requests "$max_requests")
        [[ -n "$base_url" ]]    && endpoint+=(--base-url "$base_url")
        [[ -n "$provider_id" ]] && endpoint+=(--provider-id "$provider_id")
        [[ -n "$api_key_env" ]] && endpoint+=(--api-key-env "$api_key_env")

        set +e
        "$pluto" run \
            --prompt-file "$out_dir/prompt.txt" \
            --workspace "$ws" \
            --state-dir "$run_dir/state" \
            --events "$run_dir/events.jsonl" \
            --model "$model" \
            "${endpoint[@]}" \
            --yolo > "$run_dir/stdout.txt" 2> "$run_dir/stderr.txt"
        status=$?
        set -e

        if [[ ! -s "$run_dir/events.jsonl" ]]; then
            printf 'no events (exit %s)\n' "$status" >&2
            printf '%s\t%s\t%s\t%s\n' "$model" "$trial" "ERROR" "no events; see stderr.txt" \
                >> "$out_dir/verdicts.tsv"
            continue
        fi

        score_run "$run_dir/events.jsonl" "$model" "$trial" >> "$out_dir/results.tsv"

        # Correctness, byte-for-byte against the oracle. Reported as its own
        # column rather than folded into the turn count: a model that gives up
        # early scores well on turns and must not look like the winner.
        mismatch=""
        for name in store.rs session.rs main.rs; do
            if ! cmp -s "$oracle/$name" "$ws/src/$name"; then
                mismatch="${mismatch:+$mismatch }$name"
            fi
        done
        if [[ -z "$mismatch" ]]; then
            printf '%s\t%s\t%s\t%s\n' "$model" "$trial" "CORRECT" "" >> "$out_dir/verdicts.tsv"
            printf 'correct\n' >&2
        else
            printf '%s\t%s\t%s\t%s\n' "$model" "$trial" "WRONG" "differs: $mismatch" \
                >> "$out_dir/verdicts.tsv"
            printf 'WRONG (%s)\n' "$mismatch" >&2
        fi
    done
done

render_report "$out_dir"
