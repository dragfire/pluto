//! Structured render primitives.
//!
//! Widgets produce `RenderLine`s of `Span`s whose styling is **semantic**: a
//! `Styled` span carries an explicit `Style` that the encoder turns into SGR
//! bytes. Markdown included — it is parsed into styled spans by `ui::markdown`,
//! not handed over as pre-styled bytes. `RawAnsi` remains for fragments that
//! genuinely arrive pre-styled (tool output that already carries escapes) and
//! passes them through verbatim. Display width is always computed from the
//! visible text BEFORE any ANSI encoding, so styling can never corrupt
//! geometry. A backend encodes these lines into terminal bytes; tests inspect
//! text and style independently without an ANSI stripper.
//!
//! A `Span` is one of:
//!
//! - `Plain` — unstyled text, written verbatim.
//! - `Styled` — text plus an explicit `Style`; the encoder generates the SGR.
//! - `RawAnsi` — an opaque fragment of already-styled bytes, passed through
//!   verbatim. It still reports display width from its visible text, never its
//!   escape bytes.

use crossterm::style::Color;

use crate::frame::EmissionState;
use crate::geometry;
use crate::sanitize;

/// Why a frame is being emitted. Resize preview is deliberately read-only and
/// live-only; resize reflow replaces native history from the canonical model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderIntent {
    Update,
    ResizePreview,
    ResizeReflow,
}

/// Whether a caller's replay is the whole transcript or a bounded subset.
///
/// The driver cannot tell from the frame: a bounded replay is compiled from
/// already-truncated history, so its cement rows and the frame's cement count
/// are the same number. Only the caller that applied the bound knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayScope {
    /// Every cemented row, so native scrollback is a prefix of the transcript
    /// again once this is replayed.
    Complete,
    /// A subset — `render_history_tail` keeps the root header and truncates the
    /// middle — so no offset into the canonical rows describes what the
    /// terminal holds.
    Bounded,
}

/// Whether a reflow replaced native history or left it for a later frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReflowOutcome {
    Reconstructed,
    /// An overlay filled the viewport, so nothing was replayed. A caller that
    /// prepared its own bounded history must reissue the reflow: the driver
    /// cannot resume it without substituting its own replay policy, which does
    /// not preserve whatever that caller kept outside the row cap.
    Deferred,
}

/// What an ordinary frame did, or why it could not be drawn.
///
/// The driver emits and places; it does not decide to replace native history.
/// When a frame cannot be placed without putting scrollback out of canonical
/// order, the driver says so and the caller — which owns the replay policy —
/// reconstructs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "a requested reconstruction that nobody performs loses the frame"]
pub enum FrameOutcome {
    /// The frame reached the terminal.
    Drawn,
    /// Nothing was emitted and nothing advanced: not the emission watermark, not
    /// the placement, not the viewport. The caller must prepare its replay and
    /// call `render_reflow_with_emission`, which draws the replay itself.
    ReconstructionRequired(ReconstructionReason),
}

impl FrameOutcome {
    /// Assert the frame was drawn. For callers that have established there is
    /// nothing to reconstruct, and for tests whose subject is the drawing.
    pub fn expect_drawn(self) {
        assert_eq!(
            self,
            Self::Drawn,
            "the frame asked for a reconstruction this caller does not perform"
        );
    }
}

/// Why a frame cannot be placed without replacing native history, or why a
/// caller supplied partial transcript rows where overlay placement needs the
/// canonical frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconstructionReason {
    /// Cement arrived while an overlay hides rows, and the repaint that would
    /// keep the append in canonical order needs an offset it does not have. The
    /// alternatives are to evict past a hidden row — which scrollback, being
    /// append-only, makes permanent — or to freeze the band and lose a durable
    /// notice until the overlay closes.
    CoveredAppendWithoutOffset,
    /// An overlay closed and the restore cannot tell which of the rows it owes
    /// are already in scrollback, so redrawing them would show them twice.
    OverlayCloseWithoutOffset,
    /// A partial frame attempted to close an overlay or append cement while
    /// one was visible. Overlay repaint indexes the complete transcript and
    /// cannot place either transition from an omitted history prefix.
    PartialOverlayHistory,
    /// A partial frame's continuation prefix did not match the emitted
    /// watermark. Its first cement block would be numbered from an offset the
    /// driver cannot confirm, so the rows it continues would be left out of
    /// scrollback — and scrollback is append-only, so nothing redraws them.
    PartialHistoryMismatch,
}

/// Text attributes (independent of color).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Attributes {
    pub reverse: bool,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
}

impl Attributes {
    /// Whether any attribute is set.
    pub fn is_empty(self) -> bool {
        !self.reverse
            && !self.bold
            && !self.dim
            && !self.italic
            && !self.underline
            && !self.strikethrough
    }
}

/// A fully-declared style applied to a run of text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Style {
    pub foreground: Option<Color>,
    pub background: Option<Color>,
    pub attributes: Attributes,
}

/// One run of text within a `RenderLine`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Span {
    /// Unstyled text, written verbatim.
    Plain(String),
    /// Text with an explicit style; the encoder generates the SGR.
    Styled { text: String, style: Style },
    /// Opaque pre-styled ANSI bytes, written verbatim. Display width is
    /// computed from the visible text, not the escape bytes.
    RawAnsi(String),
}

impl Span {
    /// Text with no styling.
    ///
    /// Sanitized on the way in ([`crate::sanitize::for_layout`]): a span is
    /// the unit the frame measures, and a caller holding a tool result or a
    /// filename has no way to know whether it contains an escape sequence.
    /// `raw_ansi` is the way to say the bytes are meant to reach the terminal.
    pub fn plain(text: impl Into<String>) -> Self {
        Span::Plain(sanitize::for_layout(&text.into()).into_owned())
    }

    /// Text with an explicit style. Sanitized like [`Self::plain`] — a style
    /// is not a sanitization boundary.
    pub fn styled(text: impl Into<String>, style: Style) -> Self {
        Span::Styled {
            text: sanitize::for_layout(&text.into()).into_owned(),
            style,
        }
    }

    pub fn raw_ansi(text: impl Into<String>) -> Self {
        Span::RawAnsi(text.into())
    }

    /// The plain text this span renders (raw fragments include their ANSI).
    pub fn text(&self) -> &str {
        match self {
            Span::Plain(text) | Span::RawAnsi(text) => text,
            Span::Styled { text, .. } => text,
        }
    }

    /// Visible display width. Raw fragments report width from their visible
    /// text, never their escape bytes.
    pub fn display_width(&self) -> u16 {
        match self {
            Span::Plain(text) | Span::Styled { text, .. } => geometry::str_width(text),
            Span::RawAnsi(text) => geometry::str_width(&strip_ansi(text)),
        }
    }
}

/// Where a rendered line sits in the final screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Region {
    Cement,
    Live,
    Palette,
    /// Persistent application state rendered immediately above the composer.
    ///
    /// Like palette rows, this is volatile chrome; unlike [`Self::Live`], it
    /// must not arm an application's model-content overflow policy.
    StateBand,
    InputChrome,
    InputContent,
    Status,
}

impl Region {
    /// Whether this region is a volatile overlay: transient chrome that can
    /// fill the viewport and push cemented transcript rows into native
    /// scrollback. Closing one must restore the visible history absolutely,
    /// because there is no longer a relative tail on screen to rewind over.
    ///
    /// Matched exhaustively on purpose: a new region has to answer this
    /// question here rather than silently inherit `false` and get the relative
    /// repaint path that this classification exists to avoid.
    pub fn is_volatile_overlay(self) -> bool {
        match self {
            Self::Palette => true,
            // The state band is volatile but bounded — it renders immediately
            // above the composer and cannot displace the transcript.
            Self::StateBand => false,
            Self::Cement | Self::Live | Self::InputChrome | Self::InputContent | Self::Status => {
                false
            }
        }
    }
}

/// A fully laid-out terminal line: a region tag plus a run of spans. The line
/// may carry its own attributes (e.g. reverse-video for a selected palette
/// row), which the encoder wraps around the whole line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderLine {
    pub region: Region,
    pub spans: Vec<Span>,
    /// Present iff `region == Cement`; used for the append-once scrollback
    /// watermark.
    pub cement_id: Option<u64>,
    /// Line-level attributes, applied around the whole encoded line.
    pub attributes: Attributes,
}

impl RenderLine {
    #[cfg_attr(not(test), allow(dead_code))] // exercised by tests; frame geometry
    pub fn new(region: Region, text: impl Into<String>) -> Self {
        Self {
            region,
            spans: vec![Span::plain(text)],
            cement_id: None,
            attributes: Attributes::default(),
        }
    }

    /// Display width of the whole line, computed from visible span text.
    #[cfg_attr(not(test), allow(dead_code))] // exercised by tests; frame geometry
    pub fn display_width(&self) -> u16 {
        self.spans.iter().map(Span::display_width).sum()
    }

    /// The plain (unstyled) text of the whole line: span text concatenated,
    /// with any ANSI in raw fragments stripped. Used for tests and width
    /// checks that inspect content independent of styling.
    #[cfg_attr(not(test), allow(dead_code))] // exercised by tests
    pub fn plain_text(&self) -> String {
        self.spans
            .iter()
            .map(|span| strip_ansi(span.text()))
            .collect()
    }
}

/// A semantic cursor anchor derived once from the layout. It stores the
/// caret's distance up from the last live row plus its column. Ordinary draws
/// translate it to relative movement; explicit viewport draws resolve it to
/// an absolute screen position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorTarget {
    pub rows_up: u16,
    pub column: u16,
}

/// The natural-scrollback split of a frame:
/// lines that are emitted once into scrollback vs. the live tail redrawn each
/// frame. The model does not know whether a backend uses main-buffer scrollback
/// or an alternate screen.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScrollbackPlan {
    pub append: Vec<RenderLine>,
    pub live_tail: Vec<RenderLine>,
    /// The watermark a caller that emits `append` must store.
    ///
    /// Carried here rather than written through an `&mut` argument so planning
    /// stays a pure function of the frame and the prior watermark: an advance
    /// cannot happen without a plan to emit, and a caller cannot emit without
    /// holding the advance. Emitting and then failing to store this re-appends
    /// the same rows on the next frame, which is a duplicated transcript.
    pub next_emission: EmissionState,
}

/// The structure a `FrameCompiler` produces: the full ordered logical view of
/// the screen, plus a relative cursor anchor. The `append ++ live_tail` split
/// is computed separately by `frame::plan_scrollback` against its watermark, so
/// this stays purely characterizable — no state lives in the frame itself.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RenderFrame {
    pub lines: Vec<RenderLine>,
    pub cursor: Option<CursorTarget>,
    /// Viewport used to compile this frame. Emission needs the height to decide
    /// whether an in-place redraw is safe without querying the backend.
    pub viewport: geometry::Size,
}

/// Strip ANSI SGR/CSI sequences from `text`, leaving plain display text.
pub fn strip_ansi(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(character) = chars.next() {
        if character == '\x1b' {
            if chars.next() == Some('[') {
                for control in chars.by_ref() {
                    if ('@'..='~').contains(&control) {
                        break;
                    }
                }
            }
        } else {
            output.push(character);
        }
    }
    output
}

/// SGR parameters for the terminal's own default colours.
const DEFAULT_FOREGROUND: &str = "39";
const DEFAULT_BACKGROUND: &str = "49";

/// Foreground-color SGR parameter string matching crossterm's `Colored`
/// encoding (`38;5;N` for named/256 colors, `38;2;r;g;b` for true color), so
/// encoded output is byte-identical to the legacy `Stylize::with(color)`.
fn sgr_foreground(color: Color) -> String {
    match color {
        // `39` is the standalone "default foreground" parameter, not an
        // operand of the extended-color introducer: `38;39` is not a colour,
        // and a terminal that cannot parse it keeps whatever colour was set
        // before. Crossterm handles the two reset cases separately for the
        // same reason.
        Color::Reset => DEFAULT_FOREGROUND.to_string(),
        color => format!("38;{}", sgr_color(color)),
    }
}

/// Background-color SGR parameter string (`48;5;N` / `48;2;r;g;b`).
fn sgr_background(color: Color) -> String {
    match color {
        Color::Reset => DEFAULT_BACKGROUND.to_string(),
        color => format!("48;{}", sgr_color(color)),
    }
}

fn sgr_color(color: Color) -> String {
    match color {
        Color::Rgb { r, g, b } => format!("2;{r};{g};{b}"),
        Color::AnsiValue(val) => format!("5;{val}"),
        Color::Black => "5;0".to_string(),
        Color::DarkGrey => "5;8".to_string(),
        Color::Red => "5;9".to_string(),
        Color::DarkRed => "5;1".to_string(),
        Color::Green => "5;10".to_string(),
        Color::DarkGreen => "5;2".to_string(),
        Color::Yellow => "5;11".to_string(),
        Color::DarkYellow => "5;3".to_string(),
        Color::Blue => "5;12".to_string(),
        Color::DarkBlue => "5;4".to_string(),
        Color::Magenta => "5;13".to_string(),
        Color::DarkMagenta => "5;5".to_string(),
        Color::Cyan => "5;14".to_string(),
        Color::DarkCyan => "5;6".to_string(),
        Color::White => "5;15".to_string(),
        Color::Grey => "5;7".to_string(),
        // Unreachable through `sgr_foreground`/`sgr_background`, which handle
        // reset before they reach here. Kept exhaustive rather than given a
        // catch-all so a new `Color` variant is a compile error at this site.
        Color::Reset => DEFAULT_FOREGROUND.to_string(),
    }
}

/// SGR attribute params for the line/span attributes (crossterm `Attribute`
/// codes: bold 1, dim 2, italic 3, underline 4, reverse 7, strikethrough 9).
fn attribute_params(attributes: Attributes) -> Vec<String> {
    let mut params = Vec::new();
    if attributes.reverse {
        params.push("7".to_string());
    }
    if attributes.bold {
        params.push("1".to_string());
    }
    if attributes.dim {
        params.push("2".to_string());
    }
    if attributes.italic {
        params.push("3".to_string());
    }
    if attributes.underline {
        params.push("4".to_string());
    }
    if attributes.strikethrough {
        params.push("9".to_string());
    }
    params
}

/// Encode one `Span` into ANSI bytes. `RawAnsi` passes through verbatim;
/// `Plain` and `Styled` are sanitized and `Styled` emits crossterm-compatible
/// SGR + text + reset.
///
/// The sanitize call is the enforcement point rather than the only one: the
/// constructors and the layout helpers sanitize before anything is measured,
/// and this repeats it so a directly-constructed variant cannot put cursor
/// movement on the wire. `RawAnsi` is the deliberate exception — it exists to
/// carry styled bytes, and that decision belongs at its call site.
pub fn encode_span(span: &Span) -> String {
    match span {
        Span::Plain(text) => sanitize::for_emission(text).into_owned(),
        Span::RawAnsi(text) => text.clone(),
        Span::Styled { text, style } => {
            let text = sanitize::for_emission(text);
            let text = text.as_ref();
            let style = *style;
            let mut reset_background = false;
            let mut reset_foreground = false;
            let mut out = String::new();
            if let Some(color) = style.background {
                out.push_str(&format!("\x1b[{}m", sgr_background(color)));
                reset_background = true;
            }
            if let Some(color) = style.foreground {
                out.push_str(&format!("\x1b[{}m", sgr_foreground(color)));
                reset_foreground = true;
            }
            let params = attribute_params(style.attributes);
            if !params.is_empty() {
                out.push_str(&format!("\x1b[{}m", params.join(";")));
            }
            out.push_str(text);
            if !params.is_empty() {
                // Attributes reset everything (colors too) — mirrors crossterm.
                out.push_str("\x1b[0m");
            } else {
                if reset_background {
                    out.push_str(&format!("\x1b[{DEFAULT_BACKGROUND}m"));
                }
                if reset_foreground {
                    out.push_str(&format!("\x1b[{DEFAULT_FOREGROUND}m"));
                }
            }
            out
        }
    }
}

/// Encode a full line's spans plus line-level attributes into one ANSI byte
/// string.
pub fn encode_line(line: &RenderLine) -> String {
    if line.attributes.is_empty() {
        return line.spans.iter().map(encode_span).collect();
    }
    let params = attribute_params(line.attributes);
    let mut out = format!("\x1b[{}m", params.join(";"));
    for span in &line.spans {
        out.push_str(&encode_span(span));
    }
    out.push_str("\x1b[0m");
    out
}

#[cfg(test)]
mod tests {
    use super::Region;
    use super::{Attributes, RenderLine, Span, Style, encode_line, encode_span, strip_ansi};
    use crossterm::style::Color;

    fn rgb(r: u8, g: u8, b: u8) -> Style {
        Style {
            foreground: Some(Color::Rgb { r, g, b }),
            ..Default::default()
        }
    }

    /// R22. `39` and `49` are standalone "use the terminal default"
    /// parameters, not operands of the `38;`/`48;` extended-colour
    /// introducers. Encoding a reset through the introducer produced
    /// `\x1b[38;39m`, which is not a colour — a terminal that cannot parse it
    /// keeps whatever colour was set before, so a span asking for the default
    /// inherited the previous one.
    #[test]
    fn a_reset_colour_encodes_as_the_standalone_default_parameter() {
        let reset_both = Span::styled(
            "x",
            Style {
                foreground: Some(Color::Reset),
                background: Some(Color::Reset),
                ..Default::default()
            },
        );

        let encoded = encode_span(&reset_both);

        assert_eq!(encoded, "\x1b[49m\x1b[39mx\x1b[49m\x1b[39m");
        assert!(!encoded.contains("38;39"), "{encoded:?}");
        assert!(!encoded.contains("48;39"), "{encoded:?}");
    }

    /// The case that motivates it: a reset following a real colour has to
    /// actually return to the default, checked against `vt100`.
    ///
    /// Note this one does *not* discriminate — `vt100` happens to recover the
    /// default from the malformed `38;39` too. It pins the intended end state;
    /// the byte-level test above is what fails when the encoding regresses,
    /// and a real terminal is where the difference showed.
    #[test]
    fn a_reset_after_a_colour_returns_the_terminal_default() {
        let coloured = Span::styled(
            "a",
            Style {
                foreground: Some(Color::Rgb { r: 1, g: 2, b: 3 }),
                ..Default::default()
            },
        );
        let reset = Span::styled(
            "b",
            Style {
                foreground: Some(Color::Reset),
                ..Default::default()
            },
        );

        let mut parser = vt100::Parser::new(2, 10, 0);
        parser.process(format!("{}{}", encode_span(&coloured), encode_span(&reset)).as_bytes());

        let cell = parser.screen().cell(0, 1).expect("the second cell");
        assert_eq!(cell.contents(), "b");
        assert_eq!(
            cell.fgcolor(),
            vt100::Color::Default,
            "the reset span did not return to the terminal default"
        );
    }

    #[test]
    fn line_width_is_computed_before_encoding() {
        let line = RenderLine {
            region: Region::Live,
            spans: vec![
                Span::styled(
                    "界界",
                    Style {
                        foreground: Some(Color::Rgb { r: 1, g: 2, b: 3 }),
                        attributes: Attributes {
                            bold: true,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                ),
                Span::plain("a"),
            ],
            ..RenderLine::new(Region::Live, "")
        };
        assert_eq!(line.display_width(), 5);
        assert!(
            encode_line(&line).contains("\x1b["),
            "bold span must carry SGR"
        );
    }

    #[test]
    fn reverse_attribute_is_encoded() {
        let line = RenderLine {
            spans: vec![Span::plain("x")],
            attributes: Attributes {
                reverse: true,
                ..Default::default()
            },
            ..RenderLine::new(Region::Palette, "")
        };
        let encoded = encode_line(&line);
        assert_eq!(encoded, "\x1b[7mx\x1b[0m");
    }

    #[test]
    fn styled_true_color_matches_legacy_bytes() {
        let span = Span::styled("hi", rgb(126, 156, 216));
        assert_eq!(encode_span(&span), "\x1b[38;2;126;156;216mhi\x1b[39m");
    }

    #[test]
    fn raw_ansi_encoding_is_verbatim() {
        // ANSI escapes are NOT double-escaped: RawAnsi passes through as-is.
        let span = Span::raw_ansi("\x1b[1mbold\x1b[0m");
        assert_eq!(encode_span(&span), "\x1b[1mbold\x1b[0m");
        assert_eq!(encode_span(&span), span.text());
    }

    #[test]
    fn ansi_escapes_contribute_zero_display_width() {
        let span = Span::raw_ansi("\x1b[1mbold\x1b[0m");
        assert_eq!(span.display_width(), 4, "visible text only");
    }

    #[test]
    fn raw_and_styled_spans_preserve_ordering() {
        let line = RenderLine {
            region: Region::Live,
            spans: vec![
                Span::styled("a", rgb(1, 2, 3)),
                Span::raw_ansi("\x1b[1mb\x1b[0m"),
                Span::plain("c"),
            ],
            ..RenderLine::new(Region::Live, "")
        };
        let encoded = encode_line(&line);
        assert_eq!(encoded, "\x1b[38;2;1;2;3ma\x1b[39m\x1b[1mb\x1b[0mc");
        assert_eq!(strip_ansi(&encoded), "abc");
    }

    // --- P2: RawAnsi / strip_ansi beyond simple SGR --------------------------

    #[test]
    fn raw_ansi_colored_wide_char_counts_visible_width() {
        // A wide character under an SGR color: width is the visible glyph (2),
        // never the escape bytes.
        let span = Span::raw_ansi("\x1b[38;2;1;2;3m界\x1b[0m");
        assert_eq!(span.display_width(), 2);
        assert_eq!(strip_ansi(span.text()), "界");
    }

    #[test]
    fn raw_ansi_multiple_sgr_parameters_strip_and_encode() {
        // A single CSI with several parameters (bold;underline).
        let span = Span::raw_ansi("\x1b[1;4mstyled\x1b[0m");
        assert_eq!(strip_ansi(span.text()), "styled");
        assert_eq!(encode_span(&span), "\x1b[1;4mstyled\x1b[0m");
        assert_eq!(span.display_width(), 6);
    }

    #[test]
    fn styled_span_multiple_colors_and_attribute_emit_params_and_reset() {
        // bg + fg + bold → bg, fg, attribute params; since an attribute is
        // present, the reset is the full `\x1b[0m` (mirrors crossterm).
        let span = Span::styled(
            "x",
            Style {
                foreground: Some(Color::Rgb { r: 1, g: 2, b: 3 }),
                background: Some(Color::Rgb { r: 4, g: 5, b: 6 }),
                attributes: Attributes {
                    bold: true,
                    ..Default::default()
                },
            },
        );
        assert_eq!(
            encode_span(&span),
            "\x1b[48;2;4;5;6m\x1b[38;2;1;2;3m\x1b[1mx\x1b[0m"
        );
    }

    #[test]
    fn reset_variants_are_handled_per_color() {
        // Background-only: reset is `\x1b[49m`, not the full `\x1b[0m`.
        let span = Span::styled(
            "x",
            Style {
                background: Some(Color::Rgb { r: 1, g: 2, b: 3 }),
                ..Default::default()
            },
        );
        assert_eq!(encode_span(&span), "\x1b[48;2;1;2;3mx\x1b[49m");
        // A raw fragment carrying explicit reset codes passes through verbatim
        // (including the empty `\x1b[m` SGR with no parameters).
        let raw = Span::raw_ansi("\x1b[39;49m\x1b[mreset\x1b[0m");
        assert_eq!(encode_span(&raw), "\x1b[39;49m\x1b[mreset\x1b[0m");
        assert_eq!(strip_ansi(raw.text()), "reset");
    }

    #[test]
    fn empty_styled_and_raw_fragments_encode_to_no_visible_text() {
        // Empty styled text: SGR still emitted, but zero visible width.
        let empty_styled = Span::styled("", rgb(1, 2, 3));
        assert_eq!(encode_span(&empty_styled), "\x1b[38;2;1;2;3m\x1b[39m");
        assert_eq!(empty_styled.display_width(), 0);

        // Empty raw fragment: nothing at all.
        let empty_raw = Span::raw_ansi("");
        assert_eq!(encode_span(&empty_raw), "");
        assert_eq!(empty_raw.display_width(), 0);
    }

    #[test]
    fn raw_ansi_combining_characters_count_zero_width() {
        // "e" + combining acute accent (U+0301) renders as one cell: the
        // combining char contributes zero width even inside a raw fragment.
        let span = Span::raw_ansi("\x1b[31me\u{0301}\x1b[0m");
        assert_eq!(span.display_width(), 1);
        assert_eq!(strip_ansi(span.text()), "e\u{0301}");
    }

    #[test]
    fn reset_only_fragment_is_passthrough() {
        let span = Span::raw_ansi("\x1b[0m");
        assert_eq!(encode_span(&span), "\x1b[0m");
    }
}
