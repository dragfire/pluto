//! Text shape: line endings, whitespace, and the reindentation transfer.
//!
//! Pure functions over `&str`. Nothing here reads a file, decides a rejection,
//! or knows what an edit is — which is what keeps the planner's decisions
//! separable from the string handling underneath them.

use std::borrow::Cow;

/// The line terminator a file uses. Only a file that is *consistently* CRLF is
/// treated as such: in a mixed file there is no convention to preserve, so
/// anchors are matched literally rather than rewritten toward a guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LineEnding {
    Lf,
    Crlf,
}

pub(super) fn dominant_line_ending(text: &str) -> LineEnding {
    let newlines = text.matches('\n').count();
    let carriage_returns = text.matches("\r\n").count();
    if newlines > 0 && newlines == carriage_returns {
        LineEnding::Crlf
    } else {
        LineEnding::Lf
    }
}

/// Rewrite a bare-LF anchor to the file's CRLF convention.
///
/// This is canonicalization, not fuzzy matching: a line terminator is not
/// something the model is expressing an intent about, and on a CRLF file every
/// multi-line anchor a model writes would otherwise miss — including the
/// whitespace near-miss probe, which left the least useful message the tool
/// has. An anchor that already carries `\r\n` is passed through untouched.
pub(super) fn canonicalize_line_endings(text: &str, ending: LineEnding) -> Cow<'_, str> {
    match ending {
        LineEnding::Lf => Cow::Borrowed(text),
        LineEnding::Crlf if text.contains("\r\n") || !text.contains('\n') => Cow::Borrowed(text),
        LineEnding::Crlf => Cow::Owned(text.replace('\n', "\r\n")),
    }
}

/// Bytes of the surrounding file text echoed back on a whitespace near-miss.
/// Enough to see the drift, short enough not to flood the model's context.
pub(super) const NEAR_MISS_ECHO_LIMIT: usize = 400;

/// 1-based line number containing `offset`.
///
/// Counts bytes rather than slicing: `offset` is derived from a normalized
/// offset map, and a slice at an index that is not a `char` boundary panics the
/// worker. Counting newline bytes is boundary-independent — `\n` cannot occur
/// inside a multi-byte UTF-8 sequence — so this is total for any offset.
pub(super) fn line_of(text: &str, offset: usize) -> usize {
    text.as_bytes()[..offset.min(text.len())]
        .iter()
        .filter(|byte| **byte == b'\n')
        .count()
        + 1
}

/// Truncate an echoed span, marking that it happened in a way that cannot be
/// mistaken for file content.
///
/// Every caller presents the result as "the file actually reads: …" and then
/// tells the model to re-anchor on it, so a bare `…` was an invitation to paste
/// the ellipsis straight back into an `old_text` that then cannot match
/// anything. The marker therefore sits on its own line, in brackets, and says
/// what it is.
///
/// Cutting at a line boundary is the other half: a partial last line is text
/// the model can copy verbatim and still miss with, because it is not a line
/// the file contains. Only a span whose *first* line already exceeds the limit
/// falls back to a character-boundary cut, and that case says so.
pub(super) fn elide(text: &str) -> String {
    if text.len() <= NEAR_MISS_ECHO_LIMIT {
        return text.to_string();
    }
    // Walk back to a char boundary *before* slicing. The limit is a byte count
    // and lands inside a multi-byte character often enough that one `é` in the
    // echoed span was already enough to panic this worker once.
    let mut window = NEAR_MISS_ECHO_LIMIT;
    while !text.is_char_boundary(window) {
        window -= 1;
    }
    // `rfind` over the window rather than `lines()`: the cut must land on a
    // byte offset that is both within budget and a real line break.
    if let Some(cut) = text[..window].rfind('\n') {
        let dropped = text[cut + 1..].lines().count();
        let plural = if dropped == 1 { "" } else { "s" };
        return format!(
            "{}\n[…truncated: {dropped} more line{plural} not shown. This bracketed line is a \
             marker, not file text — do not copy it into an anchor.]",
            &text[..cut]
        );
    }
    format!(
        "{}\n[…truncated mid-line. This bracketed line is a marker, not file text — do not copy \
         it into an anchor, and note the line above is incomplete.]",
        &text[..window]
    )
}

/// Collapse runs of spaces and tabs to a single space and drop them entirely at
/// line edges, so an anchor that differs from the file only in indentation
/// still matches. Returns the normalized text alongside a map from each of its
/// byte offsets back to the offset it came from in `text`, which is what lets
/// a hit be reported against real line numbers.
pub(super) fn normalize_whitespace(text: &str) -> (String, Vec<usize>) {
    let mut normalized = String::with_capacity(text.len());
    let mut origins = Vec::with_capacity(text.len());
    // Offset of the first byte of a pending space/tab run, emitted lazily so a
    // run that turns out to sit at a line edge can be dropped instead.
    let mut pending: Option<usize> = None;
    for (offset, ch) in text.char_indices() {
        match ch {
            // `\r` counts as droppable whitespace so a CRLF file does not defeat
            // the near-miss probe the way it defeats an exact match.
            ' ' | '\t' | '\r' => pending = pending.or(Some(offset)),
            '\n' => {
                pending = None;
                normalized.push('\n');
                origins.push(offset);
            }
            _ => {
                if let Some(run_start) = pending.take()
                    && !matches!(normalized.chars().next_back(), None | Some('\n'))
                {
                    normalized.push(' ');
                    origins.push(run_start);
                }
                let before = normalized.len();
                normalized.push(ch);
                origins.resize(before + ch.len_utf8(), offset);
            }
        }
    }
    (normalized, origins)
}

/// The unique span an anchor matches once whitespace is normalized, together
/// with the byte range it covers in `text`.
pub(super) struct DriftedMatch {
    pub(super) from: usize,
    pub(super) to: usize,
}

/// Locate the anchor ignoring whitespace, but only when it is unambiguous.
///
/// Shared by the auto-apply path and the diagnostic that reports the drift when
/// auto-apply declines, so the two can never disagree about *where* the anchor
/// landed.
pub(super) fn locate_drifted_anchor(text: &str, old_text: &str) -> Option<DriftedMatch> {
    let (normalized_text, origins) = normalize_whitespace(text);
    let (normalized_old, _) = normalize_whitespace(old_text);
    if normalized_old.is_empty() {
        return None;
    }
    let mut drifted = normalized_text.match_indices(&normalized_old);
    let (start, _) = drifted.next()?;
    if drifted.next().is_some() {
        return None;
    }
    let end = start + normalized_old.len();
    let from = origins[start];
    // Walk back over the indentation that normalization dropped.
    //
    // `normalize_whitespace` deletes whitespace runs at line edges, so a match
    // that begins at the first non-blank character of a line maps back to *that
    // character*, not to the start of the line. The span was then half a line
    // wide at its head: the file side arrived without its indentation while the
    // anchor side still carried its own, so the two could not be compared
    // line-for-line and a perfectly ordinary reindented block was refused.
    // Only whitespace is crossed, so this can never widen the span onto content.
    let line_start = text[..from].rfind('\n').map_or(0, |at| at + 1);
    let from = if text[line_start..from]
        .chars()
        .all(|ch| ch == ' ' || ch == '\t')
    {
        line_start
    } else {
        from
    };
    Some(DriftedMatch {
        from,
        // `origins` is indexed per normalized byte, so the entry just past the
        // match is the original offset where the match ends.
        to: origins.get(end).copied().unwrap_or(text.len()),
    })
}

/// How the file's indentation differs from the anchor's: the anchor's base
/// indentation, and the file's, where "base" is the indentation of the block's
/// first non-blank line.
///
/// Substitution rather than prefix arithmetic. The obvious model — one indent
/// is the other plus a prefix — cannot express the single most common drift
/// there is, a tab-indented file against a space-indented anchor, because
/// neither `"\t"` nor `"    "` is a prefix-extension of the other. It silently
/// refused every such block.
///
/// What must hold instead is that *relative* indentation inside the block is
/// identical on both sides; only the base moved. Anything else — interior
/// whitespace drift, or lines that shifted by differing amounts — is not a
/// reindentation, and [`reindentation`] returns `None` so the caller falls
/// back to the diagnostic.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Reindent {
    pub(super) anchor_base: String,
    pub(super) file_base: String,
}

pub(super) fn leading_whitespace(line: &str) -> &str {
    &line[..line.len() - line.trim_start().len()]
}

/// Decide whether `matched` is `anchor` reindented, and by what.
///
/// Deliberately stricter than [`normalize_whitespace`], which also collapses
/// *interior* runs: an anchor whose interior spacing differs is not text the
/// model merely re-indented, it is text the model got wrong, and silently
/// editing that span would be applying an edit to something other than what was
/// asked for. Blank lines carry no indentation to compare, so they are skipped
/// rather than treated as a mismatch.
pub(super) fn reindentation(matched: &str, anchor: &str) -> Option<Reindent> {
    let matched_lines: Vec<&str> = matched.lines().collect();
    let anchor_lines: Vec<&str> = anchor.lines().collect();
    if matched_lines.len() != anchor_lines.len() {
        return None;
    }
    let mut decided: Option<Reindent> = None;
    for (file_line, anchor_line) in matched_lines.iter().zip(&anchor_lines) {
        // Only the leading run may differ. `trim_end` because a trailing `\r`
        // or trailing spaces are not part of the indentation question, and
        // `canonicalize_line_endings` has already settled the terminator.
        if file_line.trim_start().trim_end() != anchor_line.trim_start().trim_end() {
            return None;
        }
        // A blank line has no indentation to compare. Counting it as a line
        // that moved by nothing makes an ordinary block look like two different
        // shifts, and refuses it.
        if file_line.trim().is_empty() {
            continue;
        }
        let (file_indent, anchor_indent) = (
            leading_whitespace(file_line),
            leading_whitespace(anchor_line),
        );
        match &decided {
            // The first non-blank line fixes the two bases.
            None => {
                decided = Some(Reindent {
                    anchor_base: anchor_indent.to_string(),
                    file_base: file_indent.to_string(),
                });
            }
            // Every later line must sit at the same depth *relative* to its own
            // base as its counterpart does. That is what makes this one
            // reindentation rather than a coincidence of two.
            Some(step) => {
                let anchor_relative = anchor_indent.strip_prefix(step.anchor_base.as_str())?;
                let file_relative = file_indent.strip_prefix(step.file_base.as_str())?;
                if anchor_relative != file_relative {
                    return None;
                }
            }
        }
    }
    decided
}

/// Apply the file's own indentation to the replacement text.
///
/// Without this the auto-apply path would splice the model's indentation into a
/// span the model demonstrably had the indentation wrong for — turning a
/// recovered round trip into a corrupted block, which is worse than the
/// rejection it replaces. Blank lines are left alone: trailing indentation on
/// an otherwise empty line is whitespace noise no formatter wants.
pub(super) fn transfer_indentation(new_text: &str, step: &Reindent) -> Option<String> {
    let mut out = String::with_capacity(new_text.len());
    let mut lines = new_text.split_inclusive('\n');
    for line in lines.by_ref() {
        let (body, terminator) = match line.strip_suffix('\n') {
            Some(body) => (body, "\n"),
            None => (line, ""),
        };
        if body.trim().is_empty() {
            out.push_str(line);
            continue;
        }
        // Every non-blank line must actually sit at or below the anchor's base
        // indentation. One that does not is not part of the block the base was
        // measured from, and guessing there would silently move code between
        // nesting levels.
        out.push_str(&step.file_base);
        out.push_str(body.strip_prefix(step.anchor_base.as_str())?);
        out.push_str(terminator);
    }
    Some(out)
}
