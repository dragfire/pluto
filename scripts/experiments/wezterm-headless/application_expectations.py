"""Fixed content obligations for the finite reducer-driven application fixture.

These rows come from its literal words and independent wrapping controls,
not FrameCompiler, the driver's placement state, or either terminal capture.
"""

_HEADER = ["PLUTO", "✨ Tip: / for commands", ""]
_SUBMITTED_DRAFT = ["❯ INPUT-LINE-ONE", "  INPUT-LINE-TWO", "  INPUT-LINE-THREE", ""]


def _response(index: int, width: int) -> list[str]:
    first = f"ANS{index:02} begin"
    if width == 40:
        prefix = [first + " long-transcript-word"]
    elif width == 32:
        prefix = [first, "long-transcript-word"]
    else:
        raise ValueError(f"unmeasured application width: {width}")
    return prefix + ["long-transcript-word", "long-transcript-word  middle",
                     "width-sensitive-content", "width-sensitive-content",
                     "width-sensitive-content  finish"]


def cement(label: str) -> list[str]:
    if label == "initial-update-40":
        rows = _HEADER.copy()
        for index in range(10):
            if index:
                rows.append("")
            rows += [f"❯ fixture request {index:02}", ""] + _response(index, 40)
        return rows
    if label in {"bounded-replay-40", "append-after-bounded-40"}:
        rows = _HEADER + _response(7, 40)
        for index in (8, 9):
            rows += ["", f"❯ fixture request {index:02}", ""] + _response(index, 40)
        if label == "append-after-bounded-40":
            rows += [""] + _SUBMITTED_DRAFT + _response(10, 40)
        return rows
    if label == "resize-replay-32":
        width, partial_tail_rows = 32, 2
    elif label == "resize-replay-40":
        width, partial_tail_rows = 40, 4
    else:
        raise ValueError(f"checkpoint has no fixed cement contract: {label}")
    tail = _response(8, width)[-partial_tail_rows:]
    return (_HEADER + tail + ["", "❯ fixture request 09", ""] + _response(9, width)
            + [""] + _SUBMITTED_DRAFT + _response(10, width))


def live(width: int) -> list[str]:
    if width not in {40, 32}:
        raise ValueError(f"unmeasured application width: {width}")
    content_width = width - 1

    def input_row(prefix: str) -> str:
        return prefix + " " * (content_width - len(prefix) - 1) + "│"

    rows = ["", "╭" + "─" * (width - 3) + "╮",
            input_row("│ ❯ INPUT-LINE-ONE"), input_row("│ INPUT-LINE-TWO"),
            input_row("│ INPUT-LINE-THREE"), "╰" + "─" * (width - 3) + "╯"]
    if width == 40:
        return rows + ["[build] · transcript · 0/200k · ↑0 · ↓0"]
    return rows + ["[build] · transcript · 0/200k ", "· ↑0 · ↓0"]
