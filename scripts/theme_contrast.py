#!/usr/bin/env python3
"""Bring every bundled theme's role colors to WCAG AA (4.5:1), reproducibly.

Hand-edited hex cannot be re-derived or defended later, so the corrected
palettes are generated. Run with `--check` to assert the shipped assets are what
this algorithm produces; run with `--write` to regenerate `pluto-tui/themes/*.json` and the
palettes embedded in `docs/pluto-theme-studio.html` and
`docs/pluto-statusline-studio.html`.

The Rust side has its own guards — `every_bundled_role_meets_wcag_aa` and the two
studio-match tests in `pluto-tui/src/theme.rs` — so a contrast regression fails
`cargo test` without needing Python. This script is how you *fix* one.

Method
------
1.  Use the intended terminal background from `pluto-tui/theme-backgrounds.json`.
    This metadata also generates both studio previews; it does not set the
    terminal emulator background or change the runtime theme format.
2.  For every role under 4.5:1, convert to OKLab and binary-search *lightness
    only*, holding `a`/`b` fixed, for the smallest change that clears the bar.
    Hue and chroma are preserved, so the palette stays recognizable.
3.  Separation pass. A naive lift collapses `reasoning` into `muted` in several
    themes (both pinned to the same 4.5:1 floor at similar hues). `muted` is the
    floor role and holds at 4.5:1; all other roles within OKLab dE < 0.08 of
    the final `muted` are re-lifted in 0.25 contrast-ratio steps until separated.
    This includes primary text, which must remain distinct from muted text.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
THEMES = ROOT / "pluto-tui" / "themes"
STUDIO = ROOT / "docs" / "pluto-theme-studio.html"
STATUSLINE_STUDIO = ROOT / "docs" / "pluto-statusline-studio.html"

# Match the build script's filename order so generated docs and the embedded
# registry expose new JSON assets consistently without a second slug list.
THEME_PATHS = sorted(THEMES.glob("*.json"), key=lambda path: path.name)
SLUGS = [path.stem for path in THEME_PATHS]

ROLES = [
    "foreground",
    "prompt",
    "assistant",
    "reasoning",
    "tool_call",
    "tool_result",
    "error",
    "status",
    "muted",
]

AA = 4.5
# Black on white; no pair of sRGB colors can exceed it.
MAX_CONTRAST = 21.0
BACKGROUNDS = json.loads((ROOT / "pluto-tui" / "theme-backgrounds.json").read_text())
FLOOR_ROLE = "muted"
MIN_SEPARATION = 0.08
SEPARATION_STEP = 0.25


# ---------------------------------------------------------------- color math


def parse_hex(value: str) -> tuple[float, float, float]:
    digits = value.lstrip("#")
    return tuple(int(digits[i : i + 2], 16) / 255.0 for i in (0, 2, 4))


def to_hex(rgb: tuple[float, float, float]) -> str:
    return "#" + "".join(f"{round(max(0.0, min(1.0, c)) * 255):02X}" for c in rgb)


def linearize(channel: float) -> float:
    return channel / 12.92 if channel <= 0.03928 else ((channel + 0.055) / 1.055) ** 2.4


def relative_luminance(rgb: tuple[float, float, float]) -> float:
    r, g, b = (linearize(c) for c in rgb)
    return 0.2126 * r + 0.7152 * g + 0.0722 * b


def contrast(a: str, b: str) -> float:
    first = relative_luminance(parse_hex(a))
    second = relative_luminance(parse_hex(b))
    lighter, darker = max(first, second), min(first, second)
    return (lighter + 0.05) / (darker + 0.05)


def srgb_to_linear(rgb):
    return tuple(linearize(c) for c in rgb)


def linear_to_srgb(rgb):
    return tuple(
        12.92 * c if c <= 0.0031308 else 1.055 * (max(c, 0.0) ** (1 / 2.4)) - 0.055
        for c in rgb
    )


def rgb_to_oklab(rgb: tuple[float, float, float]) -> tuple[float, float, float]:
    r, g, b = srgb_to_linear(rgb)
    l = 0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b
    m = 0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b
    s = 0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b
    l_, m_, s_ = (v ** (1 / 3) if v >= 0 else -((-v) ** (1 / 3)) for v in (l, m, s))
    return (
        0.2104542553 * l_ + 0.7936177850 * m_ - 0.0040720468 * s_,
        1.9779984951 * l_ - 2.4285922050 * m_ + 0.4505937099 * s_,
        0.0259040371 * l_ + 0.7827717662 * m_ - 0.8086757660 * s_,
    )


def oklab_to_rgb(lab: tuple[float, float, float]) -> tuple[float, float, float]:
    L, a, b = lab
    l_ = L + 0.3963377774 * a + 0.2158037573 * b
    m_ = L - 0.1055613458 * a - 0.0638541728 * b
    s_ = L - 0.0894841775 * a - 1.2914855480 * b
    l, m, s = (v**3 for v in (l_, m_, s_))
    return linear_to_srgb(
        (
            +4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
            -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
            -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s,
        )
    )


def oklab_distance(a: str, b: str) -> float:
    first, second = rgb_to_oklab(parse_hex(a)), rgb_to_oklab(parse_hex(b))
    return sum((x - y) ** 2 for x, y in zip(first, second)) ** 0.5


def with_lightness(lab: tuple[float, float, float], lightness: float) -> str:
    """Quantize to 8-bit sRGB. Out-of-gamut results clip, which is why every
    caller re-measures contrast on the returned hex rather than trusting L."""
    return to_hex(oklab_to_rgb((lightness, lab[1], lab[2])))


# ------------------------------------------------------------------ the lift


def lift(color: str, background: str, target: float) -> str:
    """Smallest lightness-only move that reaches `target` contrast, away from
    the background. Returns `color` unchanged if it already clears the bar."""
    if contrast(color, background) >= target:
        return color
    lab = rgb_to_oklab(parse_hex(color))
    toward_white = relative_luminance(parse_hex(background)) < relative_luminance(
        parse_hex("#808080")
    )
    low, high = (lab[0], 1.0) if toward_white else (0.0, lab[0])
    # 40 bisections resolves far below one 8-bit step; the quantized result is
    # then nudged in whole steps because rounding can drop back under target.
    for _ in range(40):
        mid = (low + high) / 2
        if contrast(with_lightness(lab, mid), background) >= target:
            if toward_white:
                high = mid
            else:
                low = mid
        elif toward_white:
            low = mid
        else:
            high = mid
    bound = high if toward_white else low
    for step in range(64):
        offset = step * 0.002 * (1 if toward_white else -1)
        candidate = with_lightness(lab, min(1.0, max(0.0, bound + offset)))
        if contrast(candidate, background) >= target:
            return candidate
    return "#FFFFFF" if toward_white else "#000000"


def correct(colors: dict[str, str], background: str) -> dict[str, str]:
    fixed = {role: lift(value, background, AA) for role, value in colors.items()}

    floor = fixed[FLOOR_ROLE]
    for role in list(fixed):
        if role == FLOOR_ROLE:
            continue
        # Always re-lift from the *original* color: lifting an already-lifted
        # value compounds 8-bit quantization error and drifts the hue.
        value = colors[role]
        # Targets walk a fixed 4.5 + k*0.25 grid rather than stepping from the
        # role's own contrast, so the result depends only on the palette and
        # not on how far above the floor the role happened to start.
        target = AA
        while oklab_distance(fixed[role], floor) < MIN_SEPARATION:
            target += SEPARATION_STEP
            if target > MAX_CONTRAST:
                # Pinned at the gamut boundary: no further lightness available.
                break
            fixed[role] = lift(value, background, target)
    return fixed


# ---------------------------------------------------------------- asset i/o


def asset_path(slug: str) -> Path:
    return THEMES / f"{slug}.json"


def load(slug: str) -> dict:
    return json.loads(asset_path(slug).read_text())


def serialize(palette: dict) -> str:
    return json.dumps(palette, separators=(",", ":"), ensure_ascii=True)


def corrected(slug: str) -> dict:
    palette = load(slug)
    palette["colors"] = correct(palette["colors"], BACKGROUNDS[palette["name"]])
    return palette


STUDIO_MARKER = "const PALETTE_JSON = String.raw`"


def studio_block(palettes: list[dict]) -> str:
    rows = ",\n".join(f"      {serialize(palette)}" for palette in palettes)
    return f"[\n{rows}\n    ]"


COLOR_DEFS_MARKER = "const COLOR_DEFS = ["


def color_defs_block() -> str:
    """The studio's editable rows: the terminal background, then every role.

    Generated from [`ROLES`] so a role cannot be given a palette entry without
    also getting a control to edit it — which is exactly what happened when
    `prompt` was added and this table was not.
    """
    rows = ['      ["terminal", "Terminal background", false]']
    rows += [f'      ["{role}", "{role_label(role)}", true]' for role in ROLES]
    return ",\n".join(rows)


def rewrite_studio(palettes: list[dict]) -> str:
    text = rewrite_backgrounds(STUDIO.read_text(), STUDIO)
    if text.count(STUDIO_MARKER) != 1:
        raise StudioDriftError(f"{STUDIO.name}: expected exactly one {STUDIO_MARKER!r}")
    start = text.index(STUDIO_MARKER) + len(STUDIO_MARKER)
    end = start + text[start:].index("`")
    text = text[:start] + studio_block(palettes) + text[end:]

    text = replace_js_array(text, "SEMANTIC_ROLES", ROLES, STUDIO)

    if text.count(COLOR_DEFS_MARKER) != 1:
        raise StudioDriftError(f"{STUDIO.name}: expected exactly one {COLOR_DEFS_MARKER!r}")
    start = text.index(COLOR_DEFS_MARKER) + len(COLOR_DEFS_MARKER)
    end = start + text[start:].index("\n    ];")
    return text[:start] + "\n" + color_defs_block() + text[end:]


class StudioDriftError(RuntimeError):
    """A studio doc no longer has the shape this generator writes into.

    Raised rather than returned: a rewriter that cannot find its target must
    not hand back the input unchanged. The statusline rewriter used to
    substitute role-by-role and skip any role whose key was absent, so adding a
    role left that studio silently missing it — the palettes still matched on
    every role it *did* know about, so nothing failed.
    """


def role_label(role: str) -> str:
    """`tool_call` -> `Tool call`. The studio's human-readable row label."""
    words = role.replace("_", " ")
    return words[:1].upper() + words[1:]


def rewrite_backgrounds(text: str, doc: Path) -> str:
    rendered = json.dumps(BACKGROUNDS, indent=2).replace("\n", "\n    ")
    replaced, count = re.subn(
        r"const TERMINAL_BACKGROUNDS = \{.*?\n    };",
        lambda _: f"const TERMINAL_BACKGROUNDS = {rendered};",
        text,
        flags=re.S,
    )
    if count != 1:
        raise StudioDriftError(f"{doc.name}: expected one TERMINAL_BACKGROUNDS map")
    return replaced


def replace_js_array(text: str, name: str, values: list[str], doc: Path) -> str:
    """Rewrite `const NAME = [...]` with `values`, as a one-line JS array."""
    pattern = re.compile(rf"(const {name} = )\[[^\]]*\](;)", re.S)
    rendered = ", ".join(f'"{value}"' for value in values)
    replaced, count = pattern.subn(rf"\g<1>[{rendered}]\g<2>", text)
    if count != 1:
        raise StudioDriftError(
            f"{doc.name}: expected exactly one `const {name} = [...]`, found {count}"
        )
    return replaced


def rewrite_statusline_studio(palettes: list[dict]) -> str:
    """Regenerate the statusline studio's slug-keyed palettes and slot list.

    The colors block is rebuilt from [`ROLES`] rather than patched key by key,
    so a role the doc has never seen is *inserted* instead of skipped. Every hex
    is the same width and the roles are written in one order, so the table stays
    aligned without hand-maintaining the columns.
    """
    text = rewrite_backgrounds(STATUSLINE_STUDIO.read_text(), STATUSLINE_STUDIO)
    colors = {slug: palette["colors"] for slug, palette in zip(SLUGS, palettes)}
    names = {slug: palette["name"] for slug, palette in zip(SLUGS, palettes)}
    width = max(len(name) for name in names.values())

    lines = []
    seen = set()
    for line in text.splitlines(keepends=True):
        match = re.match(r'(\s*)"([a-z0-9-]+)":\s*\{ name:', line)
        if match and match.group(2) in colors:
            indent, slug = match.group(1), match.group(2)
            seen.add(slug)
            quoted = f'"{names[slug]}",'
            body = ", ".join(f'{role}:"{colors[slug][role]}"' for role in ROLES)
            line = (
                f'{indent}"{slug}":{" " * (width - len(slug) + 2)}'
                f'{{ name: {quoted:<{width + 3}} colors: {{ {body} }} }},\n'
            )
        lines.append(line)

    missing = [slug for slug in SLUGS if slug not in seen]
    if missing:
        raise StudioDriftError(
            f"{STATUSLINE_STUDIO.name}: no palette row for " + ", ".join(missing)
        )
    return replace_js_array("".join(lines), "SLOTS", ROLES, STATUSLINE_STUDIO)


# -------------------------------------------------------------------- report


def report(palettes: list[dict]) -> int:
    failures = 0
    for palette in palettes:
        colors = palette["colors"]
        background = BACKGROUNDS[palette["name"]]
        for role in ROLES:
            ratio = contrast(colors[role], background)
            if ratio < AA:
                failures += 1
                print(f"FAIL {palette['name']:18} {role:12} {colors[role]} {ratio:.2f}")
    print(f"{len(palettes)} themes checked, {failures} role(s) below {AA}:1")
    return failures


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--write",
        action="store_true",
        help="rewrite pluto-tui/themes/*.json and the studio docs",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="exit non-zero if the shipped assets differ from the generated ones",
    )
    args = parser.parse_args()

    names = {load(slug)["name"] for slug in SLUGS}
    if names != BACKGROUNDS.keys():
        raise ValueError("background metadata must cover exactly the bundled theme names")
    for name, color in BACKGROUNDS.items():
        if not isinstance(color, str) or not re.fullmatch(r"#[0-9a-fA-F]{6}", color):
            raise ValueError(f"invalid reference background for {name}: {color!r}")
    generated = [corrected(slug) for slug in SLUGS]

    if args.check:
        drift = [slug for slug, palette in zip(SLUGS, generated) if load(slug) != palette]
        if drift:
            print("assets differ from generator output: " + ", ".join(drift))
            return 1
        for doc, rewrite in (
            (STUDIO, rewrite_studio),
            (STATUSLINE_STUDIO, rewrite_statusline_studio),
        ):
            if doc.read_text() != rewrite(generated):
                print(f"{doc.relative_to(ROOT)} palettes are stale")
                return 1
        return 1 if report(generated) else 0

    for slug, palette in zip(SLUGS, generated):
        before = load(slug)["colors"]
        background = BACKGROUNDS[palette["name"]]
        for role in ROLES:
            after = palette["colors"][role]
            if before[role] != after:
                print(
                    f"{palette['name']:18} {role:12} {before[role]} -> {after}  "
                    f"{contrast(after, background):.2f}"
                )

    if args.write:
        for slug, palette in zip(SLUGS, generated):
            asset_path(slug).write_text(serialize(palette) + "\n")
        STUDIO.write_text(rewrite_studio(generated))
        STATUSLINE_STUDIO.write_text(rewrite_statusline_studio(generated))

    return 1 if report(generated) else 0


if __name__ == "__main__":
    sys.exit(main())
