//! Transcript region: committed scrollback plus the live tail.
//!
//! `TranscriptView` owns region orchestration and separator placement. The
//! content-specific renderers live in the private [`render`] submodule.

mod header;
mod render;

pub(crate) use render::{
    LiveRenderLiveness, render_cemented_block, render_child_live_item, render_item_with_policy,
    render_item_with_policy_for_activity_rail, render_running,
};
#[cfg(test)]
pub(crate) use render::{render_cemented_item, render_item, render_tool};

use crate::ui::components::{RegionView, TranscriptHints, ViewContext};
use crate::ui::transcript::LiveContent;
use pluto_tui::frame::CementPrefix;
use pluto_tui::render::Region;

/// Lays out the transcript: every rendered cemented item is a semantic block,
/// separated from the next rendered block (or live content) by one cement-owned
/// blank row.
#[derive(Debug)]
pub struct TranscriptView;

/// Bounded cursor and layout facts for append-only settled transcript history.
/// The item index lets updates format only newly settled blocks; the visible
/// boundary and row counts preserve separator and state-band behavior when
/// those blocks are hidden by the current layout.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct TranscriptHistoryState {
    pub processed_items: usize,
    pub truncated_tools: usize,
    pub last_visible_id: Option<u64>,
    pub last_visible_needs_state_band_boundary: bool,
    pub last_visible_rows: usize,
    pub separator_owner: Option<u64>,
    pub canonical_rows: usize,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct TranscriptRender {
    pub hints: TranscriptHints,
    pub history: TranscriptHistoryState,
    pub first_id_prefix: Option<CementPrefix>,
}

impl RegionView<TranscriptHints> for TranscriptView {
    fn render(&self, ctx: &mut ViewContext) -> TranscriptHints {
        Self::render_tracked(ctx, None).hints
    }
}

impl TranscriptView {
    /// Render only settled items after `previous`, then the current volatile
    /// tail. A separator may extend the prior id; its row offset is returned so
    /// scrollback can append it without formatting or replaying that history.
    pub(crate) fn render_tracked(
        ctx: &mut ViewContext,
        previous: Option<TranscriptHistoryState>,
    ) -> TranscriptRender {
        let cemented = ctx.env.screen.transcript().cemented();
        // A cursor past the end of the list means the transcript shrank since
        // the cache was taken (`/clear`, compaction). Nothing in that state
        // describes this transcript — `canonical_rows`, the visible boundary and
        // the separator's owner all name items that are gone — so it is dropped
        // and the frame is laid out whole, which is what the caller's canonical
        // frame produces anyway.
        let previous = previous.filter(|previous| previous.processed_items <= cemented.len());
        let mut history = previous.unwrap_or_default();
        // A cached cursor is inside the list by the filter above, and a fresh
        // state starts at zero, so this is the index to render from either way.
        let start = history.processed_items;
        // `/expand <n>` ordinals are stable because the prior count is cached;
        // the key path never scans the settled prefix to rediscover it.
        for item in cemented.iter().skip(start) {
            let truncated_ordinal = item.is_expandable_tool().then(|| {
                history.truncated_tools += 1;
                history.truncated_tools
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

            // A rail is one visual unit. A live separator already emitted for
            // the same block also owns this boundary after the live item settles.
            if let Some(cement_id) = history
                .last_visible_id
                .filter(|id| !item.continues_rail() && history.separator_owner != Some(*id))
            {
                Self::push_separator(ctx, &mut history, cement_id);
            }
            let row_count = spans.len();
            for row in spans {
                ctx.push(Region::Cement, row, Some(item.id));
            }
            history.last_visible_id = Some(item.id);
            history.last_visible_needs_state_band_boundary =
                !matches!(item.content, LiveContent::SessionUpdate(_));
            history.last_visible_rows = row_count;
            history.canonical_rows = history.canonical_rows.saturating_add(row_count);
        }
        history.processed_items = cemented.len();

        let mut hints = Self::render_live(ctx, &mut history);
        hints.cement_before_front_surface = history.last_visible_id.is_some()
            && ctx.lines.iter().all(|line| line.region != Region::Live);
        let first_id_prefix = previous.and_then(|previous| {
            let first_cement = ctx
                .lines
                .iter()
                .find(|line| line.region == Region::Cement)?;
            let id = first_cement.cement_id?;
            (Some(id) == previous.last_visible_id).then_some(CementPrefix {
                id,
                rows: previous.last_visible_rows,
            })
        });
        TranscriptRender {
            hints,
            history,
            first_id_prefix,
        }
    }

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
        let mut history = TranscriptHistoryState {
            last_visible_id: preceding,
            last_visible_needs_state_band_boundary: preceding_needs_state_band_boundary,
            separator_owner: preceding,
            ..TranscriptHistoryState::default()
        };
        Self::render_live(ctx, &mut history)
    }

    /// The state band replaces model/provider status chrome, not detailed live
    /// activity. Markdown remains `Region::Live` so the existing safe
    /// paragraph-boundary cement policy still applies to model content. Tool
    /// preparation and activity are also `Region::Live`: the state band yields
    /// while they are active, and the compact rail remains the sole owner of
    /// their receipts and liveness.
    fn render_live(ctx: &mut ViewContext, history: &mut TranscriptHistoryState) -> TranscriptHints {
        let mut hints = TranscriptHints {
            state_band_boundary: history.last_visible_needs_state_band_boundary,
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
            ctx.env.screen.transcript(),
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
                ctx.env.screen.transcript().children(),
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
                ctx.env.screen.transcript().children(),
            ),
            LiveContent::Empty
            | LiveContent::Spinner { .. }
            | LiveContent::WaitingChildren
            | LiveContent::ToolComplete { .. }
            | LiveContent::ToolExpanded { .. }
            | LiveContent::ToolGroup { .. }
            | LiveContent::ToolGroupExpanded { .. }
            | LiveContent::SessionHeader { .. }
            | LiveContent::ChildAttachment { .. }
            | LiveContent::ChildOutcome { .. }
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
            && let Some(cement_id) = history.last_visible_id
        {
            if history.separator_owner != Some(cement_id) {
                Self::push_separator(ctx, history, cement_id);
            }
            hints.cement_live_separator = true;
        }
        for row in live_spans {
            ctx.push(Region::Live, row, None);
        }
        hints
    }

    fn push_separator(ctx: &mut ViewContext, history: &mut TranscriptHistoryState, id: u64) {
        ctx.push_plain(Region::Cement, "", Some(id));
        history.canonical_rows = history.canonical_rows.saturating_add(1);
        if history.last_visible_id == Some(id) {
            history.last_visible_rows = history.last_visible_rows.saturating_add(1);
        }
        history.separator_owner = Some(id);
    }
}
