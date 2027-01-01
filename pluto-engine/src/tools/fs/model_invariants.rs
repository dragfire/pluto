//! A stateful sweep: arbitrary sequences of filesystem-tool operations run
//! against a reference model.
//!
//! `edit_invariants` generates one batch against one file, which structurally
//! cannot reach *interaction across operations*: a write that teaches the
//! ledger the wrong digest, an edit carry a later overwrite depends on, a
//! trim that leaves evidence behind. Those need a sequence.
//!
//! The sweep drives the public tool entry points and compares them with an
//! independent model after every operation.
//!
//! Every operation drives the tool's public entry point. Nothing seeds the read
//! ledger, records an artifact, or writes a digest by hand — a test that
//! supplies the value whose use is in question proves only that it can supply
//! it. The ledger is *observed* through `previous_read`, never set.
//!
//! The model keeps the on-disk bytes and the last digest the session recorded.
//! It derives overwrite permission from whether that digest matches the bytes.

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
    Known,
    /// Carry only when the record matches the mutation pre-image.
    Carried {
        pre_image: String,
    },
}

/// The tokens edits anchor on. Delimited so none is a substring of another.
const TOKENS: [&str; 4] = ["<0>", "<1>", "<2>", "<3>"];

#[derive(Debug, Clone)]
enum Op {
    ReadWhole,
    /// A whole-file read that does not pass the compatibility argument.
    ReadWholeUnforced,
    /// A bare window, no metadata. Establishes nothing *while the file is long
    /// enough that the window stops short of EOF* — which is the interesting
    /// case, but not the only one the generator reaches.
    ReadRange,
    /// A window that *did* walk to EOF and records a revision for overwrites.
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
    /// Call id -> paths whose results can be removed by a history trim.
    artifacts: HashMap<String, Vec<PathBuf>>,
    /// Call ids whose results are still in the conversation, oldest first.
    live_calls: Vec<String>,
}

impl Model {
    fn digest_of(text: &str) -> String {
        crate::tools::fs::sha256_bytes(text.as_bytes())
    }

    fn overwrite_is_allowed(&self) -> bool {
        match (&self.bytes, &self.ledger) {
            (None, _) => true,
            (Some(bytes), Some(recorded)) => *recorded == Self::digest_of(bytes),
            (Some(_), None) => false,
        }
    }

    fn record(&mut self, call_id: String, path: &std::path::Path, evidence: &Evidence) {
        let bytes = self.bytes.as_deref().unwrap_or_default();
        let digest = Self::digest_of(bytes);
        match evidence {
            Evidence::Known => self.ledger = Some(digest),
            Evidence::Carried { pre_image }
                if self.ledger.as_deref() == Some(pre_image.as_str()) =>
            {
                self.ledger = Some(digest);
            }
            Evidence::Carried { .. } => {}
        }
        self.artifacts
            .insert(call_id.clone(), vec![path.to_path_buf()]);
        self.live_calls.push(call_id);
    }

    /// A trim elides the oldest surviving result. Forgetting *any* call that
    /// established evidence for the path drops that evidence, because the
    /// ledger is keyed by path, not by call.
    fn forget_oldest(&mut self, path: &std::path::Path) -> Option<String> {
        let call_id = self.live_calls.first().cloned()?;
        self.live_calls.remove(0);
        if self
            .artifacts
            .get(&call_id)
            .is_some_and(|paths| paths.iter().any(|artifact| artifact == path))
        {
            self.ledger = None;
        }
        Some(call_id)
    }
}

/// A successful output with its attached paths, or an ordinary rejection.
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
/// the worker panicked underneath. That trap is one `.ok()` away.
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
            let message = error.to_string();
            if message.contains("worker failed") {
                return Err(TestCaseError::fail(format!(
                    "a tool worker panicked rather than reporting: {message}"
                )));
            }
            Ok(ToolRun {
                output: None,
                artifact_paths: Vec::new(),
            })
        }
    }
}

/// Record the path associations emitted by a successful tool result.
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
                    establish(ctx, model, call_id, path, &run, &Evidence::Known)?;
                }
            }
        }
        Op::ReadWholeUnforced => {
            if model.bytes.is_some() {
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
                prop_assert!(
                    output.content.contains(body.trim_end()),
                    "a read must return the file's bytes, got {:?}",
                    output.content
                );
                establish(ctx, model, call_id, path, &run, &Evidence::Known)?;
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
                establish(ctx, model, call_id, path, &run, &Evidence::Known)?;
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
                // A one-line window over a one-line file reaches EOF. Longer
                // files stop at the requested line and record nothing new.
                if bytes.lines().count() <= 1 {
                    establish(ctx, model, call_id, path, &run, &Evidence::Known)?;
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
                establish(ctx, model, call_id, path, &run, &Evidence::Known)?;
            } else {
                prop_assert!(run.output.is_none(), "create must refuse an existing path");
            }
        }
        Op::WriteOverwrite(which) => {
            let content = body(*which);
            let allowed = model.overwrite_is_allowed();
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
                establish(ctx, model, call_id, path, &run, &Evidence::Known)?;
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
                    // The old digest carries only if the session already knew
                    // this exact pre-image.
                    establish(
                        ctx,
                        model,
                        call_id,
                        path,
                        &run,
                        &Evidence::Carried { pre_image },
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
            let expected = model.bytes.is_some() && occurrences == 1 && old_text != new_text;

            prop_assert_eq!(
                run.output.is_some(),
                expected,
                "edit {} -> {} disagreed with the model (file_exists={}, occurrences={})",
                old_text,
                new_text,
                model.bytes.is_some(),
                occurrences
            );
            if run.output.is_some() {
                let bytes = model.bytes.take().unwrap_or_default();
                let pre_image = Model::digest_of(&bytes);
                model.bytes = Some(bytes.replacen(old_text, new_text, 1));
                establish(
                    ctx,
                    model,
                    call_id,
                    path,
                    &run,
                    &Evidence::Carried { pre_image },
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

    // Both the file state and overwrite evidence must agree after each step.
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
