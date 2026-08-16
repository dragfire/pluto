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
//! implementation: it holds the bytes it believes are on disk and the digest it
//! believes the session recorded, and derives accept/reject from those alone.

use std::collections::HashMap;
use std::path::PathBuf;

use proptest::prelude::*;

use crate::tools::fs::tests::context;
use crate::tools::fs::{EditFileTool, ReadFileTool, WriteFileTool};
use crate::tools::{ExecutionContext, ExecutionGrant, Tool};

/// The tokens edits anchor on. Delimited so none is a substring of another.
const TOKENS: [&str; 4] = ["<0>", "<1>", "<2>", "<3>"];

#[derive(Debug, Clone)]
enum Op {
    ReadWhole,
    /// Must not establish trust: a window says nothing about the rest.
    ReadRange,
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
        1 => Just(Op::ReadRange),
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
    /// The digest the session has evidence for, if any.
    ledger: Option<String>,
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

    /// Evidence a successful mutation or whole-file read establishes.
    fn record(&mut self, call_id: String, path: &std::path::Path) {
        let bytes = self.bytes.as_deref().unwrap_or_default();
        self.ledger = Some(Self::digest_of(bytes));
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
        }
        Some(call_id)
    }
}

/// Run a tool, mapping an ordinary rejection to `None`.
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
) -> Result<Option<crate::tools::ToolOutput>, TestCaseError> {
    match tool
        .execute(&args.to_string(), ctx, ExecutionGrant::sandboxed())
        .await
    {
        Ok(output) => Ok(Some(output)),
        Err(error) => {
            let message = error.to_string();
            if message.contains("worker failed") {
                return Err(TestCaseError::fail(format!(
                    "a tool worker panicked rather than reporting: {message}"
                )));
            }
            Ok(None)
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
    output: &crate::tools::ToolOutput,
) -> Result<(), TestCaseError> {
    let metadata = output.metadata.as_ref().ok_or_else(|| {
        TestCaseError::fail("a call that establishes ledger evidence must carry its artifact")
    })?;
    ctx.record_artifact(&call_id, &metadata.artifact_path);
    model.record(call_id, path);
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
                let output = run_tool(
                    &ReadFileTool,
                    serde_json::json!({ "absolute_path": path, "force": true }),
                    ctx,
                )
                .await?;
                if let Some(output) = output {
                    establish(ctx, model, call_id, path, &output)?;
                }
            }
        }
        Op::ReadRange => {
            if model.bytes.is_some() {
                run_tool(
                    &ReadFileTool,
                    serde_json::json!({
                        "absolute_path": path, "start_line": 1, "end_line": 1
                    }),
                    ctx,
                )
                .await?;
                // Deliberately no `model.record`: a ranged read must not
                // establish trust, and this is where that is checked.
            }
        }
        Op::WriteCreate(which) => {
            let content = body(*which);
            let output = run_tool(
                &WriteFileTool,
                serde_json::json!({
                    "absolute_path": path, "content": content, "mode": "create"
                }),
                ctx,
            )
            .await?;
            if model.bytes.is_none() {
                let output = output
                    .ok_or_else(|| TestCaseError::fail("create on an absent path must succeed"))?;
                model.bytes = Some(content);
                establish(ctx, model, call_id, path, &output)?;
            } else {
                prop_assert!(output.is_none(), "create must refuse an existing path");
            }
        }
        Op::WriteOverwrite(which) => {
            let content = body(*which);
            let output = run_tool(
                &WriteFileTool,
                serde_json::json!({
                    "absolute_path": path, "content": content, "mode": "overwrite"
                }),
                ctx,
            )
            .await?;
            let output = output.ok_or_else(|| TestCaseError::fail("overwrite must succeed"))?;
            model.bytes = Some(content);
            establish(ctx, model, call_id, path, &output)?;
        }
        Op::WriteAppend(which) => {
            let content = body(*which);
            let output = run_tool(
                &WriteFileTool,
                serde_json::json!({
                    "absolute_path": path, "content": content, "mode": "append"
                }),
                ctx,
            )
            .await?;
            match &model.bytes {
                Some(existing) => {
                    let output = output.ok_or_else(|| {
                        TestCaseError::fail("append to an existing file must succeed")
                    })?;
                    model.bytes = Some(format!("{existing}{content}"));
                    establish(ctx, model, call_id, path, &output)?;
                }
                None => prop_assert!(output.is_none(), "append must refuse an absent file"),
            }
        }
        Op::Edit { old, new } | Op::DuplicateEdit { old, new } => {
            let (old_text, new_text) = (TOKENS[*old], TOKENS[*new]);
            let output = run_tool(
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
                output.is_some(),
                expected,
                "edit {} -> {} disagreed with the model (trusted={}, occurrences={})",
                old_text,
                new_text,
                model.edit_is_allowed(),
                occurrences
            );
            if let Some(output) = output {
                let bytes = model.bytes.take().unwrap_or_default();
                model.bytes = Some(bytes.replacen(old_text, new_text, 1));
                establish(ctx, model, call_id, path, &output)?;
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
    let ledger = ctx.previous_read(path).map(|record| record.digest);
    prop_assert_eq!(
        ledger.as_deref(),
        model.ledger.as_deref(),
        "ledger diverged from the model after {:?}",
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
        let path = ctx.workspace_root.join("subject");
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
