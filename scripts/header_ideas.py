#!/usr/bin/env python3
"""Pluto header studies in the Ember palette; standard library only.

python3 scripts/header_ideas.py --width 80 --color always
python3 scripts/header_ideas.py --design 3 --width 44 --theme light
python3 scripts/header_ideas.py --glyphs ascii --state full
python3 scripts/header_ideas.py --html docs/pluto-header-ideas.html

Static design mockups, not the Rust renderer. Headers contain only static
metadata; the sample status area owns usage. ANSI output never sets backgrounds
or body text colors. The HTML export simulates a host terminal around the same
styled rows. Unicode studies assume a non-CJK terminal with single-cell symbols;
--glyphs ascii supplies portable alternatives. No external dependencies.
"""

import argparse
from dataclasses import dataclass
from html import escape
import os
from pathlib import Path
import shutil
import sys
import textwrap
import unicodedata


MODEL = "Ling 3.0 Flash"
PROVIDER = "OpenRouter / free"
DIRECTORY = "~/code/pluto"
WIDE_MIN = 68
# Ember: https://github.com/ember-theme/ember/blob/main/palette.json
# Light coral is deliberately darker than upstream #B84C30: that value only
# reaches 3.69:1 against Ember's ivory. #9F3E27 reaches 4.76:1.
THEMES = {
    "dark": {"accent": "#E08060", "muted": "#AAA9A6", "bg": "#1C1B19", "fg": "#D8D0C0"},
    "light": {"accent": "#9F3E27", "muted": "#5E5C56", "bg": "#E6DAC4", "fg": "#282418"},
}


@dataclass(frozen=True)
class Study:
    name: str
    description: str
    tradeoff: str


STUDIES = (
    Study("Solid", "A complete four-row PLUTO in coral. Dense strokes, open counters, and a compact metadata stack share one top alignment.", "The solid mark has a dense silhouette and more presence."),
    Study("Outline", "A lighter four-row PLUTO with a >_ prompt tucked inside the O. Rounded corners and open counters give the header a quieter feel.", "Approved design. The prompt sits within the existing O; box-drawing joins depend on terminal font and line spacing."),
    Study("Cut", "The solid wordmark with a small opening at the top and bottom of the O. The final letter keeps the same height and stroke weight as the rest.", "The cut is a detail within the word. If it reads as damage at your font size, the intact Solid version is stronger."),
)

# Each bitmap uses eight pixel rows, packed into four terminal rows. All glyphs
# share a six-pixel width and a two-pixel main stroke. No background paint is
# needed: half blocks encode both the top and bottom pixels in foreground ink.
SOLID = {
    "P": ("111110", "111111", "110011", "110011", "111110", "110000", "110000", "110000"),
    "L": ("110000", "110000", "110000", "110000", "110000", "110000", "111111", "111111"),
    "U": ("110011", "110011", "110011", "110011", "110011", "110011", "111111", "011110"),
    "T": ("111111", "111111", "001100", "001100", "001100", "001100", "001100", "001100"),
    "O": ("011110", "111111", "110011", "110011", "110011", "110011", "111111", "011110"),
}
OUTLINE = {
    "P": ("╭────╮", "│    │", "├────╯", "╵     "),
    "L": ("╷     ", "│     ", "│     ", "╰─────"),
    "U": ("╷    ╷", "│    │", "│    │", "╰────╯"),
    "T": ("──┬───", "  │   ", "  │   ", "  ╵   "),
    "O": ("╭────╮", "│    │", "│    │", "╰────╯"),
}
ASCII = {
    "P": (" ____ ", "|    |", "|____|", "|     "),
    "L": ("|     ", "|     ", "|     ", "|_____"),
    "U": ("|    |", "|    |", "|    |", "|____|"),
    "T": ("______", "  |   ", "  |   ", "  |   "),
    "O": (" ____ ", "|    |", "|    |", "|____|"),
}


@dataclass(frozen=True)
class Span:
    text: str
    role: str = "text"
    bold: bool = False


def cells(value):
    return sum(0 if unicodedata.combining(c) else 2 if unicodedata.east_asian_width(c) in "WF" else 1 for c in value)


def row_width(row):
    return sum(cells(span.text) for span in row)


def large_wordmark(number, ascii_only):
    if ascii_only:
        letters = ASCII
    elif number == 2:
        letters = OUTLINE
    else:
        letters = {}
        for letter, pixels in SOLID.items():
            if letter == "O" and number == 3:
                # Open a one-pixel channel through the two-pixel top/bottom
                # strokes; side strokes and the letter's outer dimensions stay.
                pixels = tuple(row[:3] + "0" + row[4:] if y in (0, 1, 6, 7) else row
                               for y, row in enumerate(pixels))
            letters[letter] = tuple(
                "".join({"00": " ", "10": "▀", "01": "▄", "11": "█"}[top + bottom]
                        for top, bottom in zip(pixels[y], pixels[y + 1]))
                for y in range(0, 8, 2)
            )
    if number == 2:
        # Keep the shared ASCII alphabet intact for the other studies.
        top, upper, lower, bottom = letters["O"]
        letters = {**letters, "O": (top, upper[0] + " >_ " + upper[-1], lower, bottom)}
    return [[Span("  ".join(letters[letter][row] for letter in "PLUTO"), "accent")]
            for row in range(4)]


def header(number, width, ascii_only):
    indent = [Span("  ")]
    if width >= WIDE_MIN:
        logo = large_wordmark(number, ascii_only)
        details = [[Span(MODEL, bold=True)], [Span(PROVIDER, "muted")],
                   [Span(DIRECTORY)], [Span("/ for commands", "muted")]]
        return [indent + left + [Span("    ")] + right for left, right in zip(logo, details)]
    # A narrow header has its own hierarchy: name first, then the actual working
    # context. The large logo is never squeezed or partially truncated.
    rows = [indent + [Span("PLUTO", "accent", True), Span("  " + MODEL, bold=True)]]
    context = DIRECTORY + " / " + PROVIDER
    for line in textwrap.wrap(context, width - 4, break_on_hyphens=False):
        rows.append(indent + [Span(line, "muted")])
    rows.append(indent + [Span("/ for commands", "muted")])
    return rows


def render(number, width, state, ascii_only, view="welcome"):
    rows = header(number, width, ascii_only)
    indent = [Span("  ")]
    inner = width - 4
    rows.extend([[], []])
    if view == "session":
        prompt = "Inspect the parser and fix the boundary condition."
        for index, part in enumerate(textwrap.wrap(prompt, inner - 2)):
            rows.append(indent + [Span("> " if index == 0 else "  ", "accent", True), Span(part)])
        rows.append([])
        for part in textwrap.wrap("The scan skipped the last item. Updated the loop bound; parser tests pass.", inner):
            rows.append(indent + [Span(part)])
        rows.extend([[], []])
    rule = "-" if ascii_only else "─"
    rows.append(indent + [Span(rule * inner, "muted")])
    rows.append(indent + [Span("> ", "accent", True), Span("What are we building?", "muted")])
    rows.append(indent + [Span(rule * inner, "muted")])
    # Usage exists only in the sample working session. The welcome view has no
    # fictional activity to summarize, so it offers a single practical hint.
    if view == "welcome":
        rows.append(indent + [Span("Type a task to begin", "muted")])
    else:
        used, incoming, outgoing, percent = {
            "idle": ("0", "0", "0", "0%"),
            "busy": ("48.2k", "12.4k", "3.1k", "18%"),
            "full": ("239.8k", "181k", "58.8k", "91%"),
        }[state]
        left = [Span("build", bold=True), Span(f"  in {incoming} out {outgoing}", "muted")]
        right = [Span(f"ctx {used}/262.1k  {percent}", "muted")]
        gap = inner - row_width(left) - row_width(right)
        if gap >= 2:
            rows.append(indent + left + [Span(" " * gap)] + right)
        else:
            rows.extend([indent + left, indent + right])
    for row in rows:
        if row_width(row) > width:
            raise ValueError(f"design {number} exceeds {width} columns: {''.join(s.text for s in row)}")
    return rows


def ansi(rows, theme, colored):
    lines = []
    for row in rows:
        parts = []
        for span in row:
            codes = ["1"] if span.bold else []
            if span.role != "text":
                value = THEMES[theme][span.role].lstrip("#")
                codes.append("38;2;" + ";".join(str(int(value[i:i + 2], 16)) for i in (0, 2, 4)))
            parts.append(f"\033[{';'.join(codes)}m{span.text}\033[0m" if colored and codes else span.text)
        lines.append("".join(parts))
    return "\n".join(lines)


def html_rows(rows):
    return "\n".join("".join(
        f'<span class="{span.role}{" bold" if span.bold else ""}">{escape(span.text)}</span>'
        for span in row
    ) for row in rows)


def board(designs, widths, state, ascii_only, initial_theme, initial_view="welcome"):
    cards = []
    for number in designs:
        study = STUDIES[number - 1]
        previews = []
        for width in widths:
            for view in ("welcome", "session"):
                rows = render(number, width, state, ascii_only, view)
                hidden = width != widths[0] or view != initial_view
                previews.append(f'<pre data-width="{width}" data-view="{view}"{(" hidden" if hidden else "")}>{html_rows(rows)}</pre>')
        cards.append(f'<article><div class="caption"><span>{number:02d}</span><h2>{escape(study.name)}</h2></div>'
                     f'<p>{escape(study.description)}</p><div class="host">{"".join(previews)}</div>'
                     f'<p class="tradeoff">{escape(study.tradeoff)}</p></article>')
    buttons = "".join(f'<button data-width-choice="{width}" aria-pressed="{str(index == 0).lower()}">{width} cols</button>' for index, width in enumerate(widths))
    css_themes = "\n".join(
        f'body[data-theme="{name}"] {{' + ";".join(f'--{key}:{value}' for key, value in values.items()) + "}"
        for name, values in THEMES.items()
    )
    return '''<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>Pluto / Ember header studies</title><style>
*{box-sizing:border-box}body{margin:0;background:#f3eee4;color:#282418;font-family:Arial,Helvetica,sans-serif}
main{max-width:1460px;margin:auto;padding:48px 32px}.eyebrow,.caption>span,button,.small{font:12px/1.5 ui-monospace,SFMono-Regular,Consolas,monospace}
.eyebrow{letter-spacing:.12em;text-transform:uppercase}h1{font-size:clamp(36px,5vw,68px);line-height:1;letter-spacing:-.055em;margin:20px 0}header p{max-width:750px;line-height:1.6}
.controls{display:flex;flex-wrap:wrap;gap:18px;margin:28px 0}.group{display:flex;flex-wrap:wrap;gap:6px}button{padding:9px 12px;border:1px solid #aaa298;background:transparent;border-radius:4px;cursor:pointer;color:#282418}button[aria-pressed="true"]{color:#f7f3eb;background:#282418}button:focus-visible{outline:3px solid #9f3e27;outline-offset:3px}
.grid{display:grid;grid-template-columns:1fr;gap:28px;max-width:1080px;margin:auto}article{min-width:0;border:1px solid #d0c8ba;background:#faf7f0;padding:22px}.caption{display:flex;align-items:baseline;gap:14px}.caption>span{color:#9f3e27}h2{font-size:24px;letter-spacing:-.035em;margin:0}article p{font-size:14px;line-height:1.6;margin:14px 0;max-width:850px}.host{background:var(--bg);color:var(--fg);overflow:auto;border-radius:3px;padding:32px 20px;font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;font-size:16px;width:calc(var(--columns)*1ch + 40px);max-width:100%}pre{font:16px/1 ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;margin:0;white-space:pre;min-width:max-content}.accent{color:var(--accent)}.muted{color:var(--muted)}.bold{font-weight:700}body[data-color="mono"] .accent,body[data-color="mono"] .muted{color:inherit}[hidden]{display:none!important}article .tradeoff{font-size:12px;color:#625c52;min-height:0;margin-bottom:0}footer{margin-top:28px;border-top:1px solid #c7bfb0;padding-top:18px;font-size:13px;line-height:1.6}a{color:#9f3e27}.swatch{display:inline-block;width:12px;height:12px;margin-right:6px;vertical-align:-1px}.legend{display:flex;flex-wrap:wrap;gap:20px}@media(max-width:850px){main{padding:28px 16px}.grid{grid-template-columns:1fr}article p{min-height:0}article{padding:16px}}@media print{.controls{display:none}article{break-inside:avoid}.grid{display:block}article{margin-bottom:20px}*{print-color-adjust:exact;-webkit-print-color-adjust:exact}}
''' + css_themes + f'''</style></head><body data-theme="{initial_theme}" data-color="color" data-view="{initial_view}" data-width="{widths[0]}" style="--columns:{widths[0]}"><main>
<header><div class="eyebrow">Pluto / Ember / whole-word studies</div><h1>Five letters.<br>One clear shape.</h1><p>Three complete four-row wordmarks, paired with the same compact model and directory stack. Coral carries the whole name. Below {WIDE_MIN} columns, a separately composed text header preserves the name and working context.</p><p class="small">Informed by the <a href="cli-header-references.html">CLI reference review</a>. These are design previews, not captures of the application.</p>
<div class="legend small"><span><i class="swatch" style="background:#e08060"></i>Coral #E08060</span><span><i class="swatch" style="background:#1c1b19"></i>Graphite #1C1B19</span><span><i class="swatch" style="background:#d8d0c0"></i>Ivory #D8D0C0</span><span><i class="swatch" style="background:#9f3e27"></i>Light coral #9F3E27</span></div></header>
<div class="controls"><div class="group" role="group" aria-label="Preview width">{buttons}</div>
<div class="group" role="group" aria-label="Host theme"><button data-theme-choice="dark" aria-pressed="{str(initial_theme == 'dark').lower()}">Dark host</button><button data-theme-choice="light" aria-pressed="{str(initial_theme == 'light').lower()}">Light host</button></div>
<div class="group" role="group" aria-label="Preview color"><button data-color-choice="color" aria-pressed="true">Ember</button><button data-color-choice="mono" aria-pressed="false">No color</button></div>
<div class="group" role="group" aria-label="Preview view"><button data-view-choice="welcome" aria-pressed="{str(initial_view == 'welcome').lower()}">Welcome</button><button data-view-choice="session" aria-pressed="{str(initial_view == 'session').lower()}">Sample turn</button></div></div>
<div class="grid">{''.join(cards)}</div>
<footer><strong>Approved design: 02 Outline.</strong> A terminal prompt sits inside the O, keeping the four-row proportions. Solid and Cut remain available for comparison. All three share the same compact fallback. ASCII mode preserves Outline’s prompt in a common four-row line construction.<br>
Generated by <code>scripts/header_ideas.py</code>. Glyph mode: {'ASCII' if ascii_only else 'Unicode (single-cell, non-CJK fonts)'}. Sample usage: {state}. All conversation and usage data are illustrative. This is a design renderer, not a capture of the application. Header metadata is static; usage belongs below the composer. Terminal output inherits the host background and body foreground.<br>
Palette: <a href="https://embertheme.com/">Ember by Hossam Saraya</a>. Light coral is adjusted from upstream #B84C30 to #9F3E27 for small text on ivory. No external assets are loaded.</footer></main>
<script>
for(const kind of ['width','theme','color','view']) {{
 const buttons=[...document.querySelectorAll(`[data-${{kind}}-choice]`)];
 for(const button of buttons) button.addEventListener('click',()=>{{
  const value=button.dataset[kind+'Choice'];
  for(const other of buttons) other.setAttribute('aria-pressed',String(other===button));
  document.body.dataset[kind]=value;
  if(kind==='width') document.body.style.setProperty('--columns',value);
  if(kind==='width'||kind==='view') {{
   for(const preview of document.querySelectorAll('pre[data-width]')) {{
    preview.hidden=preview.dataset.width!==document.body.dataset.width||preview.dataset.view!==document.body.dataset.view;
   }}
  }}
 }});
}}
</script></body></html>
'''


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--design", type=int, choices=range(1, len(STUDIES) + 1), help="one study; default: all three")
    parser.add_argument("--width", type=int, help="minimum 32; HTML default offers 80/68/56/44/32/120")
    parser.add_argument("--theme", choices=THEMES, default="dark")
    parser.add_argument("--state", choices=("idle", "busy", "full"), default="busy", help="illustrative usage below the composer")
    parser.add_argument("--view", choices=("welcome", "session"), default="welcome", help="welcome header or sample conversation")
    parser.add_argument("--glyphs", choices=("unicode", "ascii"), default="unicode")
    parser.add_argument("--color", choices=("auto", "always", "never"), default="auto", help="ANSI output only; HTML has its own color toggle")
    parser.add_argument("--html", type=Path, help="write an offline comparison board")
    parser.add_argument("--force", action="store_true", help="replace an existing HTML board")
    args = parser.parse_args()
    width = args.width if args.width is not None else max(32, shutil.get_terminal_size().columns)
    if width < 32:
        parser.error("preview requires at least 32 columns")
    designs = [args.design] if args.design else range(1, len(STUDIES) + 1)
    ascii_only = args.glyphs == "ascii"
    try:
        if args.html:
            widths = [args.width] if args.width else [80, 68, 56, 44, 32, 120]
            result = board(designs, widths, args.state, ascii_only, args.theme, args.view)
            with args.html.open("w" if args.force else "x", encoding="utf-8") as target:
                target.write(result)
            print(f"Wrote {args.html}")
        else:
            colored = args.color == "always" or (args.color == "auto" and sys.stdout.isatty() and "NO_COLOR" not in os.environ)
            for number in designs:
                print()
                print("\n".join(textwrap.wrap(f"{number:02d} / {STUDIES[number - 1].name} / {width} cols / Ember {args.theme}", width)))
                print()
                print(ansi(render(number, width, args.state, ascii_only, args.view), args.theme, colored))
    except (OSError, ValueError) as error:
        parser.exit(1, f"header preview: {error}\n")


if __name__ == "__main__":
    main()
