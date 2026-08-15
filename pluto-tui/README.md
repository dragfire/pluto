# pluto-tui

An application-independent terminal UI framework. It is used by
[Pluto](../README.md), but it names no Pluto type and knows nothing about
agents, providers, or models.

That boundary is enforced, not merely intended:

```bash
rg -n '\b(Screen|CommandRegistry|cement_live_separator)\b' pluto-tui/src
```

must produce no matches, and the check runs in CI. Application coupling
otherwise compiles and passes rendering tests unnoticed.

## Pipeline

| Module | Role |
|---|---|
| `view.rs` | `ViewContext` line accumulator, `View`, `Behavior`, `FrameBuilder` |
| `render.rs` | `Span` / `RenderLine` / `Region` and SGR encoding |
| `frame.rs` | `FrameCompiler`: a logical frame becomes a `RenderFrame` |
| `driver.rs` | Repaint planning against the previous frame |
| `backend.rs` | The crossterm terminal writer |
| `term.rs` | `VirtualTerminal`, an in-process terminal for tests |
| `theme.rs` | `Theme`, `ThemeCatalog`, bundled palettes |
| `markdown.rs` | pulldown-cmark + syntect, behind the default-off `markdown` feature |
| `geometry.rs`, `text.rs`, `contract.rs` | Sizing, width and ANSI helpers, the `Key` and `Reducer` contracts |

`ARCHITECTURE.md` in this directory covers the parts that are easy to get
wrong: the cement/live split, the append-once scrollback watermark, the three
repaint strategies, and inline viewport geometry.

## Themes

Eight bundled palettes — Catppuccin, Gruvbox, Kanagawa, and Solarized, each in
light and dark. Tests assert that every color role meets WCAG AA contrast, so a
new palette fails the suite rather than shipping unreadable.

## Tests

```bash
cargo test -p pluto-tui --all-features --all-targets
```

Both flags are required. `--all-features` enables `markdown`, which is
default-off and whose tests do not otherwise compile. `--all-targets` builds
`examples/todo.rs` — an application built entirely on this crate, which is the
real proof that the framework does not depend on Pluto.

## License

MIT OR Apache-2.0, at your option. See the [workspace README](../README.md).
