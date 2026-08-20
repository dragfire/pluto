//! Unified diffs for file mutations.
//!
//! `write_file` and `edit_file` return the diff of what they changed as part of
//! their tool result, so the model sees the effect of its own edit and the CLI
//! can render it as a colored diff instead of an opaque JSON blob.

use similar::{ChangeTag, TextDiff};

/// Unchanged lines kept on each side of a change.
const CONTEXT_LINES: usize = 3;

/// Hard cap on rendered diff lines. A diff is a *confirmation* of an edit, not
/// a transport for file content: past this point the tail is dropped and
/// `truncated` is set rather than spending unbounded context on it.
const MAX_DIFF_LINES: usize = 160;

/// Inputs above this size skip diffing entirely — the line-level LCS is
/// quadratic in the worst case and the result would be truncated anyway.
///
/// [`session_changes`](`super::session_changes`) reuses the same cap as the
/// per-path session floor, so a hedged baseline and the diff that operates on
/// it are bounded by one number.
pub const MAX_DIFF_INPUT_BYTES: usize = 512 * 1024;

/// A rendered unified diff plus its line statistics.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FileDiff {
    /// Unified diff hunks (`@@` headers plus ` `/`-`/`+` lines), without the
    /// `---`/`+++` file header: the caller already reports the path.
    pub text: String,
    /// Total inserted lines, counted over the whole diff even when `text` is
    /// truncated.
    pub lines_added: usize,
    /// Total deleted lines, counted over the whole diff even when `text` is
    /// truncated.
    pub lines_removed: usize,
    /// Whether `text` omits hunks that `lines_added`/`lines_removed` still count.
    pub truncated: bool,
}

/// Diff `old` against `new` as unified hunks with [`CONTEXT_LINES`] of context.
///
/// Oversized inputs (see [`MAX_DIFF_INPUT_BYTES`]) return an empty `text` with
/// `truncated` set and the two side line counts as the statistics — the honest
/// summary of "this file was replaced wholesale" without paying for the LCS.
pub fn unified_diff(old: &str, new: &str) -> FileDiff {
    if old.len() > MAX_DIFF_INPUT_BYTES || new.len() > MAX_DIFF_INPUT_BYTES {
        return FileDiff {
            text: String::new(),
            lines_added: new.lines().count(),
            lines_removed: old.lines().count(),
            truncated: true,
        };
    }

    let diff = TextDiff::from_lines(old, new);
    let mut result = FileDiff::default();
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Insert => result.lines_added += 1,
            ChangeTag::Delete => result.lines_removed += 1,
            ChangeTag::Equal => {}
        }
    }

    let mut rendered = 0usize;
    'groups: for group in diff.grouped_ops(CONTEXT_LINES) {
        let (Some(first), Some(last)) = (group.first(), group.last()) else {
            continue;
        };
        let old_start = first.old_range().start;
        let new_start = first.new_range().start;
        push_line(
            &mut result.text,
            &format!(
                "@@ -{},{} +{},{} @@",
                old_start + 1,
                last.old_range().end - old_start,
                new_start + 1,
                last.new_range().end - new_start
            ),
        );
        rendered += 1;
        for op in &group {
            for change in diff.iter_changes(op) {
                if rendered >= MAX_DIFF_LINES {
                    result.truncated = true;
                    break 'groups;
                }
                let sign = match change.tag() {
                    ChangeTag::Delete => '-',
                    ChangeTag::Insert => '+',
                    ChangeTag::Equal => ' ',
                };
                push_line(
                    &mut result.text,
                    &format!("{sign}{}", change.value().trim_end_matches('\n')),
                );
                rendered += 1;
            }
        }
    }
    result
}

fn push_line(text: &mut String, line: &str) {
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(line);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_hunk_header_signs_and_counts() {
        let diff = unified_diff("a\nb\nc\n", "a\nB\nc\nd\n");
        assert_eq!(diff.lines_removed, 1);
        assert_eq!(diff.lines_added, 2);
        assert!(!diff.truncated);
        assert_eq!(diff.text, "@@ -1,3 +1,4 @@\n a\n-b\n+B\n c\n+d".to_string());
    }

    #[test]
    fn creation_diff_is_all_insertions() {
        let diff = unified_diff("", "one\ntwo\n");
        assert_eq!((diff.lines_added, diff.lines_removed), (2, 0));
        assert!(diff.text.contains("+one"));
        assert!(diff.text.contains("+two"));
    }

    #[test]
    fn identical_input_produces_no_hunks() {
        assert_eq!(unified_diff("same\n", "same\n"), FileDiff::default());
    }

    #[test]
    fn distant_changes_produce_separate_hunks() {
        let old: String = (0..40).map(|i| format!("line{i}\n")).collect();
        let new = old
            .replace("line1\n", "LINE1\n")
            .replace("line38\n", "LINE38\n");
        let diff = unified_diff(&old, &new);
        assert_eq!(diff.text.matches("@@ ").count(), 2);
        // The 33 untouched lines between the hunks are not carried.
        assert!(!diff.text.contains("line20"));
    }

    #[test]
    fn large_diffs_truncate_text_but_not_statistics() {
        let old: String = (0..MAX_DIFF_LINES * 2).map(|i| format!("{i}\n")).collect();
        let new: String = (0..MAX_DIFF_LINES * 2)
            .map(|i| format!("changed{i}\n"))
            .collect();
        let diff = unified_diff(&old, &new);
        assert!(diff.truncated);
        assert!(diff.text.lines().count() <= MAX_DIFF_LINES);
        assert_eq!(diff.lines_added, MAX_DIFF_LINES * 2);
        assert_eq!(diff.lines_removed, MAX_DIFF_LINES * 2);
    }

    #[test]
    fn oversized_input_skips_the_diff_and_reports_side_counts() {
        let old = "x\n".repeat(MAX_DIFF_INPUT_BYTES);
        let diff = unified_diff(&old, "y\n");
        assert!(diff.truncated);
        assert!(diff.text.is_empty());
        assert_eq!(
            (diff.lines_added, diff.lines_removed),
            (1, MAX_DIFF_INPUT_BYTES)
        );
    }
}
