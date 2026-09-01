//! Named guards for defects that shipped, or that the stateful sweep found.
//!
//! The sweep in [`super::model_invariants`] is *how* these were found; each
//! test here records *what* is guarded, so a future reader sees the defect
//! stated rather than inferring it from a generated sequence. Both are kept.

use std::path::Path;

use crate::tools::fs::tests::{context, execute};
use crate::tools::fs::{EditFileTool, ReadFileTool, WriteFileTool};
use crate::tools::{ExecutionContext, Tool, ToolOutput};

const SUPPRESSED: &str = "unchanged since this session last read it";

async fn seed(ctx: &ExecutionContext, path: &Path, body: &str) {
    execute(
        &WriteFileTool,
        serde_json::json!({
            "absolute_path": path, "content": body, "mode": "create"
        }),
        ctx,
    )
    .await
    .unwrap();
}

/// A ranged read with `include_metadata` walks the file to EOF, so the session
/// knows the revision and `edit_file` has everything it needs.
///
/// This is the read-ledger tax that produced six of the incident's fifteen tool
/// failures: a plan naming a dozen paths starts with an empty ledger, and every
/// first edit was rejected until the agent re-read the whole file — a resend of
/// the entire context each time.
#[tokio::test]
async fn a_ranged_read_with_metadata_licenses_an_edit_without_a_whole_file_reread() {
    let (root, ctx) = context(64 * 1024, 64 * 1024);
    let path = root.path().join("a.txt");
    seed(&ctx, &path, "alpha\nbravo\ncharlie\n").await;
    // Forget everything the write established, so the only evidence in play is
    // what the ranged read is about to record.
    ctx.forget_read(path.to_str().unwrap());

    execute(
        &ReadFileTool,
        serde_json::json!({
            "absolute_path": &path, "start_line": 1, "end_line": 1, "include_metadata": true
        }),
        &ctx,
    )
    .await
    .unwrap();

    let edited = execute(
        &EditFileTool,
        serde_json::json!({
            "absolute_path": &path,
            "edits": [{ "old_text": "alpha", "new_text": "ALPHA" }]
        }),
        &ctx,
    )
    .await;
    assert!(
        edited.is_ok(),
        "a scanned-to-EOF ranged read must license an edit, got {edited:?}"
    );
}

/// `edit_file` has already read and hashed the file when it refuses an edit
/// whose content was not shown. It must retain that revision evidence for the
/// next attempt, but must not turn the hidden bytes into a visible read.
#[tokio::test]
async fn a_rejected_edit_keeps_revision_evidence_without_claiming_visibility() {
    let (root, ctx) = context(64 * 1024, 64 * 1024);
    let path = root.path().join("a.txt");
    seed(&ctx, &path, "alpha\nbravo\n").await;
    ctx.forget_read(path.to_str().unwrap());

    let args = serde_json::json!({
        "absolute_path": &path,
        "edits": [{ "old_text": "alpha", "new_text": "ALPHA" }]
    });
    let error = EditFileTool
        .execute(
            &args.to_string(),
            &ctx,
            crate::tools::ExecutionGrant::sandboxed(),
        )
        .await
        .expect_err("the first edit still needs to report that content was not shown");
    assert!(
        matches!(
            &error,
            crate::tools::ToolError::ExecutionWithArtifact { artifact_path, .. }
                if artifact_path.ends_with("a.txt")
        ),
        "the refused edit must carry its artifact through the tool boundary: {error:?}"
    );
    let error = error.to_string();
    assert!(
        error.contains("has not been read in this session"),
        "{error}"
    );

    let target = ctx
        .resolve_existing(path.to_str().unwrap())
        .expect("the seeded path resolves");
    let record = ctx
        .previous_read(target.as_path())
        .expect("the edit scan captured revision evidence");
    assert_eq!(
        record.digest,
        crate::tools::fs::sha256_bytes(b"alpha\nbravo\n")
    );
    assert!(!record.visible, "a rejected edit did not show content");

    // The retry uses the evidence captured by the refused call. No redundant
    // whole-file read is supplied here; that is the cost this regression guards.
    execute(&EditFileTool, args, &ctx)
        .await
        .expect("a retry must pass the freshness gate without re-reading");

    let whole = execute(
        &ReadFileTool,
        serde_json::json!({ "absolute_path": &path }),
        &ctx,
    )
    .await
    .unwrap();
    assert!(
        whole.contains("bravo") && !whole.contains(SUPPRESSED),
        "revision evidence must not suppress unseen content, got {whole:?}"
    );
}

/// The same read must *not* license suppressing a later whole-file read.
///
/// Revision evidence says what the file hashes to; it says nothing about what
/// the model was shown. Answering "unchanged since this session last read it"
/// against a window would withhold content that was never in the conversation
/// at all — a silent truncation that reads as a successful call.
#[tokio::test]
async fn a_ranged_read_with_metadata_does_not_suppress_the_content_of_a_later_read() {
    let (root, ctx) = context(64 * 1024, 64 * 1024);
    let path = root.path().join("a.txt");
    seed(&ctx, &path, "alpha\nbravo\ncharlie\n").await;
    ctx.forget_read(path.to_str().unwrap());

    execute(
        &ReadFileTool,
        serde_json::json!({
            "absolute_path": &path, "start_line": 1, "end_line": 1, "include_metadata": true
        }),
        &ctx,
    )
    .await
    .unwrap();

    let whole = execute(
        &ReadFileTool,
        serde_json::json!({ "absolute_path": &path }),
        &ctx,
    )
    .await
    .unwrap();
    assert!(
        whole.contains("charlie"),
        "the unseen remainder must come back, got {whole:?}"
    );
    assert!(!whole.contains(SUPPRESSED), "got {whole:?}");
}

/// A read may not *destroy* visibility either.
///
/// Found by the stateful sweep on its first run against this feature: scanning
/// a file the session had already been shown whole reset it to invisible, so
/// the very next read resent bytes that were already in the conversation. The
/// direction matters — this is the re-read loop the feature exists to stop.
#[tokio::test]
async fn a_ranged_read_does_not_erase_visibility_it_did_not_grant() {
    let (root, ctx) = context(64 * 1024, 64 * 1024);
    let path = root.path().join("a.txt");
    seed(&ctx, &path, "alpha\nbravo\ncharlie\n").await;

    execute(
        &ReadFileTool,
        serde_json::json!({
            "absolute_path": &path, "start_line": 1, "end_line": 1, "include_metadata": true
        }),
        &ctx,
    )
    .await
    .unwrap();

    let whole = execute(
        &ReadFileTool,
        serde_json::json!({ "absolute_path": &path }),
        &ctx,
    )
    .await
    .unwrap();
    assert!(
        whole.contains(SUPPRESSED),
        "the write already showed these bytes, so the read should not resend them, got {whole:?}"
    );
}

/// ...but it must lose visibility when the bytes moved underneath it, because
/// then what was shown is not what is there.
#[tokio::test]
async fn a_scan_after_an_external_change_drops_visibility() {
    let (root, ctx) = context(64 * 1024, 64 * 1024);
    let path = root.path().join("a.txt");
    seed(&ctx, &path, "alpha\nbravo\ncharlie\n").await;
    std::fs::write(&path, "alpha\nbravo\nDELTA\n").unwrap();

    execute(
        &ReadFileTool,
        serde_json::json!({
            "absolute_path": &path, "start_line": 1, "end_line": 1, "include_metadata": true
        }),
        &ctx,
    )
    .await
    .unwrap();

    let whole = execute(
        &ReadFileTool,
        serde_json::json!({ "absolute_path": &path }),
        &ctx,
    )
    .await
    .unwrap();
    assert!(whole.contains("DELTA"), "got {whole:?}");
    assert!(!whole.contains(SUPPRESSED), "got {whole:?}");
}

/// An append must not claim the bytes it landed on became visible.
#[tokio::test]
async fn an_append_does_not_make_unseen_preexisting_content_visible() {
    let (root, ctx) = context(64 * 1024, 64 * 1024);
    let path = root.path().join("a.txt");
    // Out of band, so nothing has ever shown this content to the model.
    std::fs::write(&path, "alpha\nbravo\n").unwrap();

    execute(
        &WriteFileTool,
        serde_json::json!({
            "absolute_path": &path, "content": "charlie\n", "mode": "append"
        }),
        &ctx,
    )
    .await
    .unwrap();

    let whole = execute(
        &ReadFileTool,
        serde_json::json!({ "absolute_path": &path }),
        &ctx,
    )
    .await
    .unwrap();
    assert!(
        whole.contains("alpha") && !whole.contains(SUPPRESSED),
        "the head was never shown, so it must be returned, got {whole:?}"
    );
}

/// A revision-only read has to carry the artifact, or a history trim can never
/// undo what it established and the freshness gate keeps vouching for a stub.
#[tokio::test]
async fn a_revision_only_read_carries_its_artifact_so_a_trim_can_undo_it() {
    let (root, ctx) = context(64 * 1024, 64 * 1024);
    let path = root.path().join("a.txt");
    seed(&ctx, &path, "alpha\nbravo\ncharlie\n").await;
    ctx.forget_read(path.to_str().unwrap());

    let output: ToolOutput = ReadFileTool
        .execute(
            &serde_json::json!({
                "absolute_path": &path, "start_line": 1, "end_line": 1, "include_metadata": true
            })
            .to_string(),
            &ctx,
            crate::tools::ExecutionGrant::sandboxed(),
        )
        .await
        .unwrap();
    let artifacts = output
        .metadata
        .expect("a call that records evidence must carry its artifact")
        .artifact_paths;

    ctx.record_artifacts("call-1", artifacts);
    ctx.forget_call("call-1");
    assert!(
        ctx.previous_read(&path).is_none(),
        "the trim must drop what the ranged read established"
    );
}

/// `oldText` cost the incident two failures and a full context resend each.
/// `deny_unknown_fields` is what made them hard errors, so the alias is what
/// removes the tax without loosening the schema.
#[tokio::test]
async fn camel_case_spellings_are_accepted_but_unrelated_keys_are_not() {
    let (root, ctx) = context(64 * 1024, 64 * 1024);
    let path = root.path().join("a.txt");
    seed(&ctx, &path, "alpha\nbravo\n").await;

    let edited = execute(
        &EditFileTool,
        serde_json::json!({
            "absolutePath": &path,
            "edits": [{ "oldText": "alpha", "newText": "ALPHA" }]
        }),
        &ctx,
    )
    .await;
    assert!(edited.is_ok(), "got {edited:?}");

    let ranged = execute(
        &ReadFileTool,
        serde_json::json!({
            "absolutePath": &path, "startLine": 1, "endLine": 1, "includeMetadata": true
        }),
        &ctx,
    )
    .await;
    assert!(ranged.is_ok(), "got {ranged:?}");

    // `text` is a guess at a different tool's schema, not a spelling of this
    // one's field. Accepting it would let a call that meant something else
    // write a file.
    let wrong = execute(
        &WriteFileTool,
        serde_json::json!({
            "absolute_path": root.path().join("b.txt"), "text": "x", "mode": "create"
        }),
        &ctx,
    )
    .await;
    assert!(wrong.is_err(), "an unrelated key must be refused");
}

/// Both of the incident's digest failures were single adjacent transpositions
/// of a *correct* digest. The file had not changed; the message said it had,
/// and the agent went looking for a concurrent writer that did not exist.
#[tokio::test]
async fn a_mistyped_digest_is_not_reported_as_a_concurrent_edit() {
    let (root, ctx) = context(64 * 1024, 64 * 1024);
    let path = root.path().join("a.txt");
    seed(&ctx, &path, "alpha\nbravo\n").await;

    let actual = crate::tools::fs::sha256_bytes(b"alpha\nbravo\n");
    // The exact shape observed in the incident: two adjacent hex characters
    // swapped, so it is still 64 valid hex and passes `validate_digest`.
    let mut transposed: Vec<char> = actual.chars().collect();
    transposed.swap(57, 58);
    let transposed: String = transposed.into_iter().collect();
    assert_ne!(
        transposed, actual,
        "the swap must actually change the digest"
    );

    let error = execute(
        &EditFileTool,
        serde_json::json!({
            "absolute_path": &path,
            "edits": [{ "old_text": "alpha", "new_text": "ALPHA" }],
            "expected_sha256": transposed
        }),
        &ctx,
    )
    .await
    .expect_err("a wrong digest must still be refused")
    .to_string();

    assert!(
        error.contains("mistyped digest") && error.contains("not a concurrent edit"),
        "got {error}"
    );
    assert!(
        !error.contains("SHA-256 conflict"),
        "the misleading framing must be gone, got {error}"
    );
}

/// The discrimination has to stay honest in the other direction: with no
/// matching record, a mismatch may genuinely be a concurrent edit and must be
/// reported as one.
#[tokio::test]
async fn a_mismatch_without_a_matching_record_still_reports_a_conflict() {
    let (root, ctx) = context(64 * 1024, 64 * 1024);
    let path = root.path().join("a.txt");
    seed(&ctx, &path, "alpha\nbravo\n").await;
    // The session's record now describes bytes that are gone.
    std::fs::write(&path, "alpha\nDELTA\n").unwrap();

    let error = execute(
        &EditFileTool,
        serde_json::json!({
            "absolute_path": &path,
            "edits": [{ "old_text": "alpha", "new_text": "ALPHA" }],
            "expected_sha256": crate::tools::fs::sha256_bytes(b"alpha\nbravo\n")
        }),
        &ctx,
    )
    .await
    .expect_err("a stale digest must be refused")
    .to_string();

    assert!(error.contains("SHA-256 conflict"), "got {error}");
    assert!(!error.contains("mistyped"), "got {error}");
}

/// Scanning twice must not add up to having been shown the file.
///
/// Found by mutation rather than by reasoning: dropping the `visible` conjunct
/// from the revision-only rule — keeping only the digest check — passed every
/// other test in this file and was caught solely by the stateful sweep. The
/// failure needs *two* scans, because the first has no prior record to inherit
/// from, which is why it fell outside the cases these seeds were written for.
#[tokio::test]
async fn two_ranged_scans_do_not_add_up_to_visibility() {
    let (root, ctx) = context(64 * 1024, 64 * 1024);
    let path = root.path().join("a.txt");
    // Out of band: nothing has ever shown these bytes to the model.
    std::fs::write(&path, "alpha\nbravo\ncharlie\n").unwrap();

    for _ in 0..2 {
        execute(
            &ReadFileTool,
            serde_json::json!({
                "absolute_path": &path, "start_line": 1, "end_line": 1, "include_metadata": true
            }),
            &ctx,
        )
        .await
        .unwrap();
    }

    let whole = execute(
        &ReadFileTool,
        serde_json::json!({ "absolute_path": &path }),
        &ctx,
    )
    .await
    .unwrap();
    assert!(
        whole.contains("charlie") && !whole.contains(SUPPRESSED),
        "no scan showed these bytes, so the read must return them, got {whole:?}"
    );
}

/// An append must not vouch for a pre-image the model never saw, even when the
/// session *had* seen an earlier version of the file.
///
/// The dangerous sequence is: read whole (visible), something else changes the
/// file, then append. Carrying visibility from the stale record marks the
/// appended result visible, so the next whole-file read answers "unchanged" and
/// withholds the externally-changed bytes — which are precisely the bytes
/// nobody has seen. Visibility may only carry across a mutation whose
/// pre-image is the content that was visible.
#[tokio::test]
async fn an_append_after_an_external_change_does_not_carry_stale_visibility() {
    let (root, ctx) = context(64 * 1024, 64 * 1024);
    let path = root.path().join("a.txt");
    seed(&ctx, &path, "alpha\nbravo\n").await;

    // The session has genuinely seen this content.
    execute(
        &ReadFileTool,
        serde_json::json!({ "absolute_path": &path, "force": true }),
        &ctx,
    )
    .await
    .unwrap();

    // Another process rewrites it. Nothing tells Pluto.
    std::fs::write(&path, "alpha\nSMUGGLED\n").unwrap();

    execute(
        &WriteFileTool,
        serde_json::json!({
            "absolute_path": &path, "content": "charlie\n", "mode": "append"
        }),
        &ctx,
    )
    .await
    .unwrap();

    let whole = execute(
        &ReadFileTool,
        serde_json::json!({ "absolute_path": &path }),
        &ctx,
    )
    .await
    .unwrap();
    assert!(
        whole.contains("SMUGGLED"),
        "content the model never saw was suppressed: {whole:?}"
    );
    assert!(!whole.contains(SUPPRESSED), "got {whole:?}");
}

/// The same hole through `edit_file`: `expected_sha256` satisfies the trust
/// gate for bytes the session never read, so visibility must not ride along.
#[tokio::test]
async fn an_edit_verified_only_by_digest_does_not_carry_stale_visibility() {
    let (root, ctx) = context(64 * 1024, 64 * 1024);
    let path = root.path().join("a.txt");
    seed(&ctx, &path, "alpha\nbravo\n").await;
    execute(
        &ReadFileTool,
        serde_json::json!({ "absolute_path": &path, "force": true }),
        &ctx,
    )
    .await
    .unwrap();

    let smuggled = "alpha\nSMUGGLED\n";
    std::fs::write(&path, smuggled).unwrap();

    // The caller can state the current digest without ever having been shown
    // the content, which is exactly what the escape hatch is for.
    execute(
        &EditFileTool,
        serde_json::json!({
            "absolute_path": &path,
            "edits": [{ "old_text": "alpha", "new_text": "ALPHA" }],
            "expected_sha256": crate::tools::fs::sha256_bytes(smuggled.as_bytes())
        }),
        &ctx,
    )
    .await
    .unwrap();

    let whole = execute(
        &ReadFileTool,
        serde_json::json!({ "absolute_path": &path }),
        &ctx,
    )
    .await
    .unwrap();
    assert!(
        whole.contains("SMUGGLED") && !whole.contains(SUPPRESSED),
        "content the model never saw was suppressed: {whole:?}"
    );
}
