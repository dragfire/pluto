# TUI Design Iteration Prompt

Use this to iterate on `docs/tui_designs.html` in any capable coding agent session.

---

## Context

You are iterating on a **single HTML file** that previews 8 terminal UI layouts for a Rust CLI agent tool called **Pluto**. The file is at `docs/tui_designs.html` in the workspace.

Read the existing file first before making any changes.

## What the file currently has

- 8 TUI layout previews (A through H), each inside a simulated terminal chrome
- 5 live CSS themes switchable via pill buttons (Midnight, Catppuccin, Tokyo Night, Gruvbox, Nord)
- CSS animations: blinking cursor, pulsing status dots, spinning tool indicators
- A "Select" button per design that highlights the chosen layout
- All colours driven by CSS custom properties (`--accent`, `--bg`, etc.)

## Iteration tasks — pick any combination

### Visual polish
- [ ] Add a sticky floating "You selected: X" summary bar that appears after a design is chosen, anchored to the bottom of the viewport
- [ ] Add smooth scroll behaviour between sections when a "Select" button is clicked
- [ ] Add a subtle scanline overlay texture to each terminal frame (CSS `repeating-linear-gradient`)
- [ ] Make the terminal chrome glow faintly with the current theme's `--accent` colour on hover
- [ ] Add a thin animated gradient border that pulses around the currently selected design

### New theme
- [ ] Add a **Solarized Dark** theme: `--bg:#002b36`, `--surface:#073642`, `--border:#586e75`, `--text:#839496`, `--muted:#586e75`, `--accent:#268bd2`, `--accent2:#2aa198`, `--success:#859900`, `--warn:#b58900`, `--error:#dc322f`

### Content improvements
- [ ] In Design F (Split Pane), add line numbers to the diff view gutter and syntax-colour the Rust keywords (`fn`, `let`, `if`, `return`, `Ok`)
- [ ] In Design G (Log / Dev Mode), make the filter input actually filter the log lines client-side using JavaScript `input` event
- [ ] In Design B (Dashboard), animate the token usage bars filling up on page load with a CSS `@keyframes` width transition
- [ ] In Design E (Zen Mode), wire the actual CSS opacity transition on the input bar so it fades in when you hover over the terminal

### Layout option
- [ ] Add a **comparison mode toggle** button in the page header that shows all 8 designs in a 2-column grid at 60% scale for side-by-side comparison

## Constraints
- Keep it a **single self-contained HTML file** — no external JS libraries, no separate CSS files
- All theme variables must continue to drive every design simultaneously
- Do not break existing animations or the Select button behaviour
- Preserve the existing sticky header with theme switcher

## Output
Overwrite `docs/tui_designs.html` with the improved version. Then open it in the browser with `open docs/tui_designs.html`.
