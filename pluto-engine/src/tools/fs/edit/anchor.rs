//! Why an anchor did not match, and what a match resolves to.
//!
//! These probe the file to *classify* a failure; rendering the classification
//! is `rejection`'s job, and this module never formats a message itself. It
//! consumes `text` and `confusable` and produces a typed `Rejection`.

use std::borrow::Cow;

use super::confusable::{describe_confusable_differences, fold_confusables};
use super::text::{DriftedMatch, elide, line_of, locate_drifted_anchor};

use crate::tools::fs::edit::rejection::Rejection;

/// Occurrence line numbers echoed back on an ambiguous anchor. A one-line
/// anchor can match hundreds of times; the first few are what a model needs to
/// see the shape of the collision, and the count still states the rest.
pub(super) const OCCURRENCE_ECHO_LIMIT: usize = 5;

/// Probe for an anchor that differs from the file only in characters that
/// render identically.
///
/// This failure is uniquely unrecoverable without help: every other rejection
/// can be resolved by re-reading the file, but here the anchor and the file
/// *look* the same, so a model re-reads, sees no difference, and re-sends the
/// same bytes. Naming the codepoints is the only escape.
pub(super) fn explain_confusable_anchor(
    text: &str,
    old_text: &str,
    index: usize,
) -> Option<Rejection> {
    let (folded_old, _) = fold_confusables(old_text);
    let (folded_text, origins) = fold_confusables(text);
    // Neither side carries a look-alike, so folding changed nothing and a
    // fold-match would just be the exact match the caller already ruled out.
    //
    // Testing *both* sides is the whole point. An earlier version tested only
    // the anchor and returned here whenever the anchor was clean — which is the
    // common case, not the rare one: models type ASCII, and it is files that
    // acquire non-breaking spaces and curly quotes from editors, documentation,
    // and paste. A live session hit exactly that, got a bare "not found", and
    // spent six turns guessing at the whitespace.
    if folded_old == old_text && folded_text == text {
        return None;
    }
    let mut hits = folded_text.match_indices(&folded_old);
    let (at, _) = hits.next()?;
    if hits.next().is_some() {
        return None;
    }
    // Mapped back through `origins`, not measured on the folded text: dropping
    // a zero-width character shifts every offset after it, so the folded
    // offsets are not the file's.
    let from = origins[at];
    let to = origins
        .get(at + folded_old.len())
        .copied()
        .unwrap_or(text.len());
    Some(Rejection::Confusable {
        index,
        first_line: line_of(text, from),
        differences: describe_confusable_differences(old_text, &text[from..to]),
    })
}

/// Explain a zero-match anchor. The bare "not found" is a shrug: it cannot tell
/// an already-applied hunk from reindented context from text that is genuinely
/// gone, and a model that cannot tell them apart re-guesses instead of
/// recovering. Probe the two recoverable causes before falling back.
pub(super) fn explain_missing_anchor(
    text: &str,
    old_text: &str,
    new_text: &str,
    index: usize,
) -> Rejection {
    // Drift is probed first, ahead of the already-applied probe below, because
    // when both would fire it is the strictly more informative answer: it names
    // an exact span and echoes real file text to re-anchor on, where
    // already-applied only asserts a conclusion. Probing the other way round
    // reports a merely reindented deletion hunk as applied.
    if let Some(DriftedMatch { from, to }) = locate_drifted_anchor(text, old_text) {
        // Counted from the matched span rather than probed at `to - 1`,
        // which is an arbitrary byte and lands inside a multi-byte
        // character often enough that a one-line file containing `é` was
        // enough to panic the worker. A trailing newline belongs to the
        // line the match ends on, not to the next one.
        let matched = &text[from..to];
        let first_line = line_of(text, from);
        let last_line = first_line
            + matched
                .strip_suffix('\n')
                .unwrap_or(matched)
                .matches('\n')
                .count();
        return Rejection::WhitespaceDrift {
            index,
            first_line,
            last_line,
            actual: elide(matched),
        };
    }

    // An occurrence of `new_text` that is also contained in `old_text` proves
    // nothing: for a deletion hunk — `new_text` a substring of `old_text` —
    // that string is still sitting in the *unedited* file at the anchor site,
    // exactly once. Reporting "already applied" there tells a model its work
    // landed when nothing was written, and the stated recovery is to drop the
    // hunk. Guard on containment and fall through instead.
    //
    // The empty-`new_text` case is already safe and must stay so:
    // `"".match_indices("")` yields a match at every position, so the second
    // `next()` is `Some` and the probe declines. Special-casing empty
    // `new_text` would reintroduce exactly the defect this guard removes.
    if !old_text.contains(new_text) {
        let mut applied = text.match_indices(new_text);
        if let Some((at, _)) = applied.next()
            && applied.next().is_none()
        {
            return Rejection::AlreadyApplied {
                index,
                line: line_of(text, at),
            };
        }
    }

    // Ahead of the partial-anchor probe: both can fire on the same anchor, and
    // this one names the actual cause where that one only says "the block
    // around your first line differs" — which, for a difference the model
    // cannot see, sends it re-reading to no purpose.
    if let Some(confusable) = explain_confusable_anchor(text, old_text, index) {
        return confusable;
    }

    if let Some(partial) = explain_partial_anchor(text, old_text, index) {
        return partial;
    }

    Rejection::Absent { index }
}

/// Last resort before the bare "not found": if the anchor's first meaningful
/// line still exists uniquely, the model is looking at the right place with the
/// wrong text, and echoing what is actually there is what lets it re-anchor.
/// Zero or several occurrences prove nothing, so `Absent` stands.
pub(super) fn explain_partial_anchor(
    text: &str,
    old_text: &str,
    index: usize,
) -> Option<Rejection> {
    // Leading blank lines are skipped to find the needle, so the count of what
    // remains has to be skipped past too. Counting all of `old_text`'s lines
    // overshot the echoed span by exactly the number of blanks dropped here,
    // and the message called the needle "its first line" when it was not.
    let mut remaining = old_text.lines().skip_while(|line| line.trim().is_empty());
    let needle = remaining.next().map(str::trim)?;
    let span = 1 + remaining.count();
    let mut hits = text
        .lines()
        .enumerate()
        .filter(|(_, line)| line.trim() == needle);
    let (first_index, _) = hits.next()?;
    if hits.next().is_some() {
        return None;
    }
    // Echo as many lines as the anchor claimed from the needle on, so the model
    // sees the whole region it was wrong about rather than one line of it.
    let actual = text
        .lines()
        .skip(first_index)
        .take(span)
        .collect::<Vec<_>>()
        .join("\n");
    let first_line = first_index + 1;
    Some(Rejection::PartialAnchor {
        index,
        first_line,
        // Clamped to the file: an anchor may claim more lines than remain.
        last_line: first_line + actual.lines().count().saturating_sub(1),
        actual: elide(&actual),
    })
}

/// One hunk's match: the byte range it claims and what replaces it.
///
/// A named struct rather than the `(usize, usize, Cow<str>, usize)` this was:
/// the overlap scan reads four fields of two spans at once, and `span.3` versus
/// `other.0` is unreadable at exactly the point where confusing an offset for a
/// batch index silently mis-reports which hunks collided.
///
/// One `replace_all` hunk produces several of these, all carrying the same
/// `edit_index` — which is why the reusable-hunk list dedups.
#[derive(Debug)]
pub(super) struct ResolvedSpan<'a> {
    /// Byte offset where the match starts, in the canonicalized text.
    pub(super) start: usize,
    /// Byte offset one past its end.
    pub(super) end: usize,
    /// The text to splice in, owned only when line-ending canonicalization
    /// rewrote it.
    pub(super) replacement: Cow<'a, str>,
    /// Which entry of the caller's `edits` array produced this span.
    pub(super) edit_index: usize,
}
