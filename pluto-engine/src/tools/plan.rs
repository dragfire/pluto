//! `update_plan`: the agent's own task breakdown, held for the session.
//!
//! One call rewrites the whole list. Granular add/update/remove operations
//! would need stable item ids, and every id is another thing the model can get
//! wrong between turns; a full replace has no partial-failure mode at all.
//!
//! The list is state rather than a bare echo because the tool result is the
//! one place it would otherwise live, and tool results are exactly what
//! history trimming elides first. [`PlanLedgerHandle::for_prompt`] is what
//! makes it survive that: the assembled request carries the current list as a
//! trailing reminder, so a plan written twenty turns ago is still in front of
//! the model after its call has been trimmed away.
//!
//! Nothing here validates the *shape* of a plan — no "exactly one item may be
//! in progress" rule. A hard rule turns a bookkeeping slip into a tool error
//! the model then has to spend a turn recovering from, and the system prompt
//! can ask for the discipline more cheaply than the type system can enforce
//! it.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::registry::Named;
use crate::tools::{ExecutionContext, Tool, ToolOutput};

/// Guard against a runaway list. A breakdown past this size is not a plan any
/// reader — model or human — is tracking item by item.
const MAX_ITEMS: usize = 64;

/// Where one task stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    /// Not started.
    Pending,
    /// Being worked on now.
    InProgress,
    /// Finished.
    Done,
}

/// One task in the plan.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct PlanItem {
    /// What the step is, as an imperative phrase: "Add the ledger handle".
    pub content: String,
    /// Where the step stands.
    pub status: PlanStatus,
}

#[derive(Deserialize, JsonSchema)]
struct UpdatePlanArgs {
    /// The complete plan, in order. This replaces the previous list entirely,
    /// so carry over every item that still applies — an item left out is
    /// dropped, not remembered.
    items: Vec<PlanItem>,
}

pub(in crate::tools) type PlanLedger = Arc<Mutex<Vec<PlanItem>>>;

/// The plan ledger detached from its [`ExecutionContext`].
///
/// A wrapper rather than a bare `Arc<Mutex<_>>` for the same reason
/// [`super::session_changes::ChangeLedgerHandle`] is one: the lock stays
/// private, so no caller has to decide what to do about a poisoned mutex and
/// no caller reaches for `unwrap` on a production path.
#[derive(Debug, Clone)]
pub struct PlanLedgerHandle(PlanLedger);

impl PlanLedgerHandle {
    /// Wrap a ledger the caller owns. Scoped to the tools module so only
    /// [`ExecutionContext`] can build one.
    pub(in crate::tools) fn wrap(ledger: PlanLedger) -> Self {
        Self(ledger)
    }

    /// The plan is a record of intent, not a correctness-critical structure, so
    /// a panic in another tool task must not take it down with it — recover the
    /// guard rather than propagating the poison.
    fn items(&self) -> MutexGuard<'_, Vec<PlanItem>> {
        self.0.lock().unwrap_or_else(|poisoned| {
            tracing::warn!("plan ledger lock was poisoned; continuing with its contents");
            poisoned.into_inner()
        })
    }

    /// Replace the whole plan, returning the report the model reads back.
    pub fn replace(&self, items: Vec<PlanItem>) -> PlanReport {
        let mut ledger = self.items();
        *ledger = items;
        PlanReport::of(&ledger)
    }

    pub fn snapshot(&self) -> Vec<PlanItem> {
        self.items().clone()
    }

    /// The plan as it reads in an assembled request, or `None` when there is no
    /// plan to state.
    ///
    /// An empty plan renders as nothing rather than as "no items": a session
    /// that never called the tool should not carry a line about a list that
    /// does not exist, and a model that reads one is being told about a feature
    /// at the moment it is least relevant.
    pub fn for_prompt(&self) -> Option<String> {
        let items = self.items();
        if items.is_empty() {
            return None;
        }
        let mut rendered = String::from(
            "Your current plan, as your last update_plan call left it. Keep it \
             current: mark an item done as you finish it, and mark the next one \
             in_progress.\n",
        );
        for item in items.iter() {
            // `write!` to a String cannot fail; the result is discarded rather
            // than unwrapped so this stays panic-free by construction.
            let _ = writeln!(
                rendered,
                "  [{}] {}",
                match item.status {
                    PlanStatus::Pending => " ",
                    PlanStatus::InProgress => ">",
                    PlanStatus::Done => "x",
                },
                item.content
            );
        }
        Some(rendered)
    }
}

/// What a plan update returns: the normalized list, plus the counts a model can
/// read without walking it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct PlanReport {
    pub items: Vec<PlanItem>,
    pub done: usize,
    pub total: usize,
}

impl PlanReport {
    fn of(items: &[PlanItem]) -> Self {
        Self {
            items: items.to_vec(),
            // Only `Done` counts. `InProgress` is work started, which is
            // exactly the thing a "2 of 5 done" headline must not claim.
            done: items
                .iter()
                .filter(|item| item.status == PlanStatus::Done)
                .count(),
            total: items.len(),
        }
    }
}

#[derive(Debug)]
pub struct UpdatePlanTool;

impl Named for UpdatePlanTool {
    fn name(&self) -> &'static str {
        "update_plan"
    }
}

#[async_trait]
impl Tool for UpdatePlanTool {
    fn description(&self) -> &'static str {
        "Records your task breakdown for the current work, and tracks each \
         step's status. Call it once you know the shape of a multi-step task, \
         and again whenever a step's status changes — before starting a step \
         and after finishing it, not in one batch at the end. Each call \
         replaces the whole list, so send every item that still applies. \
         Status is `pending`, `in_progress`, or `done`; keep one item \
         in_progress at a time. Returns the stored list with `done` and \
         `total` counts. Skip it for work that is a single step."
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(UpdatePlanArgs)).unwrap()
    }

    async fn execute(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
        _grant: crate::tools::ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        let args: UpdatePlanArgs = serde_json::from_str(raw_args)?;
        if args.items.len() > MAX_ITEMS {
            return Err(anyhow::anyhow!(
                "a plan holds at most {MAX_ITEMS} items; {} were sent",
                args.items.len()
            )
            .into());
        }
        if let Some(index) = args
            .items
            .iter()
            .position(|item| item.content.trim().is_empty())
        {
            return Err(anyhow::anyhow!("plan item {index} has empty content").into());
        }
        let report = ctx.plan_handle().replace(args.items);
        Ok(serde_json::to_string(&report)
            .map_err(|error| anyhow::anyhow!("unable to serialize the plan: {error}"))?
            .into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::fs::tests::{context, execute};

    fn item(content: &str, status: &str) -> serde_json::Value {
        serde_json::json!({ "content": content, "status": status })
    }

    #[test]
    fn report_round_trips_through_its_wire_shape() {
        let report = PlanReport::of(&[
            PlanItem {
                content: "inspect".to_string(),
                status: PlanStatus::Done,
            },
            PlanItem {
                content: "implement".to_string(),
                status: PlanStatus::InProgress,
            },
        ]);
        let encoded = serde_json::to_string(&report).expect("serialize report");
        let decoded: PlanReport = serde_json::from_str(&encoded).expect("deserialize report");
        assert_eq!(decoded, report);
    }

    async fn update(ctx: &ExecutionContext, items: Vec<serde_json::Value>) -> String {
        execute(&UpdatePlanTool, serde_json::json!({ "items": items }), ctx)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_plan_is_stored_and_reported_with_its_counts() {
        let (_root, ctx) = context(4096, 4096);
        let output = update(
            &ctx,
            vec![
                item("read the ledger", "done"),
                item("wire the tool", "in_progress"),
                item("run the gates", "pending"),
            ],
        )
        .await;

        let report: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(report["done"], 1);
        assert_eq!(report["total"], 3);
        assert_eq!(report["items"][1]["status"], "in_progress");
        assert_eq!(ctx.plan_handle().snapshot().len(), 3);
    }

    /// `in_progress` is work *started*. A count that included it would report
    /// "2 of 3 done" for a plan with one finished item, which is the headline
    /// the CLI prints verbatim.
    #[tokio::test]
    async fn an_in_progress_item_is_not_counted_as_done() {
        let (_root, ctx) = context(4096, 4096);
        let output = update(
            &ctx,
            vec![item("first", "done"), item("second", "in_progress")],
        )
        .await;

        let report: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(report["done"], 1, "{output}");
    }

    /// Full-replace semantics, stated as a test because the alternative — merge
    /// by position — is what a reader might assume and would silently keep
    /// items the model deliberately dropped.
    #[tokio::test]
    async fn a_second_call_replaces_the_list_rather_than_merging_into_it() {
        let (_root, ctx) = context(4096, 4096);
        update(&ctx, vec![item("first", "done"), item("second", "pending")]).await;
        update(&ctx, vec![item("only survivor", "pending")]).await;

        let plan = ctx.plan_handle().snapshot();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].content, "only survivor");
    }

    #[tokio::test]
    async fn an_empty_list_clears_the_plan_and_states_nothing_in_the_prompt() {
        let (_root, ctx) = context(4096, 4096);
        update(&ctx, vec![item("first", "pending")]).await;
        assert!(ctx.plan_handle().for_prompt().is_some());

        update(&ctx, Vec::new()).await;
        assert!(ctx.plan_handle().snapshot().is_empty());
        assert_eq!(ctx.plan_handle().for_prompt(), None);
    }

    #[tokio::test]
    async fn an_unknown_status_is_an_argument_error_rather_than_a_default() {
        let (_root, ctx) = context(4096, 4096);
        // Driven through `Tool::execute` rather than the test harness, which
        // flattens a `ToolError` into `anyhow` and would hide which variant a
        // bad status produces. The variant is the point: `InvalidArguments` is
        // what tells the model to fix its call rather than that the tool broke.
        let error = UpdatePlanTool
            .execute(
                &serde_json::json!({ "items": [item("first", "blocked")] }).to_string(),
                &ctx,
                crate::tools::ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap_err();

        assert!(
            matches!(error, crate::tools::ToolError::InvalidArguments(_)),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn an_empty_item_is_rejected_before_it_reaches_the_ledger() {
        let (_root, ctx) = context(4096, 4096);
        update(&ctx, vec![item("survivor", "pending")]).await;

        let error = execute(
            &UpdatePlanTool,
            serde_json::json!({ "items": [item("kept", "pending"), item("   ", "pending")] }),
            &ctx,
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("item 1"), "{error}");
        // The rejected call must not have half-applied: the previous plan
        // stands, because the check runs before the replace.
        let plan = ctx.plan_handle().snapshot();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].content, "survivor");
    }

    #[tokio::test]
    async fn a_plan_past_the_item_ceiling_is_rejected() {
        let (_root, ctx) = context(4096, 4096);
        let items: Vec<_> = (0..=MAX_ITEMS)
            .map(|n| item(&n.to_string(), "pending"))
            .collect();

        let error = execute(&UpdatePlanTool, serde_json::json!({ "items": items }), &ctx)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("at most"), "{error}");
    }

    /// Tool calls in one response run concurrently and each gets only
    /// `&ExecutionContext`, so the ledger has to be the shared thing. Two
    /// handles taken separately must see one list, not two.
    #[test]
    fn two_handles_from_one_context_share_the_same_plan() {
        let root = tempfile::tempdir().unwrap();
        let ctx = ExecutionContext::with_test_policy(root.path().to_path_buf());

        ctx.plan_handle().replace(vec![PlanItem {
            content: "written through one handle".into(),
            status: PlanStatus::InProgress,
        }]);

        assert_eq!(ctx.plan_handle().snapshot().len(), 1);
    }

    #[test]
    fn the_prompt_form_marks_each_status_distinctly() {
        let root = tempfile::tempdir().unwrap();
        let ctx = ExecutionContext::with_test_policy(root.path().to_path_buf());
        ctx.plan_handle().replace(vec![
            PlanItem {
                content: "finished".into(),
                status: PlanStatus::Done,
            },
            PlanItem {
                content: "current".into(),
                status: PlanStatus::InProgress,
            },
            PlanItem {
                content: "later".into(),
                status: PlanStatus::Pending,
            },
        ]);

        let rendered = ctx.plan_handle().for_prompt().unwrap();
        assert!(rendered.contains("[x] finished"), "{rendered}");
        assert!(rendered.contains("[>] current"), "{rendered}");
        assert!(rendered.contains("[ ] later"), "{rendered}");
    }
}
