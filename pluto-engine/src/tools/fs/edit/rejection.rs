//! Edit rejections and the recovery instruction for each.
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
    /// The anchor needs to be matched against current content.
    ReRead,
    /// This hunk's work is already in the file; the batch is otherwise fine.
    DropHunk,
    /// The anchor is close but not exact.
    ReAnchor,
    /// The anchor differs only in characters that render identically.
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
            Recovery::ReRead => "Read the file again, then anchor on its current content.",
            Recovery::DropHunk => "Omit this hunk and retry the rest.",
            Recovery::ReAnchor => "Re-anchor on the text above.",
            Recovery::RetypeAnchor => {
                "Read the file again and copy old_text verbatim from its content, or anchor on a \
                 nearby span containing none of the characters listed."
            }
            Recovery::WidenAnchor => {
                "Either set replace_all: true on this hunk to replace every occurrence, or \
                 extend old_text with surrounding context until it is unique — read_file with \
                 start_line and end_line around the lines above returns that context."
            }
            Recovery::FixBatch => "Correct the batch and retry.",
        }
    }
}

/// Why an edit was refused.
///
/// Hunk-level failures name an offending `edits[index]` and are collected so
/// that every invalid entry can be corrected in one retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Rejection {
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
    /// folded. Naming the codepoints helps the model distinguish the text.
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
            Rejection::Absent { .. } => Recovery::ReRead,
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
    fn describe(&self, target: &Path, known_matches: Option<bool>) -> String {
        let path = target.display();
        match self {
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
            Rejection::Absent { index } => {
                let state = match known_matches {
                    Some(true) => " The file is unchanged since this session last read or wrote it",
                    Some(false) => " The file changed since this session last read or wrote it",
                    None => "",
                };
                format!("edits[{index}]: old_text not found in {path}.{state}")
            }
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

    pub(super) fn render(&self, target: &Path, known_matches: Option<bool>) -> String {
        format!(
            "{}. {}",
            self.describe(target, known_matches),
            self.recovery().instruction()
        )
    }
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
            let rendered = rejection.render(Path::new("/w/f"), None);
            let instruction = rejection.recovery().instruction();
            assert!(
                rendered.ends_with(instruction),
                "{rejection:?} rendered without its recovery: {rendered}"
            );
        }
    }

    #[test]
    fn indexed_rejections_name_their_hunk() {
        let rendered = Rejection::Ambiguous {
            index: 4,
            occurrences: 3,
            lines: vec![2, 9, 40],
        }
        .render(Path::new("/w/f"), None);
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
        .render(Path::new("/w/f"), None);
        assert!(rendered.contains("occurs 12 times"), "{rendered}");
        assert!(rendered.contains("and 7 more"), "{rendered}");
    }

    #[test]
    fn absent_anchor_reports_known_revision_state_and_read_recovery() {
        let path = Path::new("/w/f");
        let unchanged = Rejection::Absent { index: 0 }.render(path, Some(true));
        assert!(unchanged.contains("unchanged since this session last read or wrote it"));
        assert!(unchanged.contains("Read the file again"));
        assert!(!unchanged.contains(".."), "{unchanged}");
        assert!(!unchanged.contains("force"));

        let changed = Rejection::Absent { index: 0 }.render(path, Some(false));
        assert!(changed.contains("changed since this session last read or wrote it"));
        assert!(!changed.contains(".."), "{changed}");

        let unread = Rejection::Absent { index: 0 }.render(path, None);
        assert!(!unread.contains("changed since"));
        assert!(!unread.contains("unchanged since"));
    }
}
