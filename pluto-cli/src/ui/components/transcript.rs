//! Transcript region: committed scrollback plus the live tail.
//!
//! `TranscriptView` owns region orchestration and separator placement. The
//! content-specific renderers live in the private [`render`] submodule.

mod header;
mod render;

pub(crate) use render::{
    LiveRenderLiveness, is_promoted_call, reasoning_may_clip, render_cemented_block,
    render_item_with_policy, render_item_with_policy_for_activity_rail,
};
#[cfg(test)]
pub(crate) use render::{render_cemented_item, render_item, render_tool};

use crate::ui::components::{RegionView, TranscriptHints, ViewContext};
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
        for item in ctx.env.screen.cemented() {
            let truncated_ordinal = item.content.is_expandable_tool().then(|| {
                truncated_seen += 1;
                truncated_seen
            });
            let spans = render_cemented_block(
                item,
                ctx.width,
                ctx.env.screen.tick,
                ctx.theme,
                ctx.env.screen.layout,
                truncated_ordinal,
                ctx.env.screen.experiments(),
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
        }

        if ctx.env.screen.experiments().state_band() {
            Self::render_state_band_live(ctx, preceding_block_id, true)
        } else {
            Self::render_live(ctx, preceding_block_id, true)
        }
    }
}

impl TranscriptView {
    /// Render only volatile transcript content. Resize previews use this path
    /// so their cost and model access are independent of transcript length.
    pub(crate) fn render_live_only(ctx: &mut ViewContext) -> TranscriptHints {
        if ctx.env.screen.experiments().state_band() {
            let preceding = ctx.env.screen.cemented().last().map(|item| item.id);
            return Self::render_state_band_live(ctx, preceding, false);
        }
        let preceding = ctx.env.screen.cemented().last().map(|item| item.id);
        Self::render_live(ctx, preceding, false)
    }

    fn render_live(
        ctx: &mut ViewContext,
        preceding_block_id: Option<u64>,
        emit_history_separator: bool,
    ) -> TranscriptHints {
        let mut hints = TranscriptHints::default();
        let mut live_spans =
            render_running(ctx.env.screen, ctx.width, ctx.env.screen.tick, ctx.theme);
        live_spans.extend(render_item_with_policy(
            ctx.env.screen.live(),
            ctx.width,
            ctx.env.screen.tick,
            LiveRenderLiveness::new(
                ctx.env.screen.live_elapsed(),
                ctx.env.screen.model_update_age(),
            ),
            ctx.theme,
            ctx.env.screen.layout,
            ctx.env.screen.experiments(),
        ));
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

    /// The state band replaces model/provider status chrome, not detailed live
    /// activity. Markdown remains `Region::Live` so the existing safe
    /// paragraph-boundary cement policy still applies to model content. Tool
    /// preparation and activity are also `Region::Live`: the state band yields
    /// while they are active, and the compact rail remains the sole owner of
    /// their receipts and liveness.
    fn render_state_band_live(
        ctx: &mut ViewContext,
        preceding_block_id: Option<u64>,
        emit_history_separator: bool,
    ) -> TranscriptHints {
        let mut hints = TranscriptHints::default();
        let liveness = LiveRenderLiveness::new(
            ctx.env.screen.live_elapsed(),
            ctx.env.screen.model_update_age(),
        );
        let mut live_spans =
            render_running(ctx.env.screen, ctx.width, ctx.env.screen.tick, ctx.theme);
        let has_activity_live = !live_spans.is_empty();
        let mut activity_detail = match ctx.env.screen.live() {
            crate::ui::screen::LiveContent::ToolCallPreparation(_)
            | crate::ui::screen::LiveContent::Markdown(_)
            | crate::ui::screen::LiveContent::Error(_)
            | crate::ui::screen::LiveContent::BudgetExhausted { .. }
            | crate::ui::screen::LiveContent::ApprovalRejected { .. }
            | crate::ui::screen::LiveContent::Notice(_)
            | crate::ui::screen::LiveContent::Echo(_)
            | crate::ui::screen::LiveContent::ThoughtReceipt(_)
            | crate::ui::screen::LiveContent::ActivityReceipt(_)
            | crate::ui::screen::LiveContent::ActivityExpanded(_)
            | crate::ui::screen::LiveContent::ReasoningExpanded(_) => {
                render_item_with_policy_for_activity_rail(
                    ctx.env.screen.live(),
                    ctx.width,
                    ctx.env.screen.tick,
                    liveness,
                    ctx.theme,
                    ctx.env.screen.layout,
                    ctx.env.screen.experiments(),
                )
            }
            // The state band already reports this model phase. A generic
            // `Working…` rail row adds no activity detail and makes the two
            // surfaces announce the same fact with different words. Keep a
            // pinned reasoning headline when one exists, but hide the
            // incomplete/empty fallback here.
            crate::ui::screen::LiveContent::Activity(activity)
                if activity.calls.is_empty()
                    && activity.preparing.is_none()
                    && activity.heading.is_none() =>
            {
                Vec::new()
            }
            crate::ui::screen::LiveContent::Activity(_) => {
                render_item_with_policy_for_activity_rail(
                    ctx.env.screen.live(),
                    ctx.width,
                    ctx.env.screen.tick,
                    liveness,
                    ctx.theme,
                    ctx.env.screen.layout,
                    ctx.env.screen.experiments(),
                )
            }
            crate::ui::screen::LiveContent::Empty
            | crate::ui::screen::LiveContent::Spinner { .. }
            | crate::ui::screen::LiveContent::Reasoning(_)
            | crate::ui::screen::LiveContent::ToolComplete { .. }
            | crate::ui::screen::LiveContent::ToolExpanded { .. }
            | crate::ui::screen::LiveContent::ToolGroup { .. }
            | crate::ui::screen::LiveContent::ToolGroupExpanded { .. }
            | crate::ui::screen::LiveContent::SessionHeader { .. }
            | crate::ui::screen::LiveContent::SessionUpdate(_) => Vec::new(),
        };
        let has_activity_detail = !activity_detail.is_empty();
        live_spans.append(&mut activity_detail);
        let is_activity_live = has_activity_live
            || matches!(
                ctx.env.screen.live(),
                crate::ui::screen::LiveContent::ToolCallPreparation(_)
                    | crate::ui::screen::LiveContent::Activity(_)
                    | crate::ui::screen::LiveContent::ActivityReceipt(_)
                    | crate::ui::screen::LiveContent::ActivityExpanded(_)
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
