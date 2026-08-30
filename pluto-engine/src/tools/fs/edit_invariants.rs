//! Property sweep for `edit_file`, over (file text × edit batch × ordering).
//!
//! The unit tests in [`super::edit`] each pin one *known* failure. This module
//! covers the space between them, because the defects that actually shipped
//! here were not exotic: they were an ordinary batch on an ordinary file where
//! one hunk interacted with another. Five properties:
//!
//! 1. a valid batch produces exactly what an independent oracle produces;
//! 2. the caller's array order does not affect the result;
//! 3. a batch containing any invalid hunk leaves the file byte-identical;
//! 4. every invalid hunk is named in the one error, not just the first;
//! 5. no input panics — the near-miss probes index a byte-offset map, and a
//!    multi-byte boundary landing wrong there is a panic, not a bad message.
//!
//! Anchors are delimited (`<7>`) so that generated tokens can never be
//! substrings of one another: `T1` inside `T10` would make "occurs once" a
//! property of the generator rather than of the tool.

use std::fs;

use proptest::prelude::*;

/// The context `edit_file` attaches when its blocking worker fails to join —
/// which is how a panic inside the worker reaches the caller.
const WORKER_PANIC: &str = "worker failed";

use tempfile::TempDir;

use crate::tools::ExecutionContext;
use crate::tools::fs::tests::{context, execute};
use crate::tools::fs::{EditFileTool, ReadFileTool};

/// Filler that cannot collide with a `<n>` token or introduce one.
fn filler() -> impl Strategy<Value = String> {
    // Deliberately includes multi-byte characters and a tab: the whitespace
    // normalizer builds a byte-offset map, and ASCII-only filler would never
    // exercise it.
    proptest::collection::vec(
        prop::sample::select(vec![
            "a", "b", " ", "\n", "\t", "  ", "é", "→", "🙂", "\n\n",
        ]),
        0..8,
    )
    .prop_map(|parts| parts.concat())
}

/// A file built from unique `<n>` tokens separated by filler, plus the token
/// ids that are present in it.
fn file_with_tokens() -> impl Strategy<Value = (String, Vec<usize>)> {
    (1usize..12).prop_flat_map(|count| {
        proptest::collection::vec(filler(), count + 1).prop_map(move |fillers| {
            let mut text = String::new();
            let ids: Vec<usize> = (0..count).collect();
            for (index, id) in ids.iter().enumerate() {
                text.push_str(&fillers[index]);
                text.push_str(&format!("<{id}>"));
            }
            text.push_str(&fillers[count]);
            (text, ids)
        })
    })
}

/// The reference implementation: replace each chosen token, one at a time.
///
/// Valid precisely because the tokens are unique and no replacement introduces
/// a token, so the replacements cannot interact — which is the same premise
/// `edit_file` relies on, checked here by a construction simple enough to be
/// obviously right.
fn oracle(text: &str, chosen: &[usize]) -> String {
    let mut out = text.to_string();
    for id in chosen {
        out = out.replace(&format!("<{id}>"), &format!("[{id}]"));
    }
    out
}

fn edits_for(chosen: &[usize]) -> Vec<serde_json::Value> {
    chosen
        .iter()
        .map(|id| serde_json::json!({ "old_text": format!("<{id}>"), "new_text": format!("[{id}]") }))
        .collect()
}

/// A workspace whose limits are large enough that the size cap is never what
/// this sweep is measuring, with the file already read so the freshness gate is
/// satisfied.
fn seeded(text: &str) -> (TempDir, ExecutionContext, std::path::PathBuf) {
    let (root, ctx) = context(1 << 20, 1 << 20);
    let path = root.path().join("subject");
    fs::write(&path, text).unwrap();
    runtime().block_on(async {
        execute(
            &ReadFileTool,
            serde_json::json!({ "absolute_path": path, "force": true }),
            &ctx,
        )
        .await
        .unwrap();
    });
    (root, ctx, path)
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn run_edit(
    ctx: &ExecutionContext,
    path: &std::path::Path,
    edits: Vec<serde_json::Value>,
) -> Result<String, String> {
    runtime().block_on(async {
        execute(
            &EditFileTool,
            serde_json::json!({ "absolute_path": path, "edits": edits }),
            ctx,
        )
        .await
        .map_err(|error| error.to_string())
    })
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: std::env::var("PROPTEST_CASES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(256),
        ..ProptestConfig::default()
    })]

    /// A valid batch matches the oracle exactly, whatever order it arrives in.
    /// Order-independence is property 2 folded in: the shuffled batch is
    /// checked against the same oracle, which knows nothing about ordering.
    #[test]
    fn a_valid_batch_matches_the_oracle_in_any_order(
        (text, ids) in file_with_tokens(),
        mask in proptest::collection::vec(any::<bool>(), 12),
        order in proptest::collection::vec(any::<u16>(), 12),
    ) {
        // A *subset*, because the first version of this property always edited
        // every token: it never covered a batch that leaves parts of the file
        // alone, which is what every real edit does.
        let mut chosen: Vec<usize> = ids
            .iter()
            .copied()
            .filter(|id| mask.get(*id).copied().unwrap_or(false))
            .collect();
        prop_assume!(!chosen.is_empty());
        let expected = oracle(&text, &chosen);

        // A real permutation, not a rotation: rotation preserves relative
        // order, so it could never distinguish "sorted by offset" from "kept
        // in the caller's order".
        chosen.sort_by_key(|id| order.get(*id).copied().unwrap_or(0));

        let (_root, ctx, path) = seeded(&text);
        let report = run_edit(&ctx, &path, edits_for(&chosen));
        prop_assert!(report.is_ok(), "valid batch was refused: {report:?}");
        prop_assert_eq!(fs::read_to_string(&path).unwrap(), expected);
    }

    /// One bad hunk poisons the whole batch and nothing reaches disk. This is
    /// the property the atomic persistence exists for, and the one a future
    /// "apply what we can" optimization would silently break.
    #[test]
    fn a_batch_with_any_invalid_hunk_leaves_the_file_untouched(
        (text, ids) in file_with_tokens(),
        position in 0usize..8,
    ) {
        let (_root, ctx, path) = seeded(&text);
        let before = fs::read(&path).unwrap();

        let mut edits = edits_for(&ids);
        // `<999>` is guaranteed absent: generated ids run to 7.
        let bogus = serde_json::json!({ "old_text": "<999>", "new_text": "x" });
        let at = position.min(edits.len());
        edits.insert(at, bogus);

        let error = run_edit(&ctx, &path, edits).unwrap_err();
        // The index *and* the reason: naming edits[at] proves nothing if the
        // hunk was rejected for something other than its missing anchor.
        prop_assert!(
            error.contains(&format!("edits[{at}]: old_text not found")),
            "{error}"
        );
        prop_assert_eq!(fs::read(&path).unwrap(), before);
    }

    /// Every invalid hunk is reported, not just the first. A batch that reports
    /// one defect per round trip costs one model turn per defect, which is the
    /// cost this tool's aggregated diagnostics exist to avoid.
    ///
    /// Absent anchors only. Overlaps are covered separately below, because this
    /// property as originally written used absent anchors alone and was
    /// therefore blind to overlap reporting being non-exhaustive.
    #[test]
    fn every_invalid_hunk_is_named_in_one_error(
        (text, ids) in file_with_tokens(),
        bogus_count in 1usize..4,
    ) {
        let (_root, ctx, path) = seeded(&text);

        let mut edits = edits_for(&ids);
        let first_bogus = edits.len();
        for n in 0..bogus_count {
            edits.push(serde_json::json!({
                "old_text": format!("<{}>", 900 + n), "new_text": "x"
            }));
        }

        let error = run_edit(&ctx, &path, edits).unwrap_err();
        for n in 0..bogus_count {
            let index = first_bogus + n;
            prop_assert!(
                error.contains(&format!("edits[{index}]: old_text not found")),
                "edits[{index}] missing or misclassified in {error}"
            );
        }
    }

    /// Arbitrary anchors against arbitrary text must never panic. Success and
    /// an ordinary rejection are both acceptable; a panic is not.
    ///
    /// The outcome must be *inspected*, not discarded. A panic inside
    /// `spawn_blocking` surfaces as an ordinary `Err` carrying the worker's
    /// join failure, so `let _ = run_edit(...)` — which is how this was first
    /// written — passes while the worker panics on every case.
    #[test]
    fn arbitrary_anchors_never_panic(
        (text, _ids) in file_with_tokens(),
        old_text in "[a-b <>\\[\\]0-9é→🙂\n\t]{0,24}",
        new_text in "[a-b <>\\[\\]0-9é→🙂\n\t]{0,24}",
    ) {
        let (_root, ctx, path) = seeded(&text);
        let outcome = run_edit(
            &ctx,
            &path,
            vec![serde_json::json!({ "old_text": old_text, "new_text": new_text })],
        );
        if let Err(error) = outcome {
            prop_assert!(
                !error.contains(WORKER_PANIC),
                "the worker panicked rather than reporting: {error}"
            );
        }
    }

    /// The one above is not enough on its own, and the difference matters: a
    /// freely generated anchor almost never matches *uniquely* under whitespace
    /// normalization, so it never reaches the drift branch, and the property
    /// passed unchanged against a deliberately desynced origin map.
    ///
    /// This drives that branch on purpose. Perturbing the file's own whitespace
    /// produces an anchor whose exact match fails and whose normalized match is
    /// unique by construction, so every case walks the origin map across the
    /// generator's multi-byte characters — where an index that is not a `char`
    /// boundary panics the worker instead of reporting a near miss.
    /// Both outcomes of that branch are legitimate now that a uniform
    /// reindentation is applied rather than refused, and which one a given
    /// subject takes depends on whether the generator put whitespace inside a
    /// line or only in front of one. The invariant is not *which*: it is that
    /// the origin map is walked without panicking and that the anchor is never
    /// reported as merely absent, which is what a desynced map produces.
    #[test]
    fn a_whitespace_perturbed_anchor_resolves_or_reports_drift_without_panicking(
        (text, _ids) in file_with_tokens(),
    ) {
        // An all-whitespace file normalizes to nothing, which the probe skips.
        prop_assume!(text.chars().any(|ch| !ch.is_whitespace()));
        let anchor = text.replace('\t', " ").replace(' ', "   ");
        prop_assume!(anchor != text);

        let (_root, ctx, path) = seeded(&text);
        let outcome = run_edit(
            &ctx,
            &path,
            vec![serde_json::json!({ "old_text": anchor, "new_text": "REPLACED" })],
        );

        match outcome {
            Ok(report) => prop_assert!(
                report.contains("whitespace_normalized"),
                "an auto-applied fuzzy match must say so: {report}"
            ),
            Err(error) => {
                prop_assert!(!error.contains(WORKER_PANIC), "the worker panicked: {error}");
                prop_assert!(
                    error.contains("ignoring whitespace"),
                    "expected the drift branch, got: {error}"
                );
            }
        }
    }

    /// The freshness gate holds for every input: an unread file is never
    /// editable, however well-formed the batch is.
    #[test]
    fn an_unread_file_is_never_editable((text, ids) in file_with_tokens()) {
        // Deliberately not `seeded`: no read, so no ledger entry.
        let (_root, ctx) = context(1 << 20, 1 << 20);
        let path = _root.path().join("subject");
        fs::write(&path, &text).unwrap();
        let before = fs::read(&path).unwrap();

        let error = run_edit(&ctx, &path, edits_for(&ids)).unwrap_err();
        prop_assert!(error.contains("has not been read in this session"), "{error}");
        prop_assert_eq!(fs::read(&path).unwrap(), before);
    }
    /// Overlap reporting is exhaustive: every hunk caught in an overlap is
    /// named. `windows(2)` over the sorted spans detected that *an* overlap
    /// existed but reported only adjacent pairs, so a long hunk swallowing two
    /// spans that do not touch each other named one victim and left the caller
    /// to rediscover the other a retry later.
    ///
    /// The geometry is the whole point and is built, not generated. One outer
    /// span with two *disjoint* inner spans:
    ///
    /// ```text
    ///   outer  [0......................20)
    ///   inner1     [3..7)
    ///   inner2                [13..17)
    /// ```
    ///
    /// Sorted by start, the adjacent pairs are outer/inner1 (overlapping, so
    /// reported) and inner1/inner2 (disjoint, so silent) — leaving inner2
    /// unnamed even though `outer` swallows it. Overlapping the inner spans
    /// with each other, as the first version of this test did, makes every pair
    /// adjacent and lets the bug through.
    #[test]
    fn every_hunk_caught_in_an_overlap_is_named((text, _ids) in file_with_tokens()) {
        // Uppercase cannot occur in generated text, so each of these is unique.
        const MARKER: &str = "QQ_AAAA_BBBB_CCCC_DD";
        let subject = format!("{text}\n{MARKER}\n");

        let edits = vec![
            serde_json::json!({ "old_text": MARKER, "new_text": "OUTER" }),
            serde_json::json!({ "old_text": "AAAA", "new_text": "1" }),
            serde_json::json!({ "old_text": "CCCC", "new_text": "2" }),
        ];

        let (_root, ctx, path) = seeded(&subject);
        let before = fs::read(&path).unwrap();
        let error = run_edit(&ctx, &path, edits).unwrap_err();

        for index in 0..3 {
            prop_assert!(
                error.contains(&format!("edits[{index}]")),
                "edits[{index}] went unnamed in: {error}"
            );
        }
        // Named for the right reason: an overlap, not an ambiguous anchor.
        prop_assert!(error.contains("overlap"), "{error}");
        prop_assert_eq!(fs::read(&path).unwrap(), before);
    }

    /// A near miss longer than the echo limit truncates on a character
    /// boundary. This is the same panic class already found once in this
    /// module, so the padding is chosen to put a multi-byte character *across*
    /// byte 400 rather than near it: the first version of this test padded with
    /// a 10-byte unit, so the 400-byte limit always landed on a boundary and
    /// the property passed with the boundary walk deleted.
    #[test]
    fn an_oversized_near_miss_truncates_on_a_character_boundary(pad in 380usize..412) {
        // `pad` ASCII bytes, one space, then two-byte characters: byte 400 sits
        // inside an `é` whenever `400 - (pad + 1)` is odd, which half this
        // range is.
        let subject = format!("{} {}", "x".repeat(pad), "é".repeat(300));
        let anchor = subject.replace(' ', "   ");

        let (_root, ctx, path) = seeded(&subject);
        let error = run_edit(
            &ctx,
            &path,
            vec![serde_json::json!({ "old_text": anchor, "new_text": "REPLACED" })],
        )
        .unwrap_err();

        prop_assert!(error.contains("ignoring whitespace"), "{error}");
        prop_assert!(
            error.contains('\u{2026}'),
            "an oversized echo must be elided: {error}"
        );
        // The echoed span is presented as text to re-anchor on, so the fact
        // that it was cut has to be unmistakable. A bare ellipsis was not: it
        // reads as file content, and an anchor carrying it can never match.
        // This subject is one enormous line, so the mid-line form is the one
        // that must appear.
        prop_assert!(
            error.contains("truncated mid-line"),
            "a mid-line cut must say so: {error}"
        );
        prop_assert!(
            error.contains("marker, not file text"),
            "the truncation marker must disclaim being file content: {error}"
        );
    }

}
