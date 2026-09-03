#!/usr/bin/env python3
"""Convert a `pluto run --events` JSONL log into a mock-llm turn fixture.

The mock server (`pluto-cli/src/bin/mock_llm.rs`) reads a JSON array of
`{content, reasoning, tool_calls: [{id, name, args}]}` and replays one entry per
assistant turn, selecting by position. So the only thing that matters here is
that turns come out in the order the model produced them, with each turn's tool
calls attached to it.

Turn boundaries: `assistant_delta` events accumulate into the current turn's
content, `tool_started` events attach to it. A turn closes when tool results
come back and the model starts speaking again — i.e. on the first delta or
tool_started that follows a tool_result.

Why: a recorded run is the only fixture whose tool calls, argument shapes, and
prose are ones a real model actually produced. Replaying one turns a live
session into a deterministic regression test for the *tool* — change `edit_file`
and replay, and any anchor that used to land and no longer does shows up
immediately, at no provider cost.

What it cannot do is tell you whether a better diagnostic changes the model's
next move: the following turn is already written. That still needs a live run.

    tests/evals/edit_file/events_to_replay.py <events.jsonl> <replay.json> [--strip-root DIR]

    cargo run -p pluto-cli --bin mock-llm -- --fixture <replay.json> --untamed
    # --untamed is required: taming redirects edit_file at a scratch directory,
    # which is right for replaying an old session against your real tree and
    # exactly wrong when edit_file is the thing under test.

Absolute workspace paths are rewritten to relative ones. A model may address
files either way, and one that used absolute paths recorded the *original*
workspace — which the replay, running somewhere else, rejects with "resolves
outside workspace root", turning every edit into a failure that never happened
live. Tool paths resolve against the workspace root anyway, so relative paths
replay anywhere. `--strip-root` overrides the directory to strip; by default it
is the `ws` beside the events log, which is where the bench puts it.
"""

import json
import sys


def relativize(args: str, strip_root: str | None) -> str:
    """Rewrite `<strip_root>/x` to `x` inside a recorded tool-call argument blob.

    Done on the raw JSON *text*, not on parsed fields, because the path can
    appear anywhere a model chose to put it — `absolute_path`, a nested `files`
    entry, or inside an anchor quoting a diagnostic. A workspace path contains
    no character JSON escapes, so substring replacement over the encoded form is
    safe and needs no schema knowledge.
    """
    if not strip_root:
        return args
    # Longest first: the bare root must not be rewritten before the
    # root-with-separator, or `<root>/src` becomes `./src` by way of the
    # shorter match.
    out = args.replace(f"{strip_root}/", "")
    return out.replace(strip_root, ".")


def main() -> int:
    argv = sys.argv[1:]
    strip_root = None
    if "--strip-root" in argv:
        at = argv.index("--strip-root")
        try:
            strip_root = argv[at + 1]
        except IndexError:
            print("--strip-root needs a directory", file=sys.stderr)
            return 2
        del argv[at : at + 2]
    if len(argv) != 2:
        print(__doc__, file=sys.stderr)
        return 2
    source, destination = argv[0], argv[1]

    import os

    if strip_root is None:
        candidate = os.path.join(os.path.dirname(os.path.abspath(source)), "ws")
        if os.path.isdir(candidate):
            strip_root = candidate
    strip_root = os.path.abspath(strip_root) if strip_root else None

    events = []
    for line in open(source, encoding="utf-8"):
        line = line.strip()
        if not line:
            continue
        try:
            events.append(json.loads(line))
        except json.JSONDecodeError:
            # A run killed mid-write leaves a torn last line. Everything before
            # it is still a valid prefix of the conversation.
            print("warning: skipping an unparsable line", file=sys.stderr)
    events.sort(key=lambda e: e.get("sequence", 0))

    turns = []
    content, reasoning, calls = [], [], []
    saw_result = False

    def flush():
        nonlocal content, reasoning, calls, saw_result
        if content or calls:
            turns.append(
                {
                    "content": "".join(content),
                    "reasoning": "".join(reasoning) or None,
                    "tool_calls": calls,
                }
            )
        content, reasoning, calls = [], [], []
        saw_result = False

    for event in events:
        kind = event.get("kind")
        if kind in ("assistant_delta", "tool_started") and saw_result:
            flush()
        if kind == "assistant_delta":
            content.append(event.get("content") or "")
            if event.get("reasoning"):
                reasoning.append(event["reasoning"])
        elif kind == "tool_started":
            calls.append(
                {
                    "id": event.get("id", ""),
                    "name": event.get("name", ""),
                    "args": relativize(event.get("args", "{}"), strip_root),
                }
            )
        elif kind == "tool_result":
            saw_result = True
    flush()

    json.dump(turns, open(destination, "w", encoding="utf-8"), indent=2)

    tools = sum(len(turn["tool_calls"]) for turn in turns)
    print(f"{len(turns)} turns, {tools} tool calls -> {destination}")
    for index, turn in enumerate(turns):
        names = ", ".join(call["name"] for call in turn["tool_calls"]) or "-"
        head = " ".join(turn["content"].split())[:60]
        print(f"  turn {index}: [{names}] {head}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
