//! Test-only shared machinery for the UI invariants and the differential
//! oracle. Everything here is `#[cfg(test)]`, so it never ships.

use std::io::Result;

use proptest::prelude::*;
use pluto_engine::agent::{AgentEvent, ToolStatus};

use crate::ui::model::Screen;
use crate::ui::term::{TermOp, TermSink, VirtualTerminal};

/// A random mutation applied to the screen.
#[derive(Debug, Clone)]
pub enum Step {
    Push(char),
    Pop,
    Submit,
    Text(String),
    Reason(String),
    ToolOk,
    ToolErr,
    TurnComplete,
    Usage(u32, u32),
    Error(String),
    Tick,
    /// Expand the most recent truncated tool output (`expand_latest_tool`).
    Expand,
    /// Move the slash-command palette selection up/down (no-op when closed).
    PaletteUp,
    PaletteDown,
}

pub fn step_strategy() -> impl Strategy<Value = Step> {
    // `/` is in the pushable set so `Push('/')` opens the palette naturally and
    // the existing live-region invariants (b)/(d) eat it — no dedicated
    // palette-open step is needed (docs/UI_SLASH_PALETTE_PLAN.md).
    let wide = prop_oneof![
        Just('界'),
        Just('a'),
        Just('汉'),
        Just(' '),
        Just('x'),
        Just('/')
    ];
    prop_oneof![
        wide.prop_map(Step::Push).boxed(),
        Just(Step::Pop).boxed(),
        Just(Step::Submit).boxed(),
        proptest::string::string_regex("[a-z]{0,12}")
            .unwrap()
            .prop_map(Step::Text)
            .boxed(),
        proptest::string::string_regex("[a-z]{0,12}")
            .unwrap()
            .prop_map(Step::Reason)
            .boxed(),
        Just(Step::ToolOk).boxed(),
        Just(Step::ToolErr).boxed(),
        Just(Step::TurnComplete).boxed(),
        (0u32..500, 0u32..500)
            .prop_map(|(i, o)| Step::Usage(i, o))
            .boxed(),
        Just(Step::Error("boom".to_string())).boxed(),
        Just(Step::Tick).boxed(),
        Just(Step::Expand).boxed(),
        Just(Step::PaletteUp).boxed(),
        Just(Step::PaletteDown).boxed(),
    ]
}

pub fn apply(screen: &mut Screen, step: &Step) {
    match step {
        Step::Push(c) => screen.push_char(*c),
        Step::Pop => screen.pop_char(),
        Step::Submit => {
            screen.submit_input();
        }
        Step::Text(t) => screen.on_event(AgentEvent::TextChunk(t.clone())),
        Step::Reason(t) => screen.on_event(AgentEvent::ReasoningChunk(t.clone())),
        Step::ToolOk => {
            screen.on_event(AgentEvent::ToolStarted {
                id: "t".into(),
                name: "bash".into(),
                args: "ls".into(),
            });
            screen.on_event(AgentEvent::ToolResult {
                id: "t".into(),
                name: "bash".into(),
                output: "file1\nfile2".into(),
                status: ToolStatus::Ok,
            });
        }
        Step::ToolErr => {
            screen.on_event(AgentEvent::ToolStarted {
                id: "t".into(),
                name: "bash".into(),
                args: "ls".into(),
            });
            screen.on_event(AgentEvent::ToolResult {
                id: "t".into(),
                name: "bash".into(),
                output: "boom".into(),
                status: ToolStatus::Err,
            });
        }
        Step::TurnComplete => screen.on_event(AgentEvent::TurnComplete),
        Step::Usage(i, o) => screen.on_event(AgentEvent::StreamUsage {
            input_tokens: *i,
            output_tokens: *o,
        }),
        Step::Error(e) => screen.on_event(AgentEvent::Error(e.clone())),
        Step::Tick => screen.tick(),
        Step::Expand => {
            screen.expand_latest_tool();
        }
        Step::PaletteUp => screen.palette_up(),
        Step::PaletteDown => screen.palette_down(),
    }
}

/// Serialize a `TermOp` stream to the raw ANSI byte sequence a real terminal
/// would receive. This is the *other side* of the differential oracle: the
/// same bytes drive both `VirtualTerminal` and `vt100`.
///
/// Encoding rules verified against the crossterm 0.29 source (`cursor.rs`,
/// `terminal.rs`):
/// - `MoveToColumn(c)` is **0-based** in crossterm and emits `ESC[{c+1}G`
///   (raw ANSI `CHA` is 1-based — this off-by-one is exactly what the oracle
///   exists to catch).
/// - `MoveUp(n)` → `ESC[{n}A`.
/// - `HideCursor` → `ESC[?25l`, `ShowCursor` → `ESC[?25h`.
/// - `ClearFromCursorDown` → `ESC[J`.
/// - `ClearLine` → `ESC[2K` (erase entire line).
/// - `Newline` → `ESC[1E` (cursor next line, matches `MoveToNextLine(1)`).
/// - `Write(s)` → raw bytes.
pub fn ops_to_ansi(ops: &[TermOp]) -> Vec<u8> {
    let mut out = Vec::new();
    for op in ops {
        match op {
            TermOp::BeginSynchronizedUpdate => out.extend_from_slice(b"\x1b[?2026h"),
            TermOp::EndSynchronizedUpdate => out.extend_from_slice(b"\x1b[?2026l"),
            TermOp::HideCursor => out.extend_from_slice(b"\x1b[?25l"),
            TermOp::ShowCursor => out.extend_from_slice(b"\x1b[?25h"),
            TermOp::MoveTo { column, row } => {
                out.extend_from_slice(format!("\x1b[{};{}H", row + 1, column + 1).as_bytes())
            }
            TermOp::MoveUp(rows) => out.extend_from_slice(format!("\x1b[{rows}A").as_bytes()),
            TermOp::MoveToColumn(col) => {
                out.extend_from_slice(format!("\x1b[{}G", col + 1).as_bytes())
            }
            TermOp::ClearFromCursorDown => out.extend_from_slice(b"\x1b[J"),
            TermOp::ClearLine => out.extend_from_slice(b"\x1b[2K"),
            TermOp::SetScrollRegion { top, bottom } => {
                out.extend_from_slice(format!("\x1b[{};{}r", top + 1, bottom).as_bytes())
            }
            TermOp::ResetScrollRegion => out.extend_from_slice(b"\x1b[r"),
            TermOp::ClearVisible => out.extend_from_slice(b"\x1b[1;1H\x1b[2J\x1b[1;1H"),
            TermOp::ClearVisibleAndScrollback => {
                out.extend_from_slice(b"\x1b[r\x1b[0m\x1b[1;1H\x1b[2J\x1b[3J\x1b[1;1H")
            }
            TermOp::Newline => out.extend_from_slice(b"\r\n"),
            TermOp::Write(text) => out.extend_from_slice(text.as_bytes()),
        }
    }
    out
}

/// How many rows of scrollback the `vt100` parser retains for comparison.
/// Sized generously so the comparison is not silently truncated.
pub const SCROLLBACK_LEN: usize = 10_000;

/// A `TermSink` that drives **both** terminal models from the same op stream:
/// the hand-rolled `VirtualTerminal` and the independent `vt100` emulator.
/// After every `Renderer::draw` the two must agree on grid, cursor, and
/// scrollback.
pub struct DifferentialSink {
    pub vt: VirtualTerminal,
    parser: vt100::Parser,
    width: u16,
    height: u16,
    used_scroll_region: bool,
}

impl DifferentialSink {
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            vt: VirtualTerminal::new(width, height),
            parser: vt100::Parser::new(height, width, SCROLLBACK_LEN),
            width,
            height,
            used_scroll_region: false,
        }
    }

    /// Visible grid from `VirtualTerminal`, right-trimmed.
    pub fn vt_visible(&self) -> Vec<String> {
        right_trim_all(self.vt.visible_lines())
    }

    /// Full transcript (`scrollback ++ visible`) from `VirtualTerminal`,
    /// right-trimmed.
    pub fn vt_transcript(&self) -> Vec<String> {
        let mut all = self.vt.scrollback_lines();
        all.extend(self.vt.visible_lines());
        right_trim_all(all)
    }

    /// `(col, row)` cursor from `VirtualTerminal`.
    pub fn vt_cursor(&self) -> (u16, u16) {
        self.vt.cursor()
    }

    /// Visible grid from `vt100`, right-trimmed (vt100 already drops trailing
    /// spaces, so this is mostly defensive).
    pub fn parser_visible(&self) -> Vec<String> {
        right_trim_all(self.parser.screen().rows(0, self.width).collect())
    }

    /// `(col, row)` cursor from `vt100`. `vt100::cursor_position` returns
    /// `(row, col)`, both 0-based; normalize to `(col, row)`.
    pub fn parser_cursor(&self) -> (u16, u16) {
        let (row, col) = self.parser.screen().cursor_position();
        (col, row)
    }

    pub fn used_scroll_region(&self) -> bool {
        self.used_scroll_region
    }

    /// Full transcript (`scrollback ++ visible`) from `vt100`, in
    /// chronological order oldest→newest, right-trimmed.
    ///
    /// `vt100` exposes its scrollback only through a viewport: setting the
    /// scrollback offset to `o` shows the logical window `[S-o, S-o+H)`, where
    /// `S` = scrollback row count and `H` = terminal height. Reading the
    /// windows at offsets `S, S-H, S-2H, …` tiles the scrollback with no
    /// overlap, so we can reconstruct the full history without depending on
    /// row *content* (which would be fooled by duplicate lines).
    pub fn parser_transcript(&mut self) -> Vec<String> {
        let s = self.parser_scrollback_len();
        let h = self.height as usize;
        let mut tiles = Vec::new();
        let mut offset = s;
        loop {
            self.parser.screen_mut().set_scrollback(offset);
            tiles.extend(
                self.parser
                    .screen()
                    .rows(0, self.width)
                    .collect::<Vec<String>>(),
            );
            if offset < h {
                break;
            }
            offset -= h;
        }
        tiles.truncate(s);
        // Resolve the visible screen at offset 0, then append it.
        self.parser.screen_mut().set_scrollback(0);
        tiles.extend(
            self.parser
                .screen()
                .rows(0, self.width)
                .collect::<Vec<String>>(),
        );
        right_trim_all(tiles)
    }

    /// Number of rows in the `vt100` scrollback, found content-independently:
    /// `set_scrollback` clamps the offset to the actual scrollback length, so
    /// setting `usize::MAX` and reading `scrollback()` returns `S`.
    fn parser_scrollback_len(&mut self) -> usize {
        self.parser.screen_mut().set_scrollback(usize::MAX);
        self.parser.screen().scrollback()
    }
}

impl TermSink for DifferentialSink {
    fn exec(&mut self, op: &TermOp) -> Result<()> {
        if matches!(op, TermOp::SetScrollRegion { .. }) {
            self.used_scroll_region = true;
        }
        let bytes = ops_to_ansi(std::slice::from_ref(op));
        self.parser.process(&bytes);
        self.vt.exec(op)
    }

    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Whitespace + wide-char-copy normalization. Rows are space-padded and
/// wrapping inserts whitespace; keep wide chars' content so duplicates are not
/// masked.
pub fn norm(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

fn right_trim_all(lines: Vec<String>) -> Vec<String> {
    lines
        .into_iter()
        .map(|l| l.trim_end().to_string())
        .collect()
}

/// Independent, deliberately-naive expectation model for cemented content
/// (Step 3 of the plan). Derived only from *event semantics*, never from the
/// production renderer. Returns (normalized) content tokens that must each
/// appear in the terminal pool at least as many times as requested.
///
/// Covers exactly what the plan specifies — Echo, Tool, Error, Reasoning —
/// and deliberately skips Markdown (termimad reflows it, so a naive substring
/// would be meaningless). Error and Reasoning may also be current *live*
/// content (errors are never cemented), so we peel both the cemented items and
/// the live item.
pub fn expected_content(screen: &Screen) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    for item in &screen.cemented {
        match &item.content {
            crate::ui::model::LiveContent::Echo(text) => push_token(&mut tokens, text),
            crate::ui::model::LiveContent::Reasoning(text) => {
                if screen.layout.shows_reasoning() {
                    push_token(&mut tokens, text);
                }
            }
            crate::ui::model::LiveContent::ToolComplete { name, output, .. } => {
                push_token(&mut tokens, name);
                // Zen suppresses output bodies (summaries only), so its
                // transcript legitimately never contains the output lines.
                if screen.layout.shows_tool_output() {
                    for line in output.lines() {
                        push_token(&mut tokens, line);
                    }
                }
            }
            // Expanded bodies render in BOTH layouts (explicit override of
            // zen's summary-only rule), so gate on the variant, not layout.
            crate::ui::model::LiveContent::ToolExpanded { name, output, .. } => {
                push_token(&mut tokens, name);
                for line in output.lines() {
                    push_token(&mut tokens, line);
                }
            }
            crate::ui::model::LiveContent::Error(text) => push_token(&mut tokens, text),
            _ => {}
        }
    }
    match &screen.live {
        crate::ui::model::LiveContent::Error(text) => push_token(&mut tokens, text),
        crate::ui::model::LiveContent::Reasoning(text) if screen.layout.shows_reasoning() => {
            push_token(&mut tokens, text);
        }
        _ => {}
    }
    tokens
}

fn push_token(tokens: &mut Vec<String>, s: &str) {
    let t = norm(s);
    if !t.is_empty() {
        tokens.push(t);
    }
}
