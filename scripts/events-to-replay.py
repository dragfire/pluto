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

    scripts/events-to-replay.py <events.jsonl> <replay.json>

    cargo run -p pluto-cli --bin mock-llm -- --fixture <replay.json> --untamed
    # --untamed is required: taming redirects edit_file at a scratch directory,
    # which is right for replaying an old session against your real tree and
    # exactly wrong when edit_file is the thing under test.
"""

import json
import sys


def main() -> int:
    if len(sys.argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    source, destination = sys.argv[1], sys.argv[2]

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
                    "args": event.get("args", "{}"),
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
