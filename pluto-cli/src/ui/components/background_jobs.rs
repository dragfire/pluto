//! Volatile background shell job list, detail overlay, and docked summary bar.

use std::time::Instant;

use crossterm::style::Color;
use pluto_engine::tools::BackgroundTaskStatus;
use pluto_tui::geometry::str_width;
use pluto_tui::render::Region;
use pluto_tui::text::{styled, truncate_plain, wrap_text};

use crate::ui::background_jobs::{BackgroundJobsMode, BackgroundJobsState};
use crate::ui::components::ViewContext;

pub(crate) struct BackgroundJobsView;

pub(crate) const DETAIL_FOOTER: &str =
    "← to go back · x to stop · enter/space to close · esc to close";
pub(crate) const LIST_FOOTER: &str = "↑/↓ to choose · enter to open · x to stop · esc to close";

fn status_label(status: BackgroundTaskStatus) -> &'static str {
    match status {
        BackgroundTaskStatus::Running => "running",
        BackgroundTaskStatus::Cancelling => "cancelling",
        BackgroundTaskStatus::Exited => "exited",
        BackgroundTaskStatus::Killed => "killed",
        BackgroundTaskStatus::TimedOut => "timed_out",
        BackgroundTaskStatus::Failed => "failed",
    }
}

fn format_duration_secs(secs: u64) -> String {
    if secs >= 3600 {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

fn runtime_label(started_at: Instant, ended_at: Option<Instant>) -> String {
    let end = ended_at.unwrap_or_else(Instant::now);
    let secs = end.saturating_duration_since(started_at).as_secs();
    format_duration_secs(secs)
}

fn clean_line(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_control()).collect()
}

fn clean_multiline(text: &str) -> String {
    text.chars()
        .filter(|ch| *ch == '\n' || !ch.is_control())
        .collect()
}

fn push_bounded(
    ctx: &mut ViewContext,
    used: &mut usize,
    budget: usize,
    text: &str,
    style: Option<Color>,
) {
    if *used >= budget || ctx.width == 0 {
        return;
    }
    let width = ctx.width as usize;
    let clean = clean_line(text);
    let clipped = truncate_plain(&clean, width);
    match style {
        Some(style) => ctx.push(Region::Palette, vec![styled(&clipped, style)], None),
        None => ctx.push_plain(Region::Palette, clipped, None),
    }
    *used += 1;
}

fn box_top(width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let inner = width.saturating_sub(2);
    let raw = format!("╭{}╮", "─".repeat(inner));
    truncate_plain(&raw, width)
}

fn box_bottom(width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let inner = width.saturating_sub(2);
    let raw = format!("╰{}╯", "─".repeat(inner));
    truncate_plain(&raw, width)
}

fn box_row(content: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if width < 5 {
        return truncate_plain(&format!("│{content}"), width);
    }
    let inner = width - 4;
    let text = truncate_plain(&clean_line(content), inner);
    let pad = inner.saturating_sub(usize::from(str_width(&text)));
    let raw = format!("│ {text}{} │", " ".repeat(pad));
    truncate_plain(&raw, width)
}

fn selected_index(state: &BackgroundJobsState) -> usize {
    state
        .selected_task_id
        .as_deref()
        .and_then(|id| state.jobs.iter().position(|job| job.task_id.as_str() == id))
        .unwrap_or(0)
}

impl BackgroundJobsView {
    pub(crate) fn render_limited(ctx: &mut ViewContext, state: &BackgroundJobsState, rows: usize) {
        if rows == 0 || ctx.width == 0 {
            return;
        }
        let start = ctx.lines.len();
        let mut used = 0usize;
        match state.mode {
            BackgroundJobsMode::List => Self::render_list(ctx, state, rows, &mut used),
            BackgroundJobsMode::Detail => Self::render_detail(ctx, state, rows, &mut used),
        }
        // Hard guarantee that neither overlays nor callers ever see more than
        // the budget passed in, even if a section forgot to check `used`.
        ctx.lines.truncate(start.saturating_add(rows));
    }

    fn render_list(
        ctx: &mut ViewContext,
        state: &BackgroundJobsState,
        budget: usize,
        used: &mut usize,
    ) {
        let width = ctx.width as usize;
        push_bounded(
            ctx,
            used,
            budget,
            "Background jobs",
            Some(ctx.theme.foreground),
        );
        if budget >= 2 {
            push_bounded(
                ctx,
                used,
                budget,
                &"─".repeat(width.max(1)),
                Some(ctx.theme.muted),
            );
        }
        if let Some(notice) = &state.notice {
            push_bounded(ctx, used, budget, notice, Some(ctx.theme.muted));
        }
        if state.jobs.is_empty() {
            push_bounded(
                ctx,
                used,
                budget,
                "No background jobs in this session.",
                Some(ctx.theme.muted),
            );
            let remaining = budget.saturating_sub(*used);
            if remaining > 1 {
                push_bounded(ctx, used, budget, "", None);
            }
            push_bounded(ctx, used, budget, LIST_FOOTER, Some(ctx.theme.muted));
            return;
        }

        let footer_rows = usize::from(budget.saturating_sub(*used) >= 2);
        let row_capacity = budget.saturating_sub(*used).saturating_sub(footer_rows);
        let selected = selected_index(state);
        let count = state.jobs.len();
        let visible = row_capacity.min(count);
        let start = if visible >= count || selected < visible {
            0
        } else {
            (selected + 1).saturating_sub(visible)
        };
        let end = start.saturating_add(visible).min(count);
        for (idx, job) in state.jobs[start..end].iter().enumerate() {
            let absolute = start + idx;
            let is_selected = absolute == selected || (count == 1 && absolute == 0);
            let marker = if is_selected { "❯ " } else { "  " };
            let elapsed = runtime_label(job.started_at, job.ended_at);
            let text = format!(
                "{marker}{} · {} · {}",
                status_label(job.status),
                elapsed,
                clean_line(&job.command_preview)
            );
            let style = if is_selected {
                Some(ctx.theme.prompt)
            } else {
                Some(ctx.theme.foreground)
            };
            push_bounded(ctx, used, budget.saturating_sub(footer_rows), &text, style);
        }
        while *used < budget.saturating_sub(footer_rows) && *used < budget {
            // Fill unused list budget only with blank lines before footer, and
            // never pad more rows than remaining budget.
            push_bounded(ctx, used, budget.saturating_sub(footer_rows), "", None);
        }
        if footer_rows > 0 {
            push_bounded(ctx, used, budget, LIST_FOOTER, Some(ctx.theme.muted));
        }
    }

    fn render_detail(
        ctx: &mut ViewContext,
        state: &BackgroundJobsState,
        budget: usize,
        used: &mut usize,
    ) {
        let width = ctx.width as usize;
        let detail = state.detail.as_ref().filter(|detail| {
            state.detail_task_id.as_deref() == Some(detail.summary.task_id.as_str())
        });

        let fallback_summary = state
            .detail_task_id
            .as_deref()
            .and_then(|id| state.jobs.iter().find(|job| job.task_id == id));

        let (status, elapsed, command, command_truncated, lines, has_more, error_detail, task_id) =
            if let Some(detail) = detail {
                (
                    detail.summary.status,
                    runtime_label(detail.summary.started_at, detail.summary.ended_at),
                    detail.command.clone(),
                    detail.command_truncated,
                    detail.lines.as_slice(),
                    detail.has_more_lines,
                    detail.detail.clone(),
                    detail.summary.task_id.as_str(),
                )
            } else if let Some(summary) = fallback_summary {
                (
                    summary.status,
                    runtime_label(summary.started_at, summary.ended_at),
                    summary.command_preview.clone(),
                    false,
                    &[][..],
                    false,
                    None,
                    summary.task_id.as_str(),
                )
            } else {
                let id = state.detail_task_id.as_deref().unwrap_or("unknown");
                push_bounded(
                    ctx,
                    used,
                    budget,
                    &format!("Background job {id} is no longer retained."),
                    Some(ctx.theme.muted),
                );
                push_bounded(ctx, used, budget, DETAIL_FOOTER, Some(ctx.theme.muted));
                return;
            };

        // Very small terminals get core status rows in priority order and never
        // exceed the budget.
        if budget < 6 {
            let short_id: String = task_id.chars().take(14).collect();
            push_bounded(
                ctx,
                used,
                budget,
                &format!("Background job {short_id}"),
                Some(ctx.theme.foreground),
            );
            push_bounded(
                ctx,
                used,
                budget,
                &format!("Status:   {}", status_label(status)),
                None,
            );
            push_bounded(ctx, used, budget, &format!("Runtime:  {elapsed}"), None);
            push_bounded(ctx, used, budget, DETAIL_FOOTER, Some(ctx.theme.muted));
            return;
        }

        let heading = command
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("Background command");
        let heading = if heading.chars().count() > 120 {
            heading.chars().take(120).collect::<String>()
        } else {
            heading.to_string()
        };
        let subtitle = if detail
            .map(|d| d.summary.owner.as_str())
            .or_else(|| fallback_summary.map(|s| s.owner.as_str()))
            .unwrap_or("root")
            == "root"
        {
            "shell".to_string()
        } else {
            let owner = detail
                .map(|d| d.summary.owner.as_str())
                .or_else(|| fallback_summary.map(|s| s.owner.as_str()))
                .unwrap_or("root");
            format!("shell · {}", clean_line(owner))
        };

        let command_text = clean_multiline(&command);
        let cmd_wrap_width = (ctx.width.max(2)).saturating_sub(2);
        let wrapped_command = wrap_text(&command_text, cmd_wrap_width);
        let command_lines_all = if wrapped_command.is_empty() {
            vec![String::new()]
        } else {
            wrapped_command
        };

        // Fixed core reservation: heading (1), subtitle (1), Status (1),
        // Runtime (1), footer (1) = 5 rows. Remaining rows split flexibly with
        // priority to the Output box body over wrapping long commands.
        let core_reserved = 5usize;
        let flex = budget.saturating_sub(core_reserved);

        // Output skeleton is: blank (optional), Output label, top border,
        // body lines, bottom border, Showing label.
        let out_min_skeleton = 4usize; // Output label + top + bottom + Showing
        let mut alloc_out_body = 0usize;
        let mut used_out_fixed = 0usize;
        if flex >= out_min_skeleton {
            alloc_out_body = lines.len().min(10).min(flex - out_min_skeleton);
            used_out_fixed = out_min_skeleton + alloc_out_body;
        }
        let mut leading_blank_for_output = false;
        if used_out_fixed > 0
            && flex.saturating_sub(used_out_fixed) >= 1
            && flex.saturating_sub(used_out_fixed + 1) >= 2
        {
            leading_blank_for_output = true;
        }
        let out_total = if used_out_fixed > 0 {
            used_out_fixed + usize::from(leading_blank_for_output)
        } else {
            0
        };

        let cmd_budget = flex.saturating_sub(out_total);
        let alloc_cmd_label = usize::from(cmd_budget >= 1);
        let mut cmd_body_slots = cmd_budget.saturating_sub(alloc_cmd_label);
        let command_truncated_rows = command_lines_all.len() > cmd_body_slots;

        push_bounded(ctx, used, budget, &heading, Some(ctx.theme.foreground));
        push_bounded(ctx, used, budget, &subtitle, Some(ctx.theme.muted));
        push_bounded(
            ctx,
            used,
            budget,
            &format!("Status:   {}", status_label(status)),
            Some(ctx.theme.status),
        );
        push_bounded(ctx, used, budget, &format!("Runtime:  {elapsed}"), None);

        if alloc_cmd_label > 0 && cmd_budget > 0 {
            push_bounded(
                ctx,
                used,
                budget.saturating_sub(out_total),
                if command_truncated {
                    "Command (truncated):"
                } else {
                    "Command:"
                },
                Some(ctx.theme.foreground),
            );
            if command_truncated_rows && cmd_body_slots >= 1 {
                let keep = cmd_body_slots.saturating_sub(1);
                for line in command_lines_all.iter().take(keep) {
                    push_bounded(
                        ctx,
                        used,
                        budget.saturating_sub(out_total),
                        &format!("  {line}"),
                        None,
                    );
                }
                push_bounded(
                    ctx,
                    used,
                    budget.saturating_sub(out_total),
                    "  …",
                    Some(ctx.theme.muted),
                );
            } else {
                cmd_body_slots = cmd_body_slots.min(command_lines_all.len());
                for line in command_lines_all.iter().take(cmd_body_slots) {
                    push_bounded(
                        ctx,
                        used,
                        budget.saturating_sub(out_total),
                        &format!("  {line}"),
                        None,
                    );
                }
            }
        }

        if used_out_fixed > 0 {
            if leading_blank_for_output {
                push_bounded(ctx, used, budget, "", None);
            }
            push_bounded(ctx, used, budget, "Output", Some(ctx.theme.foreground));
            push_bounded(ctx, used, budget, &box_top(width), Some(ctx.theme.muted));
            let mut shown = 0usize;
            let take = alloc_out_body.min(lines.len());
            let start_idx = lines.len().saturating_sub(take);
            for line in lines.iter().skip(start_idx) {
                let before = *used;
                let content = format!("{:>5}s  {}", line.elapsed_secs, clean_line(&line.text));
                push_bounded(
                    ctx,
                    used,
                    budget.saturating_sub(2),
                    &box_row(&content, width),
                    None,
                );
                if *used > before {
                    shown += 1;
                }
            }
            push_bounded(
                ctx,
                used,
                budget.saturating_sub(1),
                &box_bottom(width),
                Some(ctx.theme.muted),
            );
            let more = if has_more { " · more above" } else { "" };
            push_bounded(
                ctx,
                used,
                budget,
                &format!("Showing {shown} lines{more}"),
                Some(ctx.theme.muted),
            );
        }

        if let Some(detail_text) = error_detail {
            let spare = budget.saturating_sub(*used).saturating_sub(1);
            if spare > 0 {
                push_bounded(
                    ctx,
                    used,
                    budget.saturating_sub(1),
                    &format!("Detail: {detail_text}"),
                    Some(ctx.theme.muted),
                );
            }
        }
        push_bounded(ctx, used, budget, DETAIL_FOOTER, Some(ctx.theme.muted));
    }
}

pub(crate) struct BackgroundJobsBar;

impl BackgroundJobsBar {
    pub(crate) fn render_into_band(
        ctx: &mut ViewContext,
        active_count: usize,
        max_rows: usize,
    ) -> bool {
        if max_rows == 0 || active_count == 0 || ctx.width == 0 {
            return false;
        }
        let noun = if active_count == 1 { "job" } else { "jobs" };
        let text = format!("• {active_count} background {noun} active · /bg to view");
        let row = truncate_plain(&text, ctx.width as usize);
        ctx.push(
            Region::StateBand,
            vec![styled(&row, ctx.theme.status)],
            None,
        );
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::command::test_registry;
    use crate::ui::components::ViewEnv;
    use crate::ui::screen::Screen;
    use pluto_engine::tools::{BackgroundJobDetail, BackgroundJobSummary};
    use pluto_tui::theme::Theme;
    use std::time::Duration;

    fn sample_summary(
        id: &str,
        status: BackgroundTaskStatus,
        active: bool,
    ) -> BackgroundJobSummary {
        BackgroundJobSummary {
            task_id: id.to_string(),
            status,
            owner: "root".to_string(),
            command_preview: "cargo run --bin server".to_string(),
            started_at: Instant::now() - Duration::from_secs(65),
            ended_at: if active {
                None
            } else {
                Some(Instant::now() - Duration::from_secs(1))
            },
            exit_code: if active { None } else { Some(0) },
            signal: None,
            is_active: active,
        }
    }

    #[test]
    fn runtime_label_formats_and_freezes_at_end() {
        let start = Instant::now();
        let end = start + Duration::from_secs(1924);
        assert_eq!(runtime_label(start, Some(end)), "32m 4s");
        assert_eq!(
            runtime_label(start, Some(start + Duration::from_secs(9))),
            "9s"
        );
    }

    #[test]
    fn bar_renders_static_text_and_zero_alloc_path() {
        let screen = Screen::new();
        let registry = test_registry();
        let theme = Theme::dark();
        let mut ctx = ViewContext::new(
            ViewEnv {
                screen: &screen,
                registry: &registry,
            },
            80,
            &theme,
        );
        assert!(!BackgroundJobsBar::render_into_band(&mut ctx, 0, 10));
        assert_eq!(ctx.lines.len(), 0);
        assert!(BackgroundJobsBar::render_into_band(&mut ctx, 2, 1));
        assert_eq!(ctx.lines.len(), 1);
        assert_eq!(
            ctx.lines[0].plain_text(),
            "• 2 background jobs active · /bg to view"
        );
    }

    #[test]
    fn detail_respects_row_and_width_budget_every_size() {
        let summary = sample_summary(
            "bg_00000000000000000000000000000001",
            BackgroundTaskStatus::Running,
            true,
        );
        let state = BackgroundJobsState {
            mode: BackgroundJobsMode::Detail,
            detail_task_id: Some(summary.task_id.clone()),
            jobs: vec![summary.clone()],
            detail: Some(Box::new(BackgroundJobDetail {
                summary,
                command: "cd ~/dev/nawa; N=baa-baa-black-sheep-northern-little-baskets; caffeinate -i python3 nawa.py final $N --runpod 0.89 2>&1".to_string(),
                command_truncated: false,
                lines: (1..=12)
                    .map(|i| pluto_engine::tools::BackgroundOutputLine {
                        elapsed_secs: i * 90,
                        text: format!("rendering, {} of 2719 are here", i * 100),
                    })
                    .collect(),
                has_more_lines: true,
                detail: None,
            })),
            selected_task_id: Some("bg_00000000000000000000000000000001".to_string()),
            notice: None,
        };
        let screen = Screen::new();
        let registry = test_registry();
        let theme = Theme::dark();
        for width in [1u16, 32, 80, 170] {
            for budget in [0usize, 1, 2, 3, 5, 8, 12, 20, 40] {
                let mut ctx = ViewContext::new(
                    ViewEnv {
                        screen: &screen,
                        registry: &registry,
                    },
                    width,
                    &theme,
                );
                BackgroundJobsView::render_limited(&mut ctx, &state, budget);
                assert!(
                    ctx.lines.len() <= budget,
                    "width {width} budget {budget}: got {} lines",
                    ctx.lines.len()
                );
                for line in &ctx.lines {
                    assert!(
                        usize::from(str_width(&line.plain_text())) <= usize::from(width),
                        "row wider than width {width}: {:?}",
                        line.plain_text()
                    );
                    assert!(!line.plain_text().contains('\x1b'));
                }
            }
        }
    }

    #[test]
    fn detail_renders_box_status_and_exact_footer() {
        let summary = sample_summary(
            "bg_00000000000000000000000000000001",
            BackgroundTaskStatus::Running,
            true,
        );
        let state = BackgroundJobsState {
            mode: BackgroundJobsMode::Detail,
            detail_task_id: Some(summary.task_id.clone()),
            jobs: vec![summary.clone()],
            detail: Some(Box::new(BackgroundJobDetail {
                summary: summary.clone(),
                command: "sleep 30".to_string(),
                command_truncated: false,
                lines: vec![pluto_engine::tools::BackgroundOutputLine {
                    elapsed_secs: 12,
                    text: "hello".to_string(),
                }],
                has_more_lines: false,
                detail: None,
            })),
            selected_task_id: Some(summary.task_id.clone()),
            notice: None,
        };
        let screen = Screen::new();
        let registry = test_registry();
        let theme = Theme::dark();
        let mut ctx = ViewContext::new(
            ViewEnv {
                screen: &screen,
                registry: &registry,
            },
            80,
            &theme,
        );
        BackgroundJobsView::render_limited(&mut ctx, &state, 40);
        let text = ctx
            .lines
            .iter()
            .map(|l| l.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Status:   running"), "{text}");
        assert!(text.contains("Runtime:"), "{text}");
        assert!(text.contains("Command:"), "{text}");
        assert!(text.contains("Output"), "{text}");
        assert!(text.contains("╭"), "{text}");
        assert!(text.contains("Showing 1 lines"), "{text}");
        assert!(text.contains(DETAIL_FOOTER), "{text}");
    }

    #[test]
    fn full_compositor_places_docked_bar_above_composer_and_yields_to_overlay() {
        use crate::ui::view;
        use pluto_engine::tools::{BackgroundOutputLine, BackgroundUiSnapshot};

        let make_snap = || {
            let a = sample_summary(
                "bg_00000000000000000000000000000001",
                BackgroundTaskStatus::Running,
                true,
            );
            let b = sample_summary(
                "bg_00000000000000000000000000000002",
                BackgroundTaskStatus::Running,
                true,
            );
            BackgroundUiSnapshot {
                jobs: vec![a.clone(), b],
                detail: Some(BackgroundJobDetail {
                    summary: a,
                    command: "python3 train.py --runpod".to_string(),
                    command_truncated: false,
                    lines: vec![BackgroundOutputLine {
                        elapsed_secs: 5,
                        text: "step 1".to_string(),
                    }],
                    has_more_lines: false,
                    detail: None,
                }),
            }
        };

        let mut screen = Screen::new();
        screen.update_background_jobs_snapshot(make_snap());
        let registry = test_registry();
        let theme = Theme::dark();
        let frame = view::normalize_with_registry(&mut screen, &theme, 90, 30, &registry);
        let texts: Vec<String> = frame.lines.iter().map(|l| l.plain_text()).collect();
        let bar_idx = texts
            .iter()
            .position(|t| t.contains("• 2 background jobs active · /bg to view"))
            .unwrap_or_else(|| panic!("docked bar missing from frame: {texts:#?}"));
        let composer_idx = texts
            .iter()
            .rposition(|t| t.contains("│ ❯") || (t.contains('❯') && t.contains('│')))
            .expect("composer present in frame");
        assert!(
            bar_idx < composer_idx,
            "bar must sit above composer: bar={bar_idx}, composer={composer_idx}"
        );
        assert!(
            screen.transcript().cemented().is_empty(),
            "volatile docked bar and overlay must never cement transcript items"
        );

        // Open overlay -> bar hidden behind overlay, composer still rendered.
        screen.open_background_jobs(make_snap());
        let frame_overlay = view::normalize_with_registry(&mut screen, &theme, 90, 30, &registry);
        let overlay_texts: Vec<String> =
            frame_overlay.lines.iter().map(|l| l.plain_text()).collect();
        assert!(
            !overlay_texts
                .iter()
                .any(|t| t.contains("• 2 background jobs active")),
            "docked bar must hide while overlay front: {overlay_texts:#?}"
        );
        assert!(
            overlay_texts.iter().any(|t| t.contains("Background jobs")),
            "list overlay rendered: {overlay_texts:#?}"
        );
        assert!(
            overlay_texts.iter().any(|t| t.contains("│ ❯")),
            "composer remains rendered under overlay: {overlay_texts:#?}"
        );

        // Detail via real key on Screen handle_overlay_key, narrow tiny height still keeps composer.
        screen.handle_overlay_key(crate::ui::contract::Key::Enter);
        let tiny = view::normalize_with_registry(&mut screen, &theme, 40, 10, &registry);
        let tiny_texts: Vec<String> = tiny.lines.iter().map(|l| l.plain_text()).collect();
        assert!(
            tiny_texts.iter().any(|t| t.contains('❯')),
            "composer survives tiny height with detail open: {tiny_texts:#?}"
        );
        for t in &tiny_texts {
            assert!(!t.contains('\x1b'));
        }
    }

    #[test]
    fn empty_output_box_keeps_showing_zero_consistent_and_footer_at_budget_nine() {
        let summary = sample_summary(
            "bg_00000000000000000000000000000001",
            BackgroundTaskStatus::Running,
            true,
        );
        let state = BackgroundJobsState {
            mode: BackgroundJobsMode::Detail,
            detail_task_id: Some(summary.task_id.clone()),
            jobs: vec![summary.clone()],
            detail: Some(Box::new(BackgroundJobDetail {
                summary: summary.clone(),
                command: "sleep 30".to_string(),
                command_truncated: false,
                lines: Vec::new(),
                has_more_lines: false,
                detail: None,
            })),
            selected_task_id: Some(summary.task_id.clone()),
            notice: None,
        };
        let screen = Screen::new();
        let registry = test_registry();
        let theme = Theme::dark();
        for budget in 0..=14 {
            let mut ctx = ViewContext::new(
                ViewEnv {
                    screen: &screen,
                    registry: &registry,
                },
                80,
                &theme,
            );
            BackgroundJobsView::render_limited(&mut ctx, &state, budget);
            assert!(ctx.lines.len() <= budget);
        }
        let mut ctx = ViewContext::new(
            ViewEnv {
                screen: &screen,
                registry: &registry,
            },
            80,
            &theme,
        );
        BackgroundJobsView::render_limited(&mut ctx, &state, 9);
        let text = ctx
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Showing 0 lines"), "{text}");
        assert!(text.contains(DETAIL_FOOTER), "{text}");
    }
}
