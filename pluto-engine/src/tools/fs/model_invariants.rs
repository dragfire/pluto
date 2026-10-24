//! A stateful sweep: arbitrary sequences of filesystem-tool operations run
//! against a reference model.
//!
//! `edit_invariants` generates one batch against one file, which structurally
//! cannot reach the defects this feature actually shipped — every one of them
//! came from *interaction across operations*: a write that taught the ledger
//! the wrong digest, an edit whose refresh the next edit depended on, a trim
//! that left evidence behind. Those need a sequence.
//!
//! Two rules make this a real test rather than a restatement of the code.
//!
//! Every operation drives the tool's public entry point. Nothing seeds the read
//! ledger, records an artifact, or writes a digest by hand — a test that
//! supplies the value whose use is in question proves only that it can supply
//! it. The ledger is *observed* through `previous_read`, never set.
//!
//! The model predicts from first principles, not by mirroring the
//! implementation: it holds the bytes it believes are on disk and the evidence
//! it believes the session recorded, and derives accept/reject from those alone.
//!
//! That evidence is two facts, not one. *Revision* — the session knows what the
//! file currently hashes to — is what licenses a mutation. *Visibility* — the
//! model was actually shown the bytes — is what licenses answering a re-read
//! with a digest instead of content. A ranged read with `include_metadata`
//! produces the first without the second, so the sweep generates that case and
//! asserts the two separately: collapsing them into one bit would agree with
//! the implementation by construction instead of checking it.

use std::collections::HashMap;
use std::path::PathBuf;

use proptest::prelude::*;

use crate::tools::fs::tests::context;
use crate::tools::fs::{EditFileTool, ReadFileTool, WriteFileTool};
use crate::tools::{ExecutionContext, ExecutionGrant, Tool, ToolOutput};

/// What a call tells the session about the file. Deliberately named for what
/// the *call* did, not for the ledger fields it sets, so the model derives the
/// fields rather than restating them.
#[derive(Debug, Clone)]
enum Evidence {
    /// The complete current contents were returned to the model.
    Shown,
    /// The file was walked to EOF but only part of it was returned.
    ScannedOnly,
    /// The tool scanned and hashed the file internally but returned no content.
    RevisionOnly,
    /// The caller supplied the change and knows the result — as well as it knew
    /// what it started from, and no better. `pre_image` is the digest of the
    /// bytes the mutation actually read, which is not always what the session
    /// last recorded: another process may have rewritten the file in between.
    Authored { pre_image: String },
}

/// The tokens edits anchor on. Delimited so none is a substring of another.
const TOKENS: [&str; 4] = ["<0>", "<1>", "<2>", "<3>"];

#[derive(Debug, Clone)]
enum Op {
    ReadWhole,
    /// A whole-file read that does *not* pass `force`, so the unchanged-file
    /// shortcut is in play. Whether content or a digest comes back is the
    /// observable that visibility governs.
    ReadWholeUnforced,
    /// A bare window, no metadata. Establishes nothing *while the file is long
    /// enough that the window stops short of EOF* — which is the interesting
    /// case, but not the only one the generator reaches.
    ReadRange,
    /// A window that *did* walk to EOF. Establishes the revision — enough to
    /// mutate — while leaving the unread remainder invisible.
    ReadRangeWithRevision,
    WriteCreate(usize),
    WriteOverwrite(usize),
    WriteAppend(usize),
    Edit {
        old: usize,
        new: usize,
    },
    /// Another process changing the file underneath the session.
    ExternalMutation(usize),
    /// A history trim eliding the oldest surviving tool result.
    HistoryTrim,
    /// The same mutation delivered twice.
    DuplicateEdit {
        old: usize,
        new: usize,
    },
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        2 => Just(Op::ReadWhole),
        2 => Just(Op::ReadWholeUnforced),
        1 => Just(Op::ReadRange),
        2 => Just(Op::ReadRangeWithRevision),
        1 => (0usize..3).prop_map(Op::WriteCreate),
        1 => (0usize..3).prop_map(Op::WriteOverwrite),
        1 => (0usize..3).prop_map(Op::WriteAppend),
        4 => (0usize..4, 0usize..4).prop_map(|(old, new)| Op::Edit { old, new }),
        1 => (0usize..3).prop_map(Op::ExternalMutation),
        2 => Just(Op::HistoryTrim),
        2 => (0usize..4, 0usize..4).prop_map(|(old, new)| Op::DuplicateEdit { old, new }),
    ]
}

/// Bodies written by the write operations, each a distinct arrangement of
/// tokens so an edit's uniqueness genuinely varies across a sequence.
fn body(which: usize) -> String {
    match which % 3 {
        0 => "<0> a\n<1> b\n".to_string(),
        1 => "<0> a\n<0> a\n<2> c\n".to_string(),
        _ => "<3>\n".to_string(),
    }
}

/// What the session should believe, derived independently of the tools.
#[derive(Debug, Default)]
struct Model {
    /// Bytes on disk, or `None` when the file does not exist.
    bytes: Option<String>,
    /// The digest the session has revision evidence for, if any.
    ledger: Option<String>,
    /// Whether the complete current contents also reached the model. Only
    /// meaningful while `ledger` is `Some`; a forget clears both.
    visible: bool,
    /// Call id -> the path that call's result established evidence for.
    artifacts: HashMap<String, PathBuf>,
    /// Call ids whose results are still in the conversation, oldest first.
    live_calls: Vec<String>,
}

impl Model {
    fn digest_of(text: &str) -> String {
        crate::tools::fs::sha256_bytes(text.as_bytes())
    }

    /// Whether `edit_file` should accept, from the model's own state.
    fn edit_is_allowed(&self) -> bool {
        match (&self.bytes, &self.ledger) {
            (Some(bytes), Some(recorded)) => *recorded == Self::digest_of(bytes),
            _ => false,
        }
    }

    /// Whether an unforced whole-file read should answer with a digest instead
    /// of the bytes. Requires visibility, not merely a matching revision.
    fn read_is_suppressed(&self) -> bool {
        match (&self.bytes, &self.ledger) {
            (Some(bytes), Some(recorded)) => self.visible && *recorded == Self::digest_of(bytes),
            _ => false,
        }
    }

    /// Evidence a successful call establishes, derived rather than mirrored:
    /// a call shows the model the whole file, or it merely scans one, or it
    /// authors a change to one it may only partly have seen.
    fn record(&mut self, call_id: String, path: &std::path::Path, evidence: &Evidence) {
        let bytes = self.bytes.as_deref().unwrap_or_default();
        let digest = Self::digest_of(bytes);
        self.visible = match evidence {
            // The bytes were delivered.
            Evidence::Shown => true,
            // Nothing was delivered, so nothing is newly visible — but a scan
            // cannot un-show what was already shown, unless the bytes moved.
            Evidence::ScannedOnly | Evidence::RevisionOnly => {
                self.visible && self.ledger.as_deref() == Some(digest.as_str())
            }
            // The caller wrote the change, so it knows the result exactly as
            // well as it knew the input — provided the input is what it was
            // shown. A mutation over content that changed underneath the
            // session carries nothing.
            Evidence::Authored { pre_image } => {
                self.visible && self.ledger.as_deref() == Some(pre_image.as_str())
            }
        };
        self.ledger = Some(digest);
        self.artifacts.insert(call_id.clone(), path.to_path_buf());
        self.live_calls.push(call_id);
    }

    /// A trim elides the oldest surviving result. Forgetting *any* call that
    /// established evidence for the path drops that evidence, because the
    /// ledger is keyed by path, not by call.
    fn forget_oldest(&mut self, path: &std::path::Path) -> Option<String> {
        let call_id = self.live_calls.first().cloned()?;
        self.live_calls.remove(0);
        if self.artifacts.get(&call_id).map(PathBuf::as_path) == Some(path) {
            self.ledger = None;
            self.visible = false;
        }
        Some(call_id)
    }
}

/// The part of a tool call the runner needs for history invalidation.
///
/// A failed call can still have scanned a path and established revision-only
/// evidence, so an `Option<ToolOutput>` is not enough: the artifact has to
/// survive the error boundary even when there is no successful output.
#[derive(Debug)]
struct ToolRun {
    output: Option<ToolOutput>,
    /// Every path the call vouches for. A multi-file `edit_file` batch carries
    /// one per file, and the sweep must forget all of them or the model and
    /// the ledger diverge on exactly the case that motivated the list.
    artifact_paths: Vec<String>,
}

/// Run a tool, mapping an ordinary rejection to a call with no output.
///
/// A worker panic is *not* an ordinary rejection: `spawn_blocking` turns it
/// into a join failure that looks exactly like one, so discarding errors here
/// would let every invalid operation in the sweep "agree with the model" while
/// the worker panicked underneath. The panic property in `edit_invariants` was
/// vacuous for precisely this reason; the same trap is one `.ok()` away here.
async fn run_tool(
    tool: &dyn Tool,
    args: serde_json::Value,
    ctx: &ExecutionContext,
) -> Result<ToolRun, TestCaseError> {
    match tool
        .execute(&args.to_string(), ctx, ExecutionGrant::sandboxed())
        .await
    {
        Ok(output) => Ok(ToolRun {
            artifact_paths: output
                .metadata
                .as_ref()
                .map(|metadata| metadata.artifact_paths.clone())
                .unwrap_or_default(),
            output: Some(output),
        }),
        Err(error) => {
            let artifact_paths: Vec<String> = error
                .artifact_path()
                .map(str::to_owned)
                .into_iter()
                .collect();
            let message = error.to_string();
            if message.contains("worker failed") {
                return Err(TestCaseError::fail(format!(
                    "a tool worker panicked rather than reporting: {message}"
                )));
            }
            Ok(ToolRun {
                output: None,
                artifact_paths,
            })
        }
    }
}

/// Record what the runner would record, from the artifact the tool actually
/// emitted — never a path invented here.
///
/// Any call that establishes read-ledger evidence must carry that artifact, or
/// a history trim can never undo it and the freshness gate keeps vouching for
/// bytes the model can no longer see. Demanding it on every establishing call
/// is how this sweep enforces that, rather than trusting it.
fn establish(
    ctx: &ExecutionContext,
    model: &mut Model,
    call_id: String,
    path: &std::path::Path,
    run: &ToolRun,
    evidence: &Evidence,
) -> Result<(), TestCaseError> {
    if run.artifact_paths.is_empty() {
        return Err(TestCaseError::fail(
            "a call that establishes ledger evidence must carry its artifact",
        ));
    }
    ctx.record_artifacts(&call_id, run.artifact_paths.iter().cloned());
    model.record(call_id, path, evidence);
    Ok(())
}

/// Apply one operation to the real tools and the model, then assert they agree.
async fn step(
    op: &Op,
    ctx: &ExecutionContext,
    path: &std::path::Path,
    model: &mut Model,
    sequence: usize,
) -> Result<(), TestCaseError> {
    let call_id = format!("call-{sequence}");
    match op {
        Op::ReadWhole => {
            if model.bytes.is_some() {
                let run = run_tool(
                    &ReadFileTool,
                    serde_json::json!({ "absolute_path": path, "force": true }),
                    ctx,
                )
                .await?;
                if run.output.is_some() {
                    establish(ctx, model, call_id, path, &run, &Evidence::Shown)?;
                }
            }
        }
        Op::ReadWholeUnforced => {
            if model.bytes.is_some() {
                let suppressed = model.read_is_suppressed();
                let run = run_tool(
                    &ReadFileTool,
                    serde_json::json!({ "absolute_path": path }),
                    ctx,
                )
                .await?;
                let output = run
                    .output
                    .as_ref()
                    .ok_or_else(|| TestCaseError::fail("a whole-file read must succeed"))?;
                let body = model.bytes.clone().unwrap_or_default();
                // The observable, not a flag: either the bytes came back or the
                // "unchanged since this session last read it" notice did. A
                // revision recorded without visibility must produce the bytes.
                prop_assert_eq!(
                    output
                        .content
                        .contains("unchanged since this session last read it"),
                    suppressed,
                    "unforced read suppression disagreed with the model \
                     (visible={}, content={:?})",
                    model.visible,
                    output.content
                );
                if !suppressed {
                    prop_assert!(
                        output.content.contains(body.trim_end()),
                        "an unsuppressed read must return the file's bytes, got {:?}",
                        output.content
                    );
                }
                establish(ctx, model, call_id, path, &run, &Evidence::Shown)?;
            }
        }
        Op::ReadRangeWithRevision => {
            if model.bytes.is_some() {
                let run = run_tool(
                    &ReadFileTool,
                    serde_json::json!({
                        "absolute_path": path,
                        "start_line": 1,
                        "end_line": 1,
                        "include_metadata": true
                    }),
                    ctx,
                )
                .await?;
                if run.output.is_none() {
                    return Err(TestCaseError::fail(
                        "a ranged read with metadata must succeed",
                    ));
                }
                // Revision without visibility — and, when the digest is
                // unchanged, without disturbing visibility either.
                establish(ctx, model, call_id, path, &run, &Evidence::ScannedOnly)?;
            }
        }
        Op::ReadRange => {
            if let Some(bytes) = model.bytes.clone() {
                let run = run_tool(
                    &ReadFileTool,
                    serde_json::json!({
                        "absolute_path": path, "start_line": 1, "end_line": 1
                    }),
                    ctx,
                )
                .await?;
                if run.output.is_none() {
                    return Err(TestCaseError::fail("a ranged read must succeed"));
                }
                // A window normally stops as soon as it is settled and never
                // learns what the rest of the file holds — no evidence. But a
                // one-line window over a one-line file runs into EOF anyway,
                // and a scan that reached EOF does know the revision, however
                // narrow the request was. Derived from the file's shape rather
                // than from a flag, because the tool decides this the same way.
                //
                // Visibility is still withheld: the request named a region, and
                // a region that happens to cover the file is not a promise
                // about files it does not.
                if bytes.lines().count() <= 1 {
                    establish(ctx, model, call_id, path, &run, &Evidence::ScannedOnly)?;
                }
            }
        }
        Op::WriteCreate(which) => {
            let content = body(*which);
            let run = run_tool(
                &WriteFileTool,
                serde_json::json!({
                    "absolute_path": path, "content": content, "mode": "create"
                }),
                ctx,
            )
            .await?;
            if model.bytes.is_none() {
                if run.output.is_none() {
                    return Err(TestCaseError::fail("create on an absent path must succeed"));
                }
                model.bytes = Some(content);
                establish(ctx, model, call_id, path, &run, &Evidence::Shown)?;
            } else {
                prop_assert!(run.output.is_none(), "create must refuse an existing path");
            }
        }
        Op::WriteOverwrite(which) => {
            let content = body(*which);
            let allowed = match (&model.bytes, &model.ledger) {
                (None, _) => true,
                (Some(bytes), Some(recorded)) => *recorded == Model::digest_of(bytes),
                (Some(_), None) => false,
            };
            let run = run_tool(
                &WriteFileTool,
                serde_json::json!({
                    "absolute_path": path, "content": content, "mode": "overwrite"
                }),
                ctx,
            )
            .await?;
            prop_assert_eq!(
                run.output.is_some(),
                allowed,
                "overwrite acceptance disagreed with current revision evidence"
            );
            if allowed {
                model.bytes = Some(content);
                establish(ctx, model, call_id, path, &run, &Evidence::Shown)?;
            }
        }
        Op::WriteAppend(which) => {
            let content = body(*which);
            let run = run_tool(
                &WriteFileTool,
                serde_json::json!({
                    "absolute_path": path, "content": content, "mode": "append"
                }),
                ctx,
            )
            .await?;
            match &model.bytes {
                Some(existing) => {
                    if run.output.is_none() {
                        return Err(TestCaseError::fail(
                            "append to an existing file must succeed",
                        ));
                    }
                    // The digest of what the append actually landed on,
                    // captured before the model's bytes move forward.
                    let pre_image = Model::digest_of(existing);
                    model.bytes = Some(format!("{existing}{content}"));
                    // Carried, not asserted: the appended tail is visible but
                    // the head it landed on may never have been shown, and an
                    // append must not claim otherwise.
                    establish(
                        ctx,
                        model,
                        call_id,
                        path,
                        &run,
                        &Evidence::Authored { pre_image },
                    )?;
                }
                None => prop_assert!(run.output.is_none(), "append must refuse an absent file"),
            }
        }
        Op::Edit { old, new } | Op::DuplicateEdit { old, new } => {
            let (old_text, new_text) = (TOKENS[*old], TOKENS[*new]);
            let run = run_tool(
                &EditFileTool,
                serde_json::json!({
                    "absolute_path": path,
                    "edits": [{ "old_text": old_text, "new_text": new_text }]
                }),
                ctx,
            )
            .await?;

            let occurrences = model
                .bytes
                .as_deref()
                .map_or(0, |bytes| bytes.matches(old_text).count());
            let expected = model.edit_is_allowed() && occurrences == 1 && old_text != new_text;

            prop_assert_eq!(
                run.output.is_some(),
                expected,
                "edit {} -> {} disagreed with the model (trusted={}, occurrences={})",
                old_text,
                new_text,
                model.edit_is_allowed(),
                occurrences
            );
            if run.output.is_none() && model.bytes.is_some() && model.ledger.is_none() {
                // The rejected edit scanned and hashed the file before it
                // learned that the session had no evidence. It leaves a
                // revision-only record so the same call can be retried
                // without a redundant whole-file scan. The artifact travels
                // through this same establishment path as successful calls,
                // so the sweep also exercises the trim contract for failures.
                prop_assert!(
                    !run.artifact_paths.is_empty(),
                    "a rejected edit that scanned bytes must carry its artifact"
                );
                establish(
                    ctx,
                    model,
                    call_id.clone(),
                    path,
                    &run,
                    &Evidence::RevisionOnly,
                )?;
            }
            if run.output.is_some() {
                let bytes = model.bytes.take().unwrap_or_default();
                let pre_image = Model::digest_of(&bytes);
                model.bytes = Some(bytes.replacen(old_text, new_text, 1));
                // Also carried: the model authored the hunk, so it knows the
                // post-image exactly as well as it knew the pre-image.
                establish(
                    ctx,
                    model,
                    call_id,
                    path,
                    &run,
                    &Evidence::Authored { pre_image },
                )?;
            }
        }
        Op::ExternalMutation(which) => {
            // Another process. The tools never learn of it, so the ledger keeps
            // whatever digest it had — which is now stale.
            let content = body(*which);
            std::fs::write(path, &content).unwrap();
            model.bytes = Some(content);
        }
        Op::HistoryTrim => {
            if let Some(call_id) = model.forget_oldest(path) {
                ctx.forget_call(&call_id);
            }
        }
    }

    // The two assertions the whole sweep exists for.
    let on_disk = std::fs::read_to_string(path).ok();
    prop_assert_eq!(
        on_disk.as_deref(),
        model.bytes.as_deref(),
        "file bytes diverged from the model after {:?}",
        op
    );
    let record = ctx.previous_read(path);
    let ledger = record.as_ref().map(|record| record.digest.clone());
    prop_assert_eq!(
        ledger.as_deref(),
        model.ledger.as_deref(),
        "revision evidence diverged from the model after {:?}",
        op
    );
    // Asserted apart from the digest: the two facts have different sources and
    // different consequences, and a single combined assertion would let a
    // wrongly-claimed visibility ride along on a correct digest.
    prop_assert_eq!(
        record.is_some_and(|record| record.visible),
        model.ledger.is_some() && model.visible,
        "content visibility diverged from the model after {:?}",
        op
    );
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: std::env::var("PROPTEST_CASES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(96),
        ..ProptestConfig::default()
    })]

    /// The real tools and the reference model agree on the file's bytes and on
    /// what the session may believe, after every step of an arbitrary sequence.
    ///
    /// Asserting *per step* rather than only at the end is deliberate: a
    /// divergence that a later operation happens to overwrite is still a
    /// divergence, and the end state would hide it.
    #[test]
    fn tool_sequences_agree_with_the_reference_model(
        ops in proptest::collection::vec(op(), 1..14),
    ) {
        let (_root, ctx) = context(1 << 16, 1 << 16);
        // From the canonical workspace root: the ledger is keyed by the
        // resolved path, and a `TempDir` on macOS hands back the /var symlink.
        let path = ctx.workspace_root().join("subject");
        let mut model = Model::default();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            for (sequence, op) in ops.iter().enumerate() {
                step(op, &ctx, &path, &mut model, sequence).await?;
            }
            Ok::<(), TestCaseError>(())
        })?;
    }
}
