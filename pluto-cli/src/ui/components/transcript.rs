//! Transcript region: committed scrollback plus the live tail.
//!
//! `TranscriptView` owns region orchestration and separator placement. The
//! content-specific renderers live in the private [`render`] submodule.

mod header;
mod render;

pub(crate) use render::{
    LiveRenderLiveness, render_cemented_block, render_item_with_policy,
    render_item_with_policy_for_activity_rail,
};
#[cfg(test)]
pub(crate) use render::{render_cemented_item, render_item, render_tool};

use crate::ui::components::{RegionView, TranscriptHints, ViewContext};
use crate::ui::transcript::LiveContent;
use pluto_tui::render::Region;

use self::render::render_running;

/// Lays out the transcript: every rendered cemented item is a semantic block,
/// separated from the next rendered block (or live content) by one cement-owned
/// blank row.
#[derive(Debug)]
pub struct TranscriptView;

impl RegionView<TranscriptHints> for TranscriptView {
    fn render(&self, ctx: &mut ViewContext) -> TranscriptHints {
        // 1-based ordinal of each truncated tool in this frame, computed here
        // where the whole cemented list is visible (stable within the frame;
        // also the numbering `/expand <n>` uses — see render_tool).
        let mut truncated_seen = 0usize;
        let mut preceding_block_id = None;
        let mut preceding_needs_state_band_boundary = false;
        for item in ctx.env.screen.transcript().cemented() {
            let truncated_ordinal = item.content.is_expandable_tool().then(|| {
                truncated_seen += 1;
                truncated_seen
            });
            let spans = render_cemented_block(
                item,
                ctx.width,
                ctx.env.screen.turn().tick(),
                ctx.theme,
                ctx.env.screen.statusline_state().layout(),
                truncated_ordinal,
            );
            if spans.is_empty() {
                continue;
            }
            // A rail is one visual unit: the usual block separator would cut
            // its gutter in half.
            if let Some(cement_id) = preceding_block_id.filter(|_| !item.continues_rail()) {
                ctx.push_plain(Region::Cement, "", Some(cement_id));
            }
            for row in spans {
                ctx.push(Region::Cement, row, Some(item.id));
            }
            preceding_block_id = Some(item.id);
            preceding_needs_state_band_boundary =
                !matches!(item.content, LiveContent::SessionUpdate(_));
        }

        Self::render_live(
            ctx,
            preceding_block_id,
            preceding_needs_state_band_boundary,
            true,
        )
    }
}

impl TranscriptView {
    /// Render only volatile transcript content. Resize previews use this path
    /// so their cost and model access are independent of transcript length.
    pub(crate) fn render_live_only(ctx: &mut ViewContext) -> TranscriptHints {
        let preceding = ctx
            .env
            .screen
            .transcript()
            .cemented()
            .last()
            .map(|item| item.id);
        let preceding_needs_state_band_boundary = ctx
            .env
            .screen
            .transcript()
            .cemented()
            .last()
            .is_some_and(|item| !matches!(item.content, LiveContent::SessionUpdate(_)));
        Self::render_live(ctx, preceding, preceding_needs_state_band_boundary, false)
    }

    /// The state band replaces model/provider status chrome, not detailed live
    /// activity. Markdown remains `Region::Live` so the existing safe
    /// paragraph-boundary cement policy still applies to model content. Tool
    /// preparation and activity are also `Region::Live`: the state band yields
    /// while they are active, and the compact rail remains the sole owner of
    /// their receipts and liveness.
    fn render_live(
        ctx: &mut ViewContext,
        preceding_block_id: Option<u64>,
        preceding_needs_state_band_boundary: bool,
        emit_history_separator: bool,
    ) -> TranscriptHints {
        let mut hints = TranscriptHints {
            state_band_boundary: preceding_needs_state_band_boundary,
            ..TranscriptHints::default()
        };
        let liveness = LiveRenderLiveness::new(
            ctx.env.screen.transcript().live_elapsed(
                ctx.env.screen.turn().elapsed(),
                ctx.env.screen.turn().reasoning_elapsed(),
            ),
            ctx.env.screen.turn().model_update_age(),
        );
        let mut live_spans = render_running(
            ctx.env.screen,
            ctx.width,
            ctx.env.screen.turn().tick(),
            ctx.theme,
        );
        let has_activity_live = !live_spans.is_empty();
        let mut activity_detail = match ctx.env.screen.transcript().live() {
            LiveContent::ToolCallPreparation(_)
            | LiveContent::Markdown(_)
            | LiveContent::Reasoning(_)
            | LiveContent::Error(_)
            | LiveContent::BudgetExhausted { .. }
            | LiveContent::ApprovalRejected { .. }
            | LiveContent::Notice(_)
            | LiveContent::Echo(_)
            | LiveContent::ThoughtReceipt { .. }
            | LiveContent::ActivityReceipt(_)
            | LiveContent::ActivityExpanded(_)
            | LiveContent::ReasoningExpanded(_) => render_item_with_policy_for_activity_rail(
                ctx.env.screen.transcript().live(),
                ctx.width,
                ctx.env.screen.turn().tick(),
                liveness,
                ctx.theme,
                ctx.env.screen.statusline_state().layout(),
            ),
            // The state band already reports this model phase. A generic
            // `Working` rail row adds no activity detail and makes the two
            // surfaces announce the same fact with different words. Keep a
            // pinned reasoning headline when one exists, but hide the
            // incomplete/empty fallback here.
            LiveContent::Activity(activity)
                if activity.calls.is_empty()
                    && activity.preparing.is_none()
                    && activity.heading.is_none() =>
            {
                Vec::new()
            }
            LiveContent::Activity(_) => render_item_with_policy_for_activity_rail(
                ctx.env.screen.transcript().live(),
                ctx.width,
                ctx.env.screen.turn().tick(),
                liveness,
                ctx.theme,
                ctx.env.screen.statusline_state().layout(),
            ),
            LiveContent::Empty
            | LiveContent::Spinner { .. }
            | LiveContent::ToolComplete { .. }
            | LiveContent::ToolExpanded { .. }
            | LiveContent::ToolGroup { .. }
            | LiveContent::ToolGroupExpanded { .. }
            | LiveContent::SessionHeader { .. }
            | LiveContent::SessionUpdate(_) => Vec::new(),
        };
        let has_activity_detail = !activity_detail.is_empty();
        live_spans.append(&mut activity_detail);
        let is_activity_live = has_activity_live
            || matches!(
                ctx.env.screen.transcript().live(),
                LiveContent::ToolCallPreparation(_)
                    | LiveContent::Activity(_)
                    | LiveContent::ActivityReceipt(_)
                    | LiveContent::ActivityExpanded(_)
            );
        hints.live_activity = is_activity_live && (has_activity_live || has_activity_detail);
        if !live_spans.is_empty()
            && let Some(cement_id) = preceding_block_id
        {
            if emit_history_separator {
                ctx.push_plain(Region::Cement, "", Some(cement_id));
            }
            hints.cement_live_separator = true;
        }
        for row in live_spans {
            ctx.push(Region::Live, row, None);
        }
        hints
    }
}
