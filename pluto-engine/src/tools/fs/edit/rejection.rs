//! Every way an edit is refused, and the one action that fixes each.
//!
//! These used to be invented at three separate sites — the freshness gate, the
//! resolve loop, and the missing-anchor probes — each formatting its own
//! English at the throw site. One classification spread across three places
//! is three chances to forget one,
//! and it is how the tool ended up telling a model "the file may have changed"
//! about a file it had just proven unchanged.
//!
//! Two closed enums, both matched exhaustively and neither with a `_` arm, so a
//! new rejection cannot compile without stating what the caller should do about
//! it.

use std::path::Path;

/// The single action that resolves a rejection.
///
/// This exists to be *rendered*: each variant owns one imperative sentence,
/// written once here instead of once per rejection site. That is its consumer —
/// there is deliberately no machine-readable tag emitted alongside it, because
/// nothing auto-retries yet and an unconsumed field is the speculative layer
/// this codebase has deleted twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Recovery {
    /// The session's view of the file is missing or stale.
    ReRead,
    /// The session holds nothing at all for the file. Reads of it may well
    /// have happened — ranged ones, or ones cut short by the output budget,
    /// neither of which reaches end-of-file and so neither of which records a
    /// revision. Kept separate from [`Recovery::ReRead`] because that
    /// instruction is a loop here: repeating the read that established nothing
    /// establishes nothing again.
    ReReadWhole,
    /// This hunk's work is already in the file; the batch is otherwise fine.
    DropHunk,
    /// Re-read, but the plain instruction is a dead end here.
    ///
    /// `read_file` suppresses the content of a file this session has already
    /// read and that has not changed, telling the caller to pass `force: true`.
    /// [`Rejection::Absent`] fires precisely when the file is unchanged, so
    /// "call read_file on it" sent the model into a loop against our own
    /// deduplication — three reads in one observed session before it worked out
    /// `force` for itself. The rejection knows the file is unchanged; it should
    /// spend that knowledge here.
    ReReadForce,
    /// The anchor is close but not exact.
    ReAnchor,
    /// The anchor differs from the file only in characters that render
    /// identically, so re-reading cannot show the model the difference.
    RetypeAnchor,
    /// The anchor is real but matches in more than one place. Two ways out,
    /// and the second is usually the right one for a rename — widening an
    /// anchor per call site is the work `replace_all` exists to remove.
    WidenAnchor,
    /// The batch is malformed independent of the file.
    FixBatch,
}

impl Recovery {
    fn instruction(self) -> &'static str {
        match self {
            Recovery::ReRead => "Call read_file on it before editing.",
            Recovery::ReReadForce => {
                "Call read_file with force: true on it — this session has already read this file \
                 and it has not changed, so an ordinary read reports it unchanged and returns no \
                 content, which cannot show you why the anchor missed."
            }
            Recovery::ReReadWhole => {
                "Call read_file with include_metadata: true before editing — a read that stopped \
                 short of the end of the file, whether ranged or cut off by the output budget, \
                 records nothing, so repeating it will not help."
            }
            Recovery::DropHunk => "Omit this hunk and retry the rest.",
            Recovery::ReAnchor => "Re-anchor on the text above.",
            // Not "retype your anchor": when the file is the side carrying the
            // look-alike, the anchor is already correct and retyping it changes
            // nothing. Copying the file's bytes is the reliable move either way
            // — but saying so without saying *how* is a dead end, because this
            // rejection only fires on an unchanged file and a plain read of one
            // returns no content. A live session read the advice, called
            // read_file, was told the file was unchanged, and abandoned
            // edit_file for write_file.
            Recovery::RetypeAnchor => {
                "Call read_file with force: true and copy old_text verbatim from the bytes it \
                 returns rather than retyping it — an ordinary read reports this file unchanged \
                 and returns no content, so it cannot give you the character. Or anchor on a \
                 nearby span containing none of the characters listed."
            }
            // Names the ranged read specifically. Widening an anchor means
            // seeing the lines around it, and this rejection reports the line
            // numbers, but a plain read of an unchanged file returns nothing —
            // `start_line`/`end_line` is the form that still returns content.
            Recovery::WidenAnchor => {
                "Either set replace_all: true on this hunk to replace every occurrence, or \
                 extend old_text with surrounding context until it is unique — read_file with \
                 start_line and end_line around the lines above returns that context even though \
                 the file is unchanged."
            }
            Recovery::FixBatch => "Correct the batch and retry.",
        }
    }
}

/// Why an edit was refused.
///
/// The first two are whole-call rejections decided before any hunk is resolved;
/// the rest name an offending `edits[index]` and are collected so that every
/// invalid entry can be corrected in one retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Rejection {
    NeverRead,
    Stale {
        read: String,
        found: String,
    },
    EmptyAnchor {
        index: usize,
    },
    NoOpHunk {
        index: usize,
    },
    AlreadyApplied {
        index: usize,
        line: usize,
    },
    WhitespaceDrift {
        index: usize,
        first_line: usize,
        last_line: usize,
        actual: String,
    },
    Ambiguous {
        index: usize,
        occurrences: usize,
        /// 1-based lines of the first [`OCCURRENCE_ECHO_LIMIT`] matches. A bare
        /// count tells a model to widen its anchor without telling it *where*
        /// the collisions are, so it widens by guessing and re-collides.
        lines: Vec<usize>,
    },
    /// The anchor's first line exists exactly once, but the block around it
    /// does not match even ignoring whitespace. Strictly more informative than
    /// [`Rejection::Absent`]: the model gets the real surrounding text back.
    PartialAnchor {
        index: usize,
        first_line: usize,
        last_line: usize,
        actual: String,
    },
    /// The anchor matches uniquely once confusable and invisible characters are
    /// folded. The bare "not found" is actively misleading here: the anchor and
    /// the file *look* identical, so re-reading the file teaches the model
    /// nothing and it re-sends the same bytes. Naming the codepoints is the
    /// only thing that can break the loop.
    Confusable {
        index: usize,
        first_line: usize,
        /// Human-readable codepoint pairs, e.g. `U+00A0 where the file has
        /// U+0020`. Capped by the caller.
        differences: Vec<String>,
    },
    Absent {
        index: usize,
    },
    Overlap {
        first: usize,
        second: usize,
    },
}

impl Rejection {
    /// A stable, low-cardinality name for telemetry.
    ///
    /// Separate from `describe`, which interpolates paths and line numbers and
    /// so is useless as a metric label. Exhaustive for the same reason
    /// [`Rejection::recovery`] is: a new variant must be given a name rather
    /// than silently joining an `other` bucket that nobody can act on.
    pub(super) fn kind(&self) -> &'static str {
        match self {
            Rejection::NeverRead => "never_read",
            Rejection::Stale { .. } => "stale",
            Rejection::EmptyAnchor { .. } => "empty_anchor",
            Rejection::NoOpHunk { .. } => "no_op_hunk",
            Rejection::AlreadyApplied { .. } => "already_applied",
            Rejection::WhitespaceDrift { .. } => "whitespace_drift",
            Rejection::Ambiguous { .. } => "ambiguous",
            Rejection::PartialAnchor { .. } => "partial_anchor",
            Rejection::Absent { .. } => "absent",
            Rejection::Overlap { .. } => "overlap",
            Rejection::Confusable { .. } => "confusable",
        }
    }

    /// One arm per variant, no catch-all: adding a rejection is a compile error
    /// until its recovery is stated.
    pub(super) fn recovery(&self) -> Recovery {
        match self {
            Rejection::NeverRead => Recovery::ReReadWhole,
            // Split deliberately. `Stale` means the file *did* change, so an
            // ordinary read returns the new content and `force` would be noise.
            // `Absent` means it did not, which is exactly when a plain read
            // returns nothing.
            Rejection::Stale { .. } => Recovery::ReRead,
            Rejection::Absent { .. } => Recovery::ReReadForce,
            Rejection::AlreadyApplied { .. } | Rejection::NoOpHunk { .. } => Recovery::DropHunk,
            Rejection::WhitespaceDrift { .. } | Rejection::PartialAnchor { .. } => {
                Recovery::ReAnchor
            }
            // Not `ReAnchor`: that says "re-anchor on the text above", and the
            // text above is a list of codepoints, not file content.
            Rejection::Confusable { .. } => Recovery::RetypeAnchor,
            Rejection::Ambiguous { .. } => Recovery::WidenAnchor,
            Rejection::EmptyAnchor { .. } | Rejection::Overlap { .. } => Recovery::FixBatch,
        }
    }

    /// The description, minus the recovery sentence [`render`] appends.
    ///
    /// [`render`]: Self::render
    fn describe(&self, target: &Path) -> String {
        let path = target.display();
        match self {
            Rejection::NeverRead => format!(
                "{path} has not been read in this session — either it was never read, or every \
                 read of it stopped before the end of the file (a ranged read, or one cut off \
                 by the output budget), which shows content but establishes nothing about the \
                 file's revision — so its anchors cannot be trusted (or pass expected_sha256 if \
                 you already know its digest); edit_file captured the current revision while \
                 checking, so retry this edit if you already know the anchor"
            ),
            Rejection::Stale { read, found } => format!(
                "{path} changed since this session read it (read sha256 {}, found {}), so the \
                 anchors describe bytes that are gone",
                short(read),
                short(found)
            ),
            Rejection::EmptyAnchor { index } => {
                format!("edits[{index}]: old_text must not be empty")
            }
            Rejection::NoOpHunk { index } => format!(
                "edits[{index}]: old_text and new_text must differ (a hunk that is already \
                 applied should be omitted, not re-sent unchanged)"
            ),
            Rejection::AlreadyApplied { index, line } => format!(
                "edits[{index}]: old_text not found in {path}, but new_text is already present \
                 at line {line} — this hunk appears to be already applied"
            ),
            Rejection::WhitespaceDrift {
                index,
                first_line,
                last_line,
                actual,
            } => format!(
                "edits[{index}]: old_text not found in {path} exactly, but it matches lines \
                 {first_line}–{last_line} ignoring whitespace. The file actually reads:\n{actual}"
            ),
            Rejection::Ambiguous {
                index,
                occurrences,
                lines,
            } => {
                let listed = lines
                    .iter()
                    .map(usize::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                let remainder = occurrences.saturating_sub(lines.len());
                let more = if remainder == 0 {
                    String::new()
                } else {
                    format!(" and {remainder} more")
                };
                format!(
                    "edits[{index}]: old_text occurs {occurrences} times in {path}, at lines \
                     {listed}{more}"
                )
            }
            Rejection::PartialAnchor {
                index,
                first_line,
                last_line,
                actual,
            } => format!(
                "edits[{index}]: old_text not found in {path}, but its first non-blank line \
                 occurs exactly once, at line {first_line}. Lines {first_line}–{last_line} \
                 actually read:\n{actual}"
            ),
            // No hedge about the file possibly having moved: reaching this
            // variant means the freshness gate already matched the on-disk
            // digest against what the session read, so the file provably holds
            // the bytes the model was shown. The anchor is simply wrong.
            Rejection::Absent { index } => format!(
                "edits[{index}]: old_text not found in {path}. The file is unchanged since this \
                 session read it, so the anchor does not match its actual content"
            ),
            Rejection::Confusable {
                index,
                first_line,
                differences,
            } => format!(
                "edits[{index}]: old_text not found in {path}, but it matches line {first_line} \
                 once look-alike characters are folded: {}. These render identically, so the \
                 anchor and the file look the same on screen and re-reading will not show you \
                 the difference",
                differences.join("; ")
            ),
            Rejection::Overlap { first, second } => {
                format!("edits[{first}] and edits[{second}] overlap")
            }
        }
    }

    /// Whether the "you only ever saw a window of this file" note is relevant.
    ///
    /// Only the anchor-matching rejections: a model that saw a window cannot
    /// know whether its anchor collides with, or is missing from, the bytes it
    /// was never shown. A malformed batch or a stale digest is not about that.
    fn is_about_matching(&self) -> bool {
        match self {
            Rejection::Ambiguous { .. }
            | Rejection::Absent { .. }
            | Rejection::PartialAnchor { .. } => true,
            // The anchor was located, and what is wrong with it is visible in
            // the message. What was outside the window is irrelevant.
            Rejection::Confusable { .. } => false,
            Rejection::NeverRead
            | Rejection::Stale { .. }
            | Rejection::EmptyAnchor { .. }
            | Rejection::NoOpHunk { .. }
            | Rejection::AlreadyApplied { .. }
            | Rejection::WhitespaceDrift { .. }
            | Rejection::Overlap { .. } => false,
        }
    }

    /// `window_only` says the session pinned this file's revision without ever
    /// being shown its bytes (a ranged read that reached end-of-file). That is
    /// enough to authorize the edit — see `trust.rs` — but it changes what an
    /// anchor failure means, so the note is appended rather than the edit being
    /// refused.
    pub(super) fn render(&self, target: &Path, window_only: bool) -> String {
        let note = if window_only && self.is_about_matching() {
            " This file was read as a window only; text outside it was never shown to you."
        } else {
            ""
        };
        format!(
            "{}.{note} {}",
            self.describe(target),
            self.recovery().instruction()
        )
    }
}

/// Digests are 64 hexadecimal characters; a prefix identifies one well enough
/// to compare by eye without burning a line of the model's context.
fn short(digest: &str) -> &str {
    let end = digest
        .char_indices()
        .nth(12)
        .map_or(digest.len(), |(index, _)| index);
    &digest[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The recovery is the actionable half of every message, so no rejection
    /// may render without one. Exhaustiveness is enforced by the compiler in
    /// `recovery`; this checks the rendering actually carries it through.
    #[test]
    fn every_rejection_renders_its_recovery_instruction() {
        let all = [
            Rejection::NeverRead,
            Rejection::Stale {
                read: "a".repeat(64),
                found: "b".repeat(64),
            },
            Rejection::EmptyAnchor { index: 0 },
            Rejection::NoOpHunk { index: 1 },
            Rejection::AlreadyApplied { index: 2, line: 7 },
            Rejection::WhitespaceDrift {
                index: 3,
                first_line: 4,
                last_line: 5,
                actual: "x".to_string(),
            },
            Rejection::Ambiguous {
                index: 4,
                occurrences: 3,
                lines: vec![1, 2, 3],
            },
            Rejection::PartialAnchor {
                index: 8,
                first_line: 9,
                last_line: 11,
                actual: "y".to_string(),
            },
            Rejection::Absent { index: 5 },
            Rejection::Overlap {
                first: 6,
                second: 7,
            },
        ];
        for rejection in all {
            let rendered = rejection.render(Path::new("/w/f"), false);
            let instruction = rejection.recovery().instruction();
            assert!(
                rendered.ends_with(instruction),
                "{rejection:?} rendered without its recovery: {rendered}"
            );
        }
    }

    /// A short digest is a display convenience, not a place to panic: the value
    /// is validated as 64 hex characters upstream, but this must stay total if
    /// that ever loosens.
    #[test]
    fn shortening_a_digest_is_total() {
        assert_eq!(short(&"a".repeat(64)), "aaaaaaaaaaaa");
        assert_eq!(short("abc"), "abc");
        assert_eq!(short(""), "");
    }

    #[test]
    fn indexed_rejections_name_their_hunk() {
        let rendered = Rejection::Ambiguous {
            index: 4,
            occurrences: 3,
            lines: vec![2, 9, 40],
        }
        .render(Path::new("/w/f"), false);
        assert!(rendered.contains("edits[4]"), "{rendered}");
        assert!(rendered.contains("occurs 3 times"), "{rendered}");
        assert!(rendered.contains("at lines 2, 9, 40"), "{rendered}");
        assert!(!rendered.contains("more"), "{rendered}");
    }

    /// A capped list must say how many it did not name, or the model reads the
    /// list as exhaustive and widens against the wrong sites.
    #[test]
    fn a_capped_occurrence_list_states_the_remainder() {
        let rendered = Rejection::Ambiguous {
            index: 0,
            occurrences: 12,
            lines: vec![1, 2, 3, 4, 5],
        }
        .render(Path::new("/w/f"), false);
        assert!(rendered.contains("occurs 12 times"), "{rendered}");
        assert!(rendered.contains("and 7 more"), "{rendered}");
    }

    /// The note is about anchors, so it may not attach to rejections that have
    /// nothing to do with matching text against the file.
    #[test]
    fn the_window_only_note_attaches_only_to_matching_rejections() {
        let path = Path::new("/w/f");
        let note = "read as a window only";
        assert!(
            Rejection::Absent { index: 0 }
                .render(path, true)
                .contains(note),
            "an absent anchor is exactly when the unseen bytes matter"
        );
        assert!(
            !Rejection::Absent { index: 0 }
                .render(path, false)
                .contains(note)
        );
        assert!(
            !Rejection::Overlap {
                first: 0,
                second: 1
            }
            .render(path, true)
            .contains(note),
            "an overlapping batch is malformed regardless of what was read"
        );
    }
}
