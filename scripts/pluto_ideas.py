#!/usr/bin/env python3
"""PLUTO brand studies: four terminal-first marks, previewed in ANSI and HTML.

python3 scripts/pluto_ideas.py
python3 scripts/pluto_ideas.py --mark ecliptic --width 44 --theme light
python3 scripts/pluto_ideas.py --fixture --mark barycenter
python3 scripts/pluto_ideas.py --contrast
python3 scripts/pluto_ideas.py --html docs/pluto-brand-studies.html --force
python3 scripts/pluto_ideas.py --fixture --html docs/pluto-fixture-preview.html --force

Every mark here is built from characters, not from a picture of a planet. The
header this studies is three rows at >=56 columns and one row below that
(pluto-cli/src/ui/components/transcript/header.rs), so a mark that needs an
eight-row orbit to read is not a candidate however well it draws on a website.

Two surfaces, and they have opposite properties:

  header  cemented into native scrollback exactly once and never revised
          ("settled rows must render identically every frame, since scrollback
          is written once" — transcript/render.rs; "cement is never revised" —
          regression_seeds.rs; the append-once watermark lives in frame.rs).
  status  the live tail, redrawn every frame (frame.rs), and already the owner
          of context_tokens() / context_limit() (components/status.rs).

A mark whose position encodes context fill therefore CANNOT live in the header:
it would freeze at the fill it was cemented with and never move again, which is
an instrument that lies. It belongs in the status region.

The header is cemented at session start, when context is empty — so a fill-driven
mark rendered there is not frozen at an arbitrary value, it is correctly showing
zero. That is why Drift's header form is the intact word `pluto`.

Creative naming studies only; no availability or trademark research is implied.
"""

import argparse
import contextlib
from dataclasses import dataclass
from html import escape
import io
import json
import os
from pathlib import Path
import re
import shutil
import textwrap
from typing import Callable


DEFAULT_FIXTURE = Path(__file__).resolve().parent.parent / "pluto-cli/fixtures/resize-reflow.jsonl"

# Illustrative session metadata, shared by every preview so the marks are
# compared against identical content rather than against each other's copy.
MODEL = "ling-3.0-flash-sante"
PROVIDER = "openrouter · free"
SESSION = "23a895fa"
DEMO_CONTEXT = (48_200, 262_100)
# What the header spends its trailing slot on. It has to be static: cement is
# written once, so a live reading there is stale from the next token onward.
TIP = "/ for commands"

# The two-column header threshold in the Rust renderer. Below it the header is
# a single line, which is the size every mark actually has to survive.
WIDE_MIN = 56


@dataclass
class FixturePreview:
    source: str
    blocks: list
    incoming: int | None = None
    outgoing: int | None = None


def load_fixture(path):
    """Read the first completed turn; fixture tools are never executed.

    Only this preview's supported event subset is accepted. In particular,
    the post-turn timer/usage sentinel in resize-reflow is not another turn.
    """
    preview = FixturePreview(path.name, [])
    with path.open(encoding="utf-8") as source:
        for number, raw in enumerate(source, 1):
            if not raw.strip():
                continue
            try:
                event = json.loads(raw)
                kind = event["kind"]
                if kind == "turn_complete":
                    if not preview.blocks:
                        raise ValueError("turn has no content")
                    return preview
                if kind in ("prompt", "reasoning_chunk", "text_chunk"):
                    value = event["text"]
                    if not isinstance(value, str):
                        raise ValueError("text must be a string")
                    if preview.blocks and preview.blocks[-1][0] == kind and kind != "prompt":
                        previous_kind, previous = preview.blocks[-1]
                        preview.blocks[-1] = (previous_kind, previous + value)
                    else:
                        preview.blocks.append((kind, value))
                elif kind == "tool_started":
                    preview.blocks.append((kind, event["name"] + "  " + event["args"]))
                elif kind == "tool_result":
                    if event.get("status", "ok") not in (None, "ok"):
                        raise ValueError("only successful tool results are supported in this study")
                    if not isinstance(event["output"], str):
                        raise ValueError("tool output must be a string")
                    preview.blocks.append((kind, event["output"]))
                elif kind == "stream_usage":
                    for field in ("input_tokens", "output_tokens"):
                        if type(event[field]) is not int or event[field] < 0:
                            raise ValueError(f"{field} must be a nonnegative integer")
                    preview.incoming = event["input_tokens"]
                    preview.outgoing = event["output_tokens"]
                else:
                    raise ValueError(f"unsupported preview event: {kind}")
            except (ValueError, KeyError, TypeError) as error:
                raise ValueError(f"{path}:{number}: {error}") from error
    raise ValueError(f"{path}: no completed turn")


# --------------------------------------------------------------------------
# Color
# --------------------------------------------------------------------------

# Three tiers, because the terminal and the web have opposite freedoms.
#
#   terminal  Background-agnostic chrome. ONE value, used on a dark and a light
#             terminal alike, because the product never paints a background.
#             Gated at 3:1 — this is decorative chrome, not body copy, and body
#             copy always inherits the terminal's own foreground.
#   on_dark   Where we own the surface (site, slides, app) and it is dark.
#   on_light  Where we own the surface and it is light. Both gated at 4.5:1.
#
# No hex clears 4.5:1 on both terminals — see `--contrast` — so tier 1 is the
# only honest place to relax the target, and `--contrast` reports which roles
# actually make even 3:1 rather than assuming the tier covers them all.
PALETTES = {
    "tombaugh": {
        "name": "Tombaugh",
        "pitch": "Curious, precise, a little strange.",
        "note": "Named for Tombaugh Regio, Pluto's pale heart. Its primary is the only recommended "
                "primary that actually clears the 3:1 background-agnostic gate, which is why it leads "
                "here. Warm and distinctive in a category of blue dev-tools; keep the rose accent well "
                "away from error red in the ramp.",
        "terminal": {"primary": "#C97B84", "secondary": "#A87FA8", "muted": "#8E8E9E",
                     "success": "#6FA287", "warning": "#C9A45C", "error": "#C96A6A"},
        "on_dark": {"primary": "#D99AA3", "secondary": "#C39CC3", "muted": "#A9A9BC",
                    "success": "#8FC3A6", "warning": "#D9B978", "error": "#DA8A8A"},
        "on_light": {"primary": "#9E4A57", "secondary": "#7E4F7E", "muted": "#5F5F75",
                     "success": "#3F7A5C", "warning": "#8A6A2A", "error": "#A04343"},
    },
    "horizons": {
        "name": "New Horizons",
        "pitch": "Calm tools. Curious company.",
        "note": "Nitrogen-ice blue over charcoal, and already the shipped accent "
                "(pluto-tui/src/theme.rs: status: rgb(0x7FB4CA)), so adoption costs nothing. But its "
                "primary measures 2.17 on a light terminal and fails the 3:1 gate its own tier model "
                "sets — it needs the opt-in pluto-light theme, or it is not background-agnostic.",
        "terminal": {"primary": "#7FB4CA", "secondary": "#8E8E9E", "muted": "#8E8E9E",
                     "success": "#6FA287", "warning": "#C9A45C", "error": "#C96A6A"},
        "on_dark": {"primary": "#9CC3E0", "secondary": "#A9A9BC", "muted": "#A9A9BC",
                    "success": "#8FC3A6", "warning": "#D9B978", "error": "#DA8A8A"},
        "on_light": {"primary": "#3E6E96", "secondary": "#5F5F75", "muted": "#5F5F75",
                     "success": "#3F7A5C", "warning": "#8A6A2A", "error": "#A04343"},
    },
    "charon": {
        "name": "Charon",
        "pitch": "Small planet. Considered tools.",
        "note": "The conservative option: gray-violet chrome carrying one ochre signal. Least "
                "brandable, most legible, and its chrome ink is background-agnostic by construction. "
                "The fallback if New Horizons reads as just another blue CLI.",
        "terminal": {"primary": "#8E8E9E", "secondary": "#6B6B78", "muted": "#8E8E9E",
                     "success": "#6FA287", "warning": "#C9A45C", "error": "#C96A6A"},
        "on_dark": {"primary": "#A9A9BC", "secondary": "#C9C9D2", "muted": "#A9A9BC",
                    "success": "#8FC3A6", "warning": "#D9B978", "error": "#DA8A8A"},
        "on_light": {"primary": "#5F5F75", "secondary": "#3A3A46", "muted": "#5F5F75",
                     "success": "#3F7A5C", "warning": "#8A6A2A", "error": "#A04343"},
    },
    "acid": {
        "name": "Ink / Acid / Chalk",
        "pitch": "A little space to do big things.",
        "note": "The earlier preferred family, retained for comparison. Its acid green is the worst "
                "offender in the set: 14.5 on a dark terminal and 1.24 on a light one. It is a "
                "dark-terminal ink, not a background-agnostic one, and no relaxation of the gate "
                "rescues it.",
        "terminal": {"primary": "#D4ED82", "secondary": "#A9C7DF", "muted": "#ADB6AB",
                     "success": "#6FA287", "warning": "#C9A45C", "error": "#C96A6A"},
        "on_dark": {"primary": "#D4ED82", "secondary": "#A9C7DF", "muted": "#ADB6AB",
                    "success": "#8FC3A6", "warning": "#D9B978", "error": "#DA8A8A"},
        "on_light": {"primary": "#536C11", "secondary": "#365F80", "muted": "#60685D",
                     "success": "#3F7A5C", "warning": "#8A6A2A", "error": "#A04343"},
    },
}

# The surfaces we own, for the on_dark / on_light tiers.
BRAND_SURFACES = {"dark": "#101014", "light": "#FAFAFA"}

# Neutral host terminals. These are not ours — they stand in for whatever the
# user's terminal shows, and they are what tier 1 is measured against.
TERMINAL_BACKGROUNDS = {"dark": "#121212", "light": "#FAFAFA"}

# Body text is never branded: it inherits the terminal's own foreground. These
# simulate that inherited ink so the previews are not secretly painting it.
INHERITED_FOREGROUND = {"dark": "#C8CDD6", "light": "#3C3F46"}

# Chrome may sit at 3:1; anything on a surface we own owes the full 4.5:1.
CHROME_MINIMUM = 3.0
AA_MINIMUM = 4.5

ROLES = ("primary", "secondary", "muted", "success", "warning", "error")


def rgb(value):
    return tuple(int(value[index:index + 2], 16) for index in (1, 3, 5))


def relative_luminance(value):
    def channel(component):
        component /= 255
        return component / 12.92 if component <= 0.04045 else ((component + 0.055) / 1.055) ** 2.4
    red, green, blue = (channel(component) for component in rgb(value))
    return 0.2126 * red + 0.7152 * green + 0.0722 * blue


def contrast(foreground, background):
    lighter, darker = sorted((relative_luminance(foreground), relative_luminance(background)), reverse=True)
    return (lighter + 0.05) / (darker + 0.05)


def contrast_rows():
    """Tier 1 measured against both host terminals, with the gate applied.

    Two findings this keeps honest. No hex clears 4.5:1 on both terminals, so a
    foreground-only brand cannot carry its identity in one color. And relaxing
    the target to 3:1 for chrome does not rescue every role — the rows that
    still fail are the ones that need the opt-in pluto-dark / pluto-light
    themes rather than a promise that one value works everywhere.
    """
    rows = []
    for palette in PALETTES.values():
        for role in ROLES:
            value = palette["terminal"][role]
            rows.append((palette["name"], role, value,
                         contrast(value, TERMINAL_BACKGROUNDS["dark"]),
                         contrast(value, TERMINAL_BACKGROUNDS["light"])))
    return rows


def owned_surface_rows():
    """Tiers 2 and 3, each measured only against the surface it is for."""
    rows = []
    for palette in PALETTES.values():
        for tier, surface in (("on_dark", "dark"), ("on_light", "light")):
            for role in ROLES:
                value = palette[tier][role]
                rows.append((palette["name"], tier, role, value,
                             contrast(value, BRAND_SURFACES[surface])))
    return rows


def terminal_inks(palette, theme):
    """Tier 1 is background-agnostic: the same inks on a dark or light terminal.

    Only `paper` changes, and it is not ours — it is the terminal's own
    foreground, which the product inherits and never sets.
    """
    return {**palette["terminal"], "paper": INHERITED_FOREGROUND[theme]}

# --------------------------------------------------------------------------
# Marks
# --------------------------------------------------------------------------

# A row is a list of (text, role, bold) runs. Roles index the theme-adjusted
# ink map, so a mark never names a hex value.
Row = list


# Body sizes for Barycenter. A terminal cell is the ceiling on glyph size, so
# "bigger" is either a larger-drawn glyph in the same cell or a second row.
#
# The wide circles that look right in a font picker are East Asian Wide — ⭕
# U+2B55, 🔴 U+1F534 and ⚫ U+26AB all occupy two cells and silently shear every
# column offset in the header. U+2B24 ⬤ is the largest filled circle that stays
# single-cell; the quadrant and arc blocks below are single-cell too.
#
# Only Barycenter reads this; the other marks ignore it.
BODIES = {
    "glyph": "Original pair. ● U+25CF and ○ U+25CB, three cells.",
    "large": "Same three cells, largest single-cell glyphs: ⬤ U+2B24 and ◯ U+25EF.",
    "tall": "Two rows of quadrant and arc blocks — genuinely double height, not just heavier. "
            "Wide headers only; a one-row header falls back to `large`.",
}

BODY_ICONS = {"glyph": "●·○", "large": "⬤·◯", "tall": "▜▛·◟◞"}


@dataclass
class MarkContext:
    width: int
    theme: str
    fraction: float | None
    trailer: str
    bodies: str = "large"
    # "header" is write-once cement, "status" is the redrawn live tail. A
    # stateful mark is rendered on both, with different fractions.
    surface: str = "header"


def rule_with_body(width, fraction):
    """Split an ecliptic into (before, body, after).

    An unknown fraction parks the body at the far edge rather than inventing a
    reading: that is also where Pluto actually is, so the idle state is the
    lockup rather than a broken gauge.
    """
    span = max(width, 3)
    index = span - 1 if fraction is None else min(span - 1, max(0, round(fraction * (span - 1))))
    return "─" * index, "·", "─" * (span - 1 - index)


def render_ecliptic(context):
    body = max(context.width - 2, 8)
    before, dot, after = rule_with_body(body, context.fraction)
    if context.width >= WIDE_MIN:
        return [
            [("  pluto", "paper", True), ("     " + MODEL + " · " + PROVIDER, "muted", False)],
            [("  " + before, "muted", False), (dot, "primary", False), (after, "muted", False)],
            [("  session " + SESSION, "muted", False),
             (" " * max(1, body - 8 - len(SESSION) - len(context.trailer)), "muted", False),
             (context.trailer, "muted", False)],
        ]
    return [
        [("  pluto", "paper", True), ("  " + MODEL, "muted", False)],
        [("  " + before, "muted", False), (dot, "primary", False), (after, "muted", False)],
        [("  " + context.trailer, "muted", False)],
    ]


def render_barycenter(context):
    # `tall` degrades to the largest single-row pair, never to the small one.
    filled, hollow = ("●", "○") if context.bodies == "glyph" else ("⬤", "◯")
    pair = [(filled, "paper", False), ("·", "primary", False), (hollow, "paper", False)]

    if context.bodies == "tall" and context.width >= WIDE_MIN:
        # The disc is quadrant blocks with the outer corner dropped from each
        # cell; the companion is the four circular arcs. Both bodies span rows
        # one and two, and the wordmark baselines with the lower row so the
        # barycenter dot sits between them rather than under them.
        gutter = 17
        return [
            # "  ▟▙" + " " + "◜◝" is 7 columns; pad to the shared gutter of 17.
            [("  ▟▙", "paper", False), (" ", "paper", False), ("◜◝", "paper", False),
             (" " * (gutter - 7), "paper", False), ("model    ", "muted", False), (MODEL, "paper", False)],
            [("  ▜▛", "paper", False), ("·", "primary", False), ("◟◞", "paper", False),
             ("  pluto", "paper", True), ("   session  ", "muted", False), (SESSION, "paper", False)],
            [(" " * gutter, "paper", False), (PROVIDER + " · " + context.trailer, "muted", False)],
        ]

    if context.width >= WIDE_MIN:
        # "  " + three body cells + "  pluto" + "     " puts metadata at 17.
        gutter = 17
        return [
            [("  ", "paper", False), *pair, ("  pluto", "paper", True), ("     model    ", "muted", False), (MODEL, "paper", False)],
            [(" " * gutter, "paper", False), ("session  ", "muted", False), (SESSION, "paper", False)],
            [(" " * gutter, "paper", False), (PROVIDER + " · " + context.trailer, "muted", False)],
        ]

    # A one-row header cannot carry a two-row mark, so `tall` degrades to the
    # single-row pair rather than losing a body.
    return [
        [("  ", "paper", False), *pair, ("  pluto", "paper", True)],
        [("  " + MODEL, "paper", False)],
        [("  " + SESSION + " · " + context.trailer, "muted", False)],
    ]


def render_perihelion(context):
    crossing = [("──", "muted", False), ("╱", "secondary", False), ("·", "primary", False), ("──", "muted", False)]
    if context.width >= WIDE_MIN:
        # "  " + "──╱·──" + "  pluto" + "    " puts the metadata column at 19.
        gutter = 19
        return [
            [("  ", "paper", False), *crossing, ("  pluto", "paper", True), ("    model    ", "muted", False), (MODEL, "paper", False)],
            [(" " * gutter, "paper", False), ("session  ", "muted", False), (SESSION, "paper", False)],
            [(" " * gutter, "paper", False), (PROVIDER + " · " + context.trailer, "muted", False)],
        ]
    return [
        [("  ", "paper", False), *crossing, ("  pluto", "paper", True)],
        [("  " + MODEL, "paper", False)],
        [("  " + SESSION + " · " + context.trailer, "muted", False)],
    ]


def render_interpunct(context):
    separator = ("  ·  ", "primary", False)
    if context.width >= WIDE_MIN:
        return [
            [("  pluto", "paper", True), ("  ·  ", "primary", False), ("code", "muted", False)],
            [("  " + MODEL, "paper", False), separator, (PROVIDER.replace(" · ", "  ·  "), "muted", False)],
            [("  " + SESSION, "muted", False), separator, (context.trailer, "muted", False)],
        ]
    return [
        [("  pluto", "paper", True), ("  ·  ", "primary", False), ("code", "muted", False)],
        [("  " + MODEL, "paper", False)],
        [("  " + SESSION, "muted", False), separator, (context.trailer, "muted", False)],
    ]


# The wordmark studies share a metadata gutter: "  pluto" plus a five-space
# separator. Drift is excluded because it owns its whole row.
WORDMARK_GUTTER = 12


def wordmark(accented):
    """`pluto` with the named letter indices taking the accent role.

    The letterforms are never replaced, so the wordmark still reads as the word
    with color stripped — which is the state every NO_COLOR terminal is in.
    """
    return [(letter, "primary" if index in accented else "paper", True)
            for index, letter in enumerate("pluto")]


STATUS_TRACK = 12


def status_meter(mark, fraction):
    """The mark's live form, for the status region that is redrawn every frame.

    This is where a fill-driven mark has to live; the header cannot revise it.
    Marks that are not fill-driven leave the existing meter alone.
    """
    if mark.name == "Drift":
        index = STATUS_TRACK - 1 if fraction is None else min(
            STATUS_TRACK - 1, max(0, round(fraction * (STATUS_TRACK - 1))))
        return [("plut", "paper", True), ("─" * index, "muted", False),
                ("o", "primary", True), ("─" * (STATUS_TRACK - 1 - index), "muted", False)]
    if mark.name == "Ecliptic":
        before, dot, after = rule_with_body(STATUS_TRACK, fraction)
        return [("ctx ", "muted", False), (before, "muted", False),
                (dot, "primary", False), (after, "muted", False)]
    if mark.name == "Recede":
        far = "o" if fraction is None or fraction < 1 / 3 else "°" if fraction < 2 / 3 else "·"
        return [("ctx ", "muted", False), ("plut", "paper", True), (far, "primary", True)]
    return None


def render_drift(context):
    """The `o` is the context gauge, and the wordmark comes apart as it fills.

    A fresh session reads as the plain wordmark; a full one has the `o` at the
    far edge with the track stretched behind it.
    """
    track = max(context.width - 6, 6)
    index = track - 1 if context.fraction is None else min(track - 1, max(0, round(context.fraction * (track - 1))))
    orbit = [("plut", "paper", True), ("─" * index, "muted", False),
             ("o", "primary", True), ("─" * (track - 1 - index), "muted", False)]
    if context.width >= WIDE_MIN:
        # Two spaces of indent plus the nine-column "session  " label.
        tail = max(1, context.width - 11 - len(SESSION) - len(context.trailer))
        return [
            [("  ", "paper", False), *orbit],
            [("  model    ", "muted", False), (MODEL, "paper", False)],
            [("  session  ", "muted", False), (SESSION, "paper", False),
             (" " * tail, "muted", False), (context.trailer, "muted", False)],
        ]
    return [
        [("  ", "paper", False), *orbit],
        [("  " + MODEL, "paper", False)],
        [("  " + SESSION + " · " + context.trailer, "muted", False)],
    ]


def render_recede(context):
    """The `o` shrinks as it travels away: o, then °, then ·.

    An unknown fraction keeps the full `o` rather than picking a size it cannot
    justify.
    """
    if context.fraction is None:
        far = "o"
    else:
        far = "o" if context.fraction < 1 / 3 else "°" if context.fraction < 2 / 3 else "·"
    lockup = [("plut", "paper", True), (far, "primary", True)]
    return _wordmark_rows(context, lockup, len("  plut" + far))


def render_aphelion(context):
    """The `o` keeps its letterform, takes the accent, and gains its moon."""
    lockup = [*wordmark({4}), ("·", "secondary", False)]
    return _wordmark_rows(context, lockup, len("  pluto·"))


def render_bowls(context):
    """`p` and `o` are the two round letters, with the word between them as the distance."""
    return _wordmark_rows(context, wordmark({0, 4}), len("  pluto"))


def _wordmark_rows(context, lockup, lockup_width):
    pad = max(1, WORDMARK_GUTTER - lockup_width)
    if context.width >= WIDE_MIN:
        return [
            [("  ", "paper", False), *lockup, (" " * pad, "paper", False),
             ("model    ", "muted", False), (MODEL, "paper", False)],
            [(" " * WORDMARK_GUTTER, "paper", False), ("session  ", "muted", False), (SESSION, "paper", False)],
            [(" " * WORDMARK_GUTTER, "paper", False), (PROVIDER + " · " + context.trailer, "muted", False)],
        ]
    return [
        [("  ", "paper", False), *lockup],
        [("  " + MODEL, "paper", False)],
        [("  " + SESSION + " · " + context.trailer, "muted", False)],
    ]


@dataclass(frozen=True)
class Mark:
    name: str
    icon: str
    claim: str
    note: str
    risk: str
    fit: str
    render: Callable[[MarkContext], list]
    family: str = "mark"
    # The mark's own appearance changes with context fill, so a single static
    # preview understates it and the previews render a fill sweep as well.
    # `sweep_row` names the row carrying the moving element: sweeping a row that
    # also holds metadata would just repeat the metadata at every stop.
    stateful: bool = False
    sweep_row: int = 0


MARKS = {
    "ecliptic": Mark(
        name="Ecliptic",
        icon="────·",
        claim="The small one at the far edge, still on the line.",
        note="The mark is the header divider, and the body on it is the live context gauge. "
             "It costs no extra rows because the header already draws that rule, and no competitor "
             "can copy it, because their mark is decoration and this one is an instrument.",
        risk="Superseded by Drift. The gauge cannot live in the header at all — cement is written "
             "once and never revised — and on the header's write-once surface, at the zero fill that "
             "is true when it is written, the body sits at position zero and reads as a stray bullet: "
             "`·──────────`. Drift's degenerate case is the intact word instead. Ecliptic keeps the "
             "idea and loses the tie-break.",
        fit="Good in the status region, weak in the header — its zero-fill form is not a wordmark.",
        render=render_ecliptic,
        stateful=True,
        sweep_row=1,
    ),
    "barycenter": Mark(
        name="Barycenter",
        icon="●·○",
        claim="Two bodies, neither one the center.",
        note="Pluto and Charon are the only pair in the solar system orbiting a point outside both "
             "bodies. That is the human/agent relationship exactly. Three cells, typeable, and the "
             "accent falls on the single interior dot — the one element small enough to stay legible "
             "when a large colored field would not.",
        risk="At a glance it can still read as two eyes, i.e. as PLUTO with a nose. Never center it "
             "over a mouth glyph, and keep the two body weights unequal.",
        fit="Excellent — three cells, identical in a TUI, a README, and a favicon.",
        render=render_barycenter,
    ),
    "perihelion": Mark(
        name="Perihelion",
        icon="─╱·─",
        claim="The one that crosses the line it was not supposed to.",
        note="Pluto's orbit cuts inside Neptune's. A strong story for an agent that goes into your "
             "repository and changes things.",
        risk="Weakest execution of the four. The box-drawing set has no clean diagonal, and ╱ beside "
             "· renders inconsistently across terminal fonts. Ranked third for the glyphs, not the idea.",
        fit="Poor — depends on a diagonal the character set does not really have.",
        render=render_perihelion,
    ),
    "interpunct": Mark(
        name="Interpunct",
        icon="·",
        claim="Discipline instead of a drawing.",
        note="No mark at all. One glyph — the interpunct already threaded through the status line — "
             "promoted to the whole identity: separator, bullet, spinner, prompt, product family. "
             "The safest direction, and the one that composes with Ecliptic rather than competing.",
        risk="Least memorable. Alone it is not ownable; it earns its place as the connective tissue "
             "under a stronger mark.",
        fit="Excellent — but it is a system rule, not a signature.",
        render=render_interpunct,
    ),
    "drift": Mark(
        name="Drift",
        icon="plut──o",
        claim="The word comes apart as the context fills.",
        note="Ecliptic and the wordmark are the same object. The `o` of pluto is the body on the "
             "track and its position is context usage, so the live form belongs in the status region, "
             "which is redrawn every frame and already owns the context numbers. The header gets the "
             "same mark at zero fill — which is simply the intact word `pluto`, and is the truth at "
             "the instant cement is written. One mark, two surfaces, no contradiction.",
        risk="The wordmark is only intact at low context, so a screenshot of a nearly-full session "
             "shows `plut────o` in the status region. Whether that is a defect or the entire charm is "
             "the decision to make. The header form is unaffected: it is always the whole word.",
        fit="Excellent — degrades to the plain wordmark on the write-once surface, and drives the "
             "meter the status region already draws.",
        render=render_drift,
        stateful=True,
        family="wordmark",
    ),
    "recede": Mark(
        name="Recede",
        icon="plut°",
        claim="The o shrinks because it is far away.",
        note="Perspective inside a five-letter word: pluto, then plut°, then plut· as context fills, "
             "so the wordmark carries distance rather than drawing it. The moving element is a single "
             "cell rather than a track, which is why it gets no fill sweep — the three states above "
             "are the whole vocabulary.",
        risk="At high context the wordmark reads `plut·`, which looks like a rendering fault rather "
             "than a design. Weaker than Drift for the same idea, because a missing letter reads as "
             "breakage where a moved letter reads as motion.",
        fit="Good — one row, three cells of movement.",
        render=render_recede,
        family="wordmark",
    ),
    "aphelion": Mark(
        name="Aphelion",
        icon="pluto·",
        claim="The o was always the planet.",
        note="No new glyph at all: the o keeps its letterform, takes the accent, and gains a single "
             "companion dot. Strips to `o` alone for an app icon and survives NO_COLOR intact, "
             "because nothing but color was doing the work.",
        risk="The quietest study. Without color it is the bare word, so it needs the interpunct "
             "system underneath it to feel designed rather than undecided.",
        fit="Excellent — it is the word, so it fits wherever the word fits.",
        render=render_aphelion,
        family="wordmark",
    ),
    "bowls": Mark(
        name="Bowls",
        icon="pluto",
        claim="Two round letters at opposite ends, with the distance in between.",
        note="Barycenter discovered inside the letterforms: p and o are the only closed bowls in "
             "pluto, they sit at the two ends, and the three letters between them are the separation. "
             "The strongest of these for a website wordmark, where the letterforms can be drawn.",
        risk="Nearly invisible in a terminal, where p and o are whatever the user's font makes them "
             "and the only available emphasis is color — which the contrast table says is a per-theme "
             "role. It asks for custom lettering the terminal cannot supply.",
        fit="Poor in a terminal, strong in print.",
        render=render_bowls,
        family="wordmark",
    ),
}


# --------------------------------------------------------------------------
# ANSI rendering
# --------------------------------------------------------------------------

def terminal(mark, palette, width, colored, fixture=None, theme="dark", bodies="large"):
    inks = terminal_inks(palette, theme)

    def paint(text, role="paper", bold=False):
        if not colored:
            return text
        codes = ["1"] if bold else []
        codes.append("38;2;" + ";".join(map(str, rgb(inks[role]))))
        return f"\033[{';'.join(codes)}m{text}\033[0m"

    def line(text, role="paper"):
        for paragraph in text.split("\n"):
            # Carry a leading indent onto continuation rows; without it a
            # wrapped caption falls back to column zero and breaks the block.
            indent = " " * (len(paragraph) - len(paragraph.lstrip(" ")))
            for row in textwrap.wrap(paragraph, width, subsequent_indent=indent,
                                     replace_whitespace=False, drop_whitespace=False) or [""]:
                print(paint(row, role))

    if fixture:
        fraction, trailer = None, "ctx not recorded"
    else:
        used, total = DEMO_CONTEXT
        fraction, trailer = used / total, f"ctx {used / 1000:.1f}k/{total / 1000:.1f}k"

    # The header is cemented once, at session start, and never revised. A
    # fill-driven mark rendered there is showing the fill it was written with —
    # which is zero — not a live reading it has no way to update.
    header_fraction = 0.0 if mark.stateful and not fixture else fraction
    # The same constraint applies to the trailing slot: a context number in
    # write-once cement is stale the moment the next token arrives. The real
    # header spends that slot on the tip, which is static.
    header_trailer = TIP

    print()
    caption = f"{mark.name.upper()}  ·  {theme}  ·  {width} cols"
    if mark.name == "Barycenter":
        caption += f"  ·  {bodies}"
    line(caption, "muted")
    line(palette["name"], "muted")
    print()
    line("  header — cemented once, never revised", "muted")
    for row in mark.render(MarkContext(width, theme, header_fraction, header_trailer, bodies, "header")):
        print("".join(paint(text, role, bold) for text, role, bold in row))
    print()
    line("  " + mark.claim, "muted")
    print()
    if mark.stateful:
        # A single frame understates a mark whose whole argument is that it
        # moves, so sweep the fill and show the first row at each stop.
        line("  status region — live tail, redrawn every frame", "muted")
        for label, sweep in (("  0%", 0.0), (" 35%", 0.35), (" 70%", 0.70), ("100%", 1.0)):
            row = mark.render(MarkContext(width - 8, theme, sweep, trailer, bodies, "status"))[mark.sweep_row]
            print(paint(f"  {label}", "muted") + "".join(paint(text, role, bold) for text, role, bold in row))
        print()
    if fixture:
        line(f"Fixture: {fixture.source} / first turn", "muted")
        line("Model/session above are illustrative.", "muted")
        print()
        styles = {
            "prompt": ("YOU", "primary"),
            "reasoning_chunk": ("THINKING", "muted"),
            "text_chunk": ("PLUTO", "paper"),
            "tool_started": ("TOOL", "secondary"),
            "tool_result": ("RESULT", "muted"),
        }
        for kind, content in fixture.blocks:
            label, role = styles[kind]
            line(label, role)
            line(content, role)
            print()
    incoming = str(fixture.incoming) if fixture and fixture.incoming is not None else "—" if fixture else "12.4k"
    outgoing = str(fixture.outgoing) if fixture and fixture.outgoing is not None else "—" if fixture else "3.1k"
    print(paint("╭" + "─" * (width - 2) + "╮", "muted"))
    print(paint("│ ", "muted") + paint("❯", "primary") + " " * (width - 5) + paint(" │", "muted"))
    print(paint("╰" + "─" * (width - 2) + "╯", "muted"))
    # The status region is the live tail, redrawn every frame, and it already
    # owns the context numbers. A fill-driven mark lives HERE, not in the
    # header, which cannot revise what it cemented.
    left_plain = f"build  ↑{incoming} ↓{outgoing}"
    left = paint("build", "primary", True) + paint(f"  ↑{incoming} ↓{outgoing}")
    meter = status_meter(mark, fraction)
    if meter is not None:
        tail = " — (not recorded)" if fixture else " 48.2k/262.1k"
        right_plain = "".join(text for text, _, _ in meter) + tail
        right = "".join(paint(text, role, bold) for text, role, bold in meter) + paint(tail, "muted")
    elif fixture:
        right_plain = "ctx — (not recorded)"
        right = paint(right_plain, "muted")
    else:
        before, dot, after = rule_with_body(10, fraction)
        right_plain = "ctx " + before + dot + after + " 48.2k/262.1k"
        right = (paint("ctx ", "muted") + paint(before, "muted") + paint(dot, "primary")
                 + paint(after, "muted") + paint(" 48.2k", "paper") + paint("/262.1k", "muted"))
    gap = width - len(left_plain) - len(right_plain)
    if gap >= 2:
        print(left + " " * gap + right)
    else:
        print(left)
        print(right)
    print()


def ansi_to_html(text):
    """Reuse the ANSI renderer for the browser boards.

    Hand-written <pre> blocks in the board drifted from what the script printed;
    converting the real output means a board cannot claim a preview the terminal
    does not produce.
    """
    spans = []
    style = ""
    for part in re.split(r"(\x1b\[[0-9;]*m)", text):
        if part.startswith("\x1b["):
            codes = part[2:-1]
            style = "font-weight:700;" if codes.startswith("1;") else ""
            for red, green, blue in re.findall(r"38;2;(\d+);(\d+);(\d+)", codes):
                style += f"color:rgb({red},{green},{blue});"
        elif part:
            spans.append(f'<span style="{style}">{escape(part)}</span>')
    return "".join(spans)


def rendered(mark, palette, width, theme, fixture=None, bodies="large"):
    with contextlib.redirect_stdout(io.StringIO()) as output:
        terminal(mark, palette, width, True, fixture, theme, bodies)
    return ansi_to_html(output.getvalue())


def card(mark, palette, width, theme, fixture=None, bodies="large"):
    # The host terminal supplies these neutral backgrounds; PLUTO only inks text.
    background, foreground = ("#181818", "#EEEEEE") if theme == "dark" else ("#FAFAF7", "#202020")
    return (f'<article style="background:{background};color:{foreground}">'
            f'<pre>{rendered(mark, palette, width, theme, fixture, bodies)}</pre></article>')


# --------------------------------------------------------------------------
# Browser boards
# --------------------------------------------------------------------------

BOARD_WIDTHS = (120, 80, 56, 44)

BOARD_CSS = """
*{box-sizing:border-box}html{scroll-behavior:smooth}
body{margin:0;background:#e8e6e1;color:#191C1B;font:15px/1.6 Inter,ui-sans-serif,system-ui,-apple-system,sans-serif}
header,main,footer{max-width:1320px;margin:auto;padding:0 32px}
header{padding-top:64px;padding-bottom:24px}
h1{font-size:clamp(32px,5vw,64px);letter-spacing:-.06em;line-height:1.05;margin:16px 0}
header p{max-width:720px;color:#55525b}
header small{letter-spacing:.16em;font-size:11px;color:#6d6a72}
nav{display:flex;gap:10px;flex-wrap:wrap;margin-top:24px}
nav a{border:1px solid #b7b4bc;border-radius:30px;padding:9px 16px;text-decoration:none;color:inherit;font-size:13px}
section{margin:32px 0 64px;background:#F3F1E8;border-radius:20px;overflow:hidden;box-shadow:0 12px 40px #0000000c;scroll-margin-top:20px}
.direction{background:#191C1B;color:#ADB6AB;padding:22px 36px;display:flex;justify-content:space-between;gap:16px;flex-wrap:wrap;font:11px ui-monospace,SFMono-Regular,Consolas,monospace;letter-spacing:.1em}
.hero{background:#191C1B;color:#F3F1E8;padding:44px 36px 56px;display:grid;grid-template-columns:1fr 1.1fr;gap:40px;align-items:center}
.glyph{font:clamp(44px,7vw,92px)/1 ui-monospace,SFMono-Regular,Consolas,monospace;letter-spacing:-.02em;color:#D4ED82;white-space:nowrap}
.hero h2{font-size:clamp(28px,3.4vw,44px);letter-spacing:-.04em;line-height:1.1;margin:0 0 14px}
.hero p{margin:0;color:#ADB6AB}
.prose{padding:28px 36px;display:grid;grid-template-columns:1fr 1fr;gap:36px}
.prose h4{margin:0 0 6px;font:11px ui-monospace,monospace;letter-spacing:.12em;color:#6d6a72;text-transform:uppercase}
.prose p{margin:0;font-size:14px}
.widths{padding:0 24px 24px;display:grid;grid-template-columns:repeat(auto-fit,minmax(min(100%,420px),1fr));gap:16px}
article{border-radius:12px;padding:18px;overflow:auto;min-width:0}
pre{font:12px/1.6 ui-monospace,SFMono-Regular,Consolas,monospace;margin:0;tab-size:4}
table{border-collapse:collapse;width:100%;font-size:13px}
th,td{text-align:left;padding:8px 12px;border-bottom:1px solid #d8d5cb}
th{font:11px ui-monospace,monospace;letter-spacing:.08em;text-transform:uppercase;color:#6d6a72}
td.fail{color:#8d2f19;font-weight:700}
td.pass{color:#2f5d21;font-weight:700}
.tier{padding:0 36px 8px}.tier h4{margin:16px 0 8px;font:11px ui-monospace,monospace;letter-spacing:.12em;color:#6d6a72;text-transform:uppercase}
.swatches{display:grid;grid-template-columns:repeat(6,1fr);border-radius:8px;overflow:hidden}
.swatch{padding:20px 22px;min-height:104px;display:flex;flex-direction:column;justify-content:space-between;gap:14px;font-size:12px}
.swatch b{text-transform:uppercase;letter-spacing:.08em;font-size:10px}
footer{padding-bottom:56px;font-size:12px;color:#55525b}
@media(max-width:900px){.hero,.prose{grid-template-columns:1fr;gap:24px}.swatches{grid-template-columns:repeat(3,1fr)}
header,main,footer{padding:0 16px}header{padding-top:32px}.direction{padding:18px 20px}.hero,.prose{padding:28px 20px}.widths{padding:0 12px 12px}}
@media print{body{background:white}nav{display:none}section{break-inside:avoid;box-shadow:none}*{print-color-adjust:exact;-webkit-print-color-adjust:exact}}
"""


def contrast_table():
    """Tier 1 with the chrome gate applied, not a flat pass/fail against AA.

    A row that misses 3:1 is not "a bit low" — it is an ink that needs the
    opt-in theme, and saying so is the difference between a palette and a
    promise.
    """
    rows = []
    for name, role, value, dark, light in contrast_rows():
        floor = min(dark, light)
        if floor >= AA_MINIMUM:
            css, verdict = "pass", "AA both"
        elif floor >= CHROME_MINIMUM:
            css, verdict = "pass", "chrome ok"
        else:
            css, verdict = "fail", "needs opt-in theme"
        rows.append(f"<tr><td>{escape(name)}</td><td>{escape(role)}</td>"
                    f"<td><code>{value}</code></td><td>{dark:.2f}</td><td>{light:.2f}</td>"
                    f'<td class="{css}">{verdict}</td></tr>')
    return ('<table><thead><tr><th>Family</th><th>Role</th><th>Hex</th>'
            f'<th>on {TERMINAL_BACKGROUNDS["dark"]}</th><th>on {TERMINAL_BACKGROUNDS["light"]}</th>'
            '<th>Verdict</th></tr></thead><tbody>' + "".join(rows) + "</tbody></table>")


def swatch_grid(palette):
    """All three tiers for one family, each on the surface it is measured against."""
    blocks = []
    for tier, background, label in (
        ("terminal", TERMINAL_BACKGROUNDS["dark"], "tier 1 · terminal (bg-agnostic)"),
        ("on_dark", BRAND_SURFACES["dark"], "tier 2 · on dark"),
        ("on_light", BRAND_SURFACES["light"], "tier 3 · on light"),
    ):
        swatches = "".join(
            f'<div class="swatch" style="background:{background};color:{palette[tier][role]}">'
            f"<b>{role}</b><code>{palette[tier][role]}</code></div>"
            for role in ROLES
        )
        blocks.append(f'<div class="tier"><h4>{escape(label)}</h4>'
                      f'<div class="swatches">{swatches}</div></div>')
    return "".join(blocks)


def size_strip(mark, palette):
    """Barycenter only: the three body sizes side by side at one width.

    Body size is the open question on this mark and it cannot be settled from
    a code point chart — it has to be looked at in a real monospace font.
    """
    cards = "".join(
        f'<article style="background:#181818;color:#EEEEEE"><pre>'
        f'{rendered(mark, palette, 72, "dark", None, size)}</pre></article>'
        for size in BODIES
    )
    notes = "".join(f"<div><h4>{escape(size)} &nbsp;{escape(BODY_ICONS[size])}</h4>"
                    f"<p>{escape(note)}</p></div>" for size, note in BODIES.items())
    return (f'<div class="prose" style="grid-template-columns:repeat(3,1fr)">{notes}</div>'
            f'<div class="widths">{cards}</div>')


def browser_board(palette_key=None, bodies="large"):
    palette = PALETTES[palette_key or "acid"]
    sections = []
    for index, (key, mark) in enumerate(MARKS.items(), 1):
        widths = "".join(
            card(mark, palette, width, theme, None, bodies)
            for width in BOARD_WIDTHS
            for theme in ("dark", "light")
        )
        icon = BODY_ICONS[bodies] if key == "barycenter" else mark.icon
        sizes = size_strip(mark, palette) if key == "barycenter" else ""
        sections.append(f'''
<section id="{key}">
  <div class="direction"><span>{index:02d} / {escape(mark.name).upper()} / {mark.family.upper()}</span><span>{escape(mark.fit)}</span></div>
  <div class="hero">
    <div class="glyph">{escape(icon)}&nbsp;pluto</div>
    <div><h2>{escape(mark.claim)}</h2><p>{escape(mark.note)}</p></div>
  </div>
  <div class="prose">
    <div><h4>Risk</h4><p>{escape(mark.risk)}</p></div>
    <div><h4>Terminal fit</h4><p>{escape(mark.fit)}</p></div>
  </div>
  {sizes}
  <div class="widths">{widths}</div>
</section>''')

    palette_section = f'''
<section id="palette">
  <div class="direction"><span>{len(MARKS) + 1:02d} / COLOR</span><span>FOREGROUND ONLY</span></div>
  <div class="hero">
    <div class="glyph">#</div>
    <div><h2>Three tiers, because the terminal and the web have opposite freedoms.</h2>
    <p>PLUTO inherits the terminal background and inks foreground only, so no candidate hex clears
    4.5:1 on both a dark and a light terminal. Tier 1 is therefore gated at 3:1 — decorative chrome,
    never body copy, which always inherits the terminal's own foreground. Tiers 2 and 3 are for
    surfaces we own and owe the full 4.5:1 on their own background.</p>
    <p><b>Applied as a gate rather than a promise, it reorders the recommendation.</b> Half the tier-1
    inks miss 3:1 and need the opt-in <code>pluto-dark</code> / <code>pluto-light</code> themes.
    Tombaugh's primary is the only family primary that is genuinely background-agnostic; New Horizons'
    <code>#7FB4CA</code> measures 2.17 on a light terminal and does not qualify, despite being the
    accent already shipped.</p></div>
  </div>
  <div class="prose" style="grid-template-columns:1fr">{contrast_table()}</div>
  {swatch_grid(palette)}
  <div class="prose"><div><h4>{escape(palette["name"])}</h4><p>{escape(palette["note"])}</p></div>
  <div><h4>Pitch</h4><p>{escape(palette["pitch"])}</p></div></div>
</section>'''

    links = "".join(f'<a href="#{key}">{index:02d} {escape(mark.name)}</a>'
                    for index, (key, mark) in enumerate(MARKS.items(), 1))
    return f'''<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>PLUTO / Terminal-first marks</title><style>{BOARD_CSS}</style></head><body>
<header><small>NAMING &amp; IDENTITY EXPLORATION / 03</small>
<h1>Marks built from characters,<br>not pictures of a planet.</h1>
<p>The first round drew orbits that need eight rows to read. The session header has three rows above
56 columns and one below it, so every study here is judged at 120, 80, 56 and 44 columns, on a dark and a
light host terminal, rendered by the same code that prints to the terminal.</p>
<p><b>01&ndash;04 are marks</b> that sit beside the wordmark. <b>05&ndash;08 are wordmarks</b>, where the
<code>o</code> of <i>pluto</i> does the work of the mark and there is nothing beside the word at all. All
copy, model names and session ids are illustrative.</p>
<p><b>Two surfaces, opposite properties.</b> The session header is cemented into native scrollback exactly
once and never revised; the status region is the live tail, redrawn every frame, and already owns the
context numbers. So a mark whose position encodes context fill cannot live in the header &mdash; it would
freeze at the fill it was cemented with. Every preview below shows both: the header form at the zero fill
that is true when cement is written, and the status region sweeping 0&ndash;100%.</p>
<nav>{links}<a href="#palette">{len(MARKS) + 1:02d} Color</a></nav></header>
<main>{"".join(sections)}{palette_section}</main>
<footer>Concept studies, not a rename implementation. Name, domain and trademark availability have not been
checked — <code>pluto</code> is crowded, and Pluto.jl in particular is an adjacent developer tool. System fonts
keep this board self-contained; a final wordmark needs custom spacing and optical adjustment.</footer>
</body></html>'''


def fixture_board(fixture, width, palette_key=None, theme=None, mark_key=None, bodies="large"):
    """Use the same ANSI renderer for the browser and terminal previews."""
    palette = PALETTES[palette_key or "acid"]
    marks = [MARKS[mark_key]] if mark_key else list(MARKS.values())
    cards = [card(mark, palette, width, variant, fixture, bodies)
             for mark in marks
             for variant in ((theme,) if theme else ("dark", "light"))]
    return f'''<!doctype html><html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1"><title>PLUTO / Fixture preview</title>
<style>*{{box-sizing:border-box}}body{{margin:0;background:#F3F1E8;color:#191C1B;font:15px/1.6 system-ui,sans-serif}}
header,main{{max-width:1500px;margin:auto;padding:28px}}h1{{letter-spacing:-.04em}}header p{{max-width:820px}}
main{{display:grid;grid-template-columns:repeat(auto-fit,minmax(min(100%,640px),1fr));gap:20px;padding-top:0}}
article{{border-radius:16px;padding:20px;overflow:auto}}
pre{{font:12px/1.65 ui-monospace,SFMono-Regular,Consolas,monospace;margin:0;tab-size:4}}
</style></head><body><header><h1>PLUTO / A real fixture, four marks.</h1>
<p>{escape(fixture.source)} · {escape(palette["name"])} · dark and light host-terminal previews at {width} columns.
PLUTO emits foreground colors only; the neutral backgrounds below simulate the terminal, not a branded surface.
First completed turn. Static Python interpretation of recorded events; no tool commands are executed. Stream
chunks are joined, tool output is preserved, and usage comes from the fixture. Markdown source is shown
literally. Model, session and build mode are illustrative. Context usage is not recorded in this fixture, so
the Ecliptic body parks at the far edge and the label says so rather than showing a fabricated gauge.</p>
</header><main>{"".join(cards)}</main></body></html>'''


# --------------------------------------------------------------------------
# Entry point
# --------------------------------------------------------------------------

def print_contrast():
    dark_bg, light_bg = TERMINAL_BACKGROUNDS["dark"], TERMINAL_BACKGROUNDS["light"]
    print(f"TIER 1 — terminal chrome, background-agnostic (gate {CHROME_MINIMUM}:1 on both)\n")
    print(f"{'Palette':<20} {'Role':<10} {'Hex':<9} {dark_bg:>9} {light_bg:>9}  verdict")
    agnostic = []
    for name, role, value, dark, light in contrast_rows():
        if min(dark, light) >= AA_MINIMUM:
            verdict = "AA both"
        elif min(dark, light) >= CHROME_MINIMUM:
            verdict = "chrome ok"
            agnostic.append(f"{name} {role}")
        else:
            verdict = "needs opt-in theme"
        print(f"{name:<20} {role:<10} {value:<9} {dark:>9.2f} {light:>9.2f}  {verdict}")

    print(f"\nTIER 2/3 — surfaces we own (gate {AA_MINIMUM}:1 on that surface alone)\n")
    print(f"{'Palette':<20} {'Tier':<10} {'Role':<10} {'Hex':<9} {'ratio':>7}  verdict")
    failures = 0
    for name, tier, role, value, ratio in owned_surface_rows():
        ok = ratio >= AA_MINIMUM
        failures += not ok
        print(f"{name:<20} {tier:<10} {role:<10} {value:<9} {ratio:>7.2f}  {'AA' if ok else 'FAILS AA'}")

    print(f"\nNo hex clears {AA_MINIMUM}:1 on both host terminals, so tier 1 is the only place the "
          f"target may be relaxed.")
    print(f"Background-agnostic at {CHROME_MINIMUM}:1 — {len(agnostic)} of {len(contrast_rows())} "
          f"tier-1 inks:\n  " + "\n  ".join(agnostic))
    print(f"\nEvery other tier-1 ink needs the opt-in pluto-dark / pluto-light themes; it is not "
          f"background-agnostic however it is labelled.")
    print(f"Tier 2/3 AA failures: {failures}")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--mark", choices=MARKS, help="restrict previews to one mark")
    parser.add_argument("--palette", choices=PALETTES)
    parser.add_argument("--bodies", choices=BODIES, default="large",
                        help="Barycenter body size; `tall` needs a wide header (default: large)")
    parser.add_argument("--width", type=int)
    parser.add_argument("--theme", choices=("dark", "light"), help="terminal ink variant; defaults to dark in terminal, both in HTML")
    parser.add_argument("--color", choices=("auto", "always", "never"), default="auto")
    parser.add_argument("--contrast", action="store_true", help="print candidate inks against both host terminals and exit")
    parser.add_argument("--fixture", type=Path, nargs="?", const=DEFAULT_FIXTURE,
                        help="preview the first completed fixture turn (default: resize-reflow.jsonl)")
    parser.add_argument("--html", type=Path, help="write a browser brand board or fixture preview to this path")
    parser.add_argument("--force", action="store_true", help="overwrite an existing --html path")
    args = parser.parse_args()
    if args.contrast:
        print_contrast()
        return
    width = args.width if args.width is not None else 80 if args.html else shutil.get_terminal_size().columns
    if width < 32:
        parser.error("preview requires at least 32 columns")
    try:
        fixture = load_fixture(args.fixture) if args.fixture else None
    except (OSError, ValueError) as error:
        parser.error(str(error))
    if args.html:
        try:
            # Overwriting a checked-in board is deliberate, not incidental.
            with args.html.open("w" if args.force else "x", encoding="utf-8") as output:
                output.write(fixture_board(fixture, width, args.palette, args.theme, args.mark, args.bodies)
                             if fixture else browser_board(args.palette, args.bodies))
        except OSError as error:
            parser.error(str(error))
        print(f"Brand board: {args.html.resolve()}")
        return
    colored = args.color == "always" or (args.color == "auto" and os.isatty(1) and "NO_COLOR" not in os.environ)
    palette = PALETTES[args.palette or "acid"]
    for key, mark in MARKS.items():
        if args.mark is None or key == args.mark:
            terminal(mark, palette, width, colored, fixture, args.theme or "dark", args.bodies)


if __name__ == "__main__":
    main()
