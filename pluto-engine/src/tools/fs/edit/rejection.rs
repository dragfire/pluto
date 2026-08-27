//! Every way an edit is refused, and the one action that fixes each.
//!
//! These used to be invented at three separate sites — the freshness gate, the
//! resolve loop, and the missing-anchor probes — each formatting its own
//! English at the throw site. That is the shape AGENTS.md warns about: one
//! classification spread across three places is three chances to forget one,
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
    /// The anchor is close but not exact.
    ReAnchor,
    /// The anchor is real but matches in more than one place.
    WidenAnchor,
    /// The batch is malformed independent of the file.
    FixBatch,
}

impl Recovery {
    fn instruction(self) -> &'static str {
        match self {
            Recovery::ReRead => "Call read_file on it before editing.",
            Recovery::ReReadWhole => {
                "Call read_file with include_metadata: true before editing — a read that stopped \
                 short of the end of the file, whether ranged or cut off by the output budget, \
                 records nothing, so repeating it will not help."
            }
            Recovery::DropHunk => "Omit this hunk and retry the rest.",
            Recovery::ReAnchor => "Re-anchor on the text above.",
            Recovery::WidenAnchor => "Extend old_text with surrounding context until it is unique.",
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
    /// One arm per variant, no catch-all: adding a rejection is a compile error
    /// until its recovery is stated.
    pub(super) fn recovery(&self) -> Recovery {
        match self {
            Rejection::NeverRead => Recovery::ReReadWhole,
            Rejection::Stale { .. } | Rejection::Absent { .. } => Recovery::ReRead,
            Rejection::AlreadyApplied { .. } | Rejection::NoOpHunk { .. } => Recovery::DropHunk,
            Rejection::WhitespaceDrift { .. } => Recovery::ReAnchor,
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
            Rejection::Ambiguous { index, occurrences } => {
                format!("edits[{index}]: old_text occurs {occurrences} times")
            }
            // No hedge about the file possibly having moved: reaching this
            // variant means the freshness gate already matched the on-disk
            // digest against what the session read, so the file provably holds
            // the bytes the model was shown. The anchor is simply wrong.
            Rejection::Absent { index } => format!(
                "edits[{index}]: old_text not found in {path}. The file is unchanged since this \
                 session read it, so the anchor does not match its actual content"
            ),
            Rejection::Overlap { first, second } => {
                format!("edits[{first}] and edits[{second}] overlap")
            }
        }
    }

    pub(super) fn render(&self, target: &Path) -> String {
        format!(
            "{}. {}",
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
            },
            Rejection::Absent { index: 5 },
            Rejection::Overlap {
                first: 6,
                second: 7,
            },
        ];
        for rejection in all {
            let rendered = rejection.render(Path::new("/w/f"));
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
        }
        .render(Path::new("/w/f"));
        assert!(rendered.contains("edits[4]"), "{rendered}");
        assert!(rendered.contains("occurs 3 times"), "{rendered}");
    }
}
