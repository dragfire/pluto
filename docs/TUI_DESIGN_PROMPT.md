# TUI Design Preview — Generation Prompt

Use this prompt in a fresh session to generate a polished HTML design preview for the Pluto TUI.

---

Create a single-file `tui_designs.html` that previews **8 terminal UI layouts** for a Rust CLI tool called **Pluto** (an agentic coding assistant). The file must be visually stunning — use JetBrains Mono for the terminal font and Inter for UI chrome.

**Context about Pluto:**
- It runs an LLM agent that can call tools (`read_file`, `write_file`, `edit_file`, `bash`)
- The agent emits events: `TextChunk`, `ToolStarted`, `ToolResult`, `TurnComplete`, `StreamUsage`, `Error`
- It will be built with `ratatui` + `crossterm` in Rust

**The 8 layouts to preview (simulate with HTML/CSS):**

1. **Minimal Split** — title bar + scrollable output + single-line input. Clean, no panels.

2. **Dashboard** — same as Minimal but with a right sidebar showing: live tool tracker (running/done/queued), token usage progress bars, session metadata. Tab bar at top for future multi-agent tabs.

3. **Conversation** — centered wide-margin chat with distinct role labels (You / Pluto / Tool) above each message block. Tool calls render as subtle bordered blocks. Footer input with keybind hints.

4. **Multi-Tab Worktree** — tab strip at top (each tab = one agent + one git worktree, with animated status indicator), full-width output, status strip at bottom showing tab index / model / token count / worktree path.

5. **Zen Mode** — completely distraction-free. No chrome, no borders, no sidebar. Full-width centered output on a pure dark canvas. Input bar is invisible until the user presses any key, at which point it fades in from the bottom. Status is shown only as a subtle single character in the top-right corner (`·` idle, `⠇` thinking, `✓` done). Designed for deep focus sessions.

6. **Split Pane** — horizontal split: left pane shows the file currently being edited by the agent (syntax-highlighted diff view of the last `write_file` call), right pane is the agent chat stream. A thin divider separates them. Swap sides with a keybind. Inspired by how Cursor/Zed show diffs alongside chat.

7. **Log / Dev Mode** — raw structured tracing output view. Every line is a log entry with a timestamp, log level badge (`DEBUG` / `INFO` / `WARN` / `ERROR`), target module (e.g. `pluto_engine::providers::openai`), and the message. A filter bar at the top lets users type to grep the log in real time. Designed for contributors debugging the engine internals.

8. **Compact / Dense** — ultra-high information density for small terminals (80×24). No decorative whitespace. Single-char status indicators. Abbreviated role prefixes (`U›`, `A›`, `T›`). Everything fits in the smallest possible footprint without losing meaning. Token counts shown inline. Built for tmux panes.

**Theming support (required):**
- Implement a theme switcher with at least 5 themes:
  1. **Midnight** (default) — deep dark navy/purple, accent `#7c6af7`
  2. **Catppuccin Mocha** — warm dark, pink/mauve accents
  3. **Tokyo Night** — deep blue-black, cyan/purple accents
  4. **Gruvbox Dark** — warm amber and orange on dark brown
  5. **Nord** — cool arctic blue-grey palette
- Theme switcher should be a pill button row at the top of the page
- Switching theme must update ALL 8 previews simultaneously via CSS custom properties
- Each theme must define: `--bg`, `--surface`, `--border`, `--text`, `--muted`, `--accent`, `--accent2`, `--success`, `--warn`, `--error`

**Layout selector:**
- Each design has a "Select" button
- Selecting one highlights it with a visible checkmark badge
- Only one can be selected at a time

**Polish requirements:**
- Animated blinking cursor in the input bar
- Animated spinning character on active tool calls (CSS animation)
- Pulsing dot on "Thinking" status indicators
- Terminal chrome (traffic light dots, title bar) on each preview
- Realistic mock content in each preview showing the agent fixing an auth bug
- The Zen Mode input fade-in must use a CSS opacity transition
- The Split Pane diff view must show green `+` and red `-` diff lines
- The Log View must show at least 3 different log levels with distinct badge colors
- Scrollbar styling, smooth hover transitions, premium shadows
- The page itself should look like a design tool, not a plain HTML file
