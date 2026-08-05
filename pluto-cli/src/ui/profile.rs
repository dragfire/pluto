//! Deterministic profiling of the new pipeline's resize-reflow path.
//!
//! This is intentionally an opt-in diagnostic, not a timing assertion: it
//! counts terminal work and verifies the reflow replay stays within the cap.

use std::time::Instant;

use anyhow::{Context, Result};
use termimad::MadSkin;

use crate::theme::Theme;
use crate::ui::backend::{Backend, TerminalCommand};
use crate::ui::command::{CommandRegistry, builtin_registry};
use crate::ui::driver::NewDriver;
use crate::ui::frame::FrameCompiler;
use crate::ui::geometry::Size;
use crate::ui::model::Screen;
use crate::ui::render::{RenderFrame, RenderIntent, RenderLine, encode_line};
use crate::ui::view;

#[derive(Debug, Default)]
struct Work {
    payload_bytes: usize,
    line_breaks: usize,
    purge_count: usize,
}

#[derive(Debug)]
struct CountingBackend {
    terminal: crate::ui::term::VirtualTerminal,
    work: Work,
}

impl CountingBackend {
    fn new(width: u16, height: u16) -> Self {
        Self {
            terminal: crate::ui::term::VirtualTerminal::new(width, height),
            work: Work::default(),
        }
    }

    fn take_work(&mut self) -> Work {
        std::mem::take(&mut self.work)
    }
}

impl Backend for CountingBackend {
    type Error = std::io::Error;

    fn command(&mut self, command: TerminalCommand) -> std::result::Result<(), Self::Error> {
        if matches!(command, TerminalCommand::NewLine) {
            self.work.payload_bytes += 2;
            self.work.line_breaks += 1;
        }
        if matches!(command, TerminalCommand::ClearVisibleAndScrollback) {
            self.work.purge_count += 1;
        }
        self.terminal.command(command)
    }

    fn write(&mut self, line: &RenderLine) -> std::result::Result<(), Self::Error> {
        self.work.payload_bytes += encode_line(line).len();
        self.terminal.write(line)
    }

    fn flush(&mut self) -> std::result::Result<(), Self::Error> {
        Backend::flush(&mut self.terminal)
    }
}

#[derive(Debug, Default)]
pub struct ResizeWorkloadMetrics {
    preview_duration: std::time::Duration,
    reflow_layout_duration: std::time::Duration,
    history_rows_formatted: usize,
    history_rows_replayed: usize,
    payload_bytes: usize,
    purge_count: usize,
    preview_count: usize,
    settled_rebuild_count: usize,
    post_consolidation_rebuild_count: usize,
}

pub fn profile_production_resize_workload(
    registry: &CommandRegistry,
    history_items: usize,
    cap: usize,
) -> Result<ResizeWorkloadMetrics> {
    let final_size = Size::new(100, 30);
    let compiler = FrameCompiler::new(MadSkin::default(), Theme::dark());
    let mut screen = Screen::new();
    for index in 0..history_items {
        screen.input = format!("canonical profile history {index}");
        screen.submit_input();
        screen.cement_live();
    }
    screen.input = "profile resize while streaming".into();
    screen.submit_input();
    screen.on_event(pluto_engine::agent::AgentEvent::ReasoningChunk(
        "## Reasoning\n\nA streaming markdown paragraph with wide text 界. ".repeat(24),
    ));

    let mut driver = NewDriver::new(CountingBackend::new(final_size.width, final_size.height));
    let mut previous = RenderFrame::default();
    let mut metrics = ResizeWorkloadMetrics::default();
    for size in [
        Size::new(44, 12),
        Size::new(120, 36),
        Size::new(52, 16),
        final_size,
    ] {
        driver
            .backend_mut()
            .terminal
            .resize(size.width, size.height);
        driver.on_resize();
        let started = Instant::now();
        let content_width = crate::ui::geometry::inline_content_width(size.width)
            .context("resize profile width is too narrow")?;
        let layout = view::layout_live_with_registry(
            &screen,
            content_width,
            size.height,
            compiler.skin(),
            compiler.theme(),
            registry,
        );
        let frame = compiler.compile_layout(layout, size);
        driver
            .render_with_intent(&frame, &previous, RenderIntent::ResizePreview, Some(cap))
            .context("production resize preview failed")?;
        metrics.preview_duration += started.elapsed();
        metrics.preview_count += 1;
        previous = frame;
    }
    let preview_work = driver.backend_mut().take_work();
    metrics.payload_bytes += preview_work.payload_bytes;
    metrics.purge_count += preview_work.purge_count;

    for post_consolidation in [false, true] {
        if post_consolidation {
            screen.on_event(pluto_engine::agent::AgentEvent::TurnComplete);
        }
        let started = Instant::now();
        let content_width = crate::ui::geometry::inline_content_width(final_size.width)
            .context("resize profile width is too narrow")?;
        let mut live = view::normalize_live_with_registry(
            &mut screen,
            compiler.skin(),
            compiler.theme(),
            content_width,
            final_size.height,
            registry,
        );
        let (mut history, emission, _) = view::render_history_tail(
            &screen,
            content_width,
            compiler.skin(),
            compiler.theme(),
            Some(cap),
        );
        metrics.history_rows_formatted += history.len();
        metrics.history_rows_replayed += history.len();
        history.append(&mut live.lines);
        live.lines = history;
        let frame = compiler.compile_layout(live, final_size);
        metrics.reflow_layout_duration += started.elapsed();
        driver
            .render_reflow_with_emission(&frame, emission)
            .context("production settled resize reflow failed")?;
        if post_consolidation {
            metrics.post_consolidation_rebuild_count += 1;
        } else {
            metrics.settled_rebuild_count += 1;
        }
        previous = frame;
    }
    std::hint::black_box(previous);
    let reflow_work = driver.backend_mut().take_work();
    metrics.payload_bytes += reflow_work.payload_bytes;
    metrics.purge_count += reflow_work.purge_count;
    Ok(metrics)
}

/// Profile the production resize-reflow workload and print a one-line summary.
/// Intended for `pluto --profile-resize`.
pub fn run_resize_profiler() -> Result<()> {
    if cfg!(debug_assertions) {
        eprintln!(
            "warning: debug build timings are diagnostic only; use `cargo run --release -p pluto-cli -- --profile-resize`"
        );
    }
    let catalog = crate::theme::ThemeCatalog::load(std::env::current_dir()?);
    let registry = builtin_registry(&catalog)?;
    let resize = profile_production_resize_workload(&registry, 10_100, 10_000)?;
    println!(
        "source-backed resize: previews={} preview={:.1}ms reflow-layout={:.1}ms \
         formatted-rows={} replayed-rows={} bytes={} purges={} settled={} post-stream={}",
        resize.preview_count,
        resize.preview_duration.as_secs_f64() * 1e3,
        resize.reflow_layout_duration.as_secs_f64() * 1e3,
        resize.history_rows_formatted,
        resize.history_rows_replayed,
        resize.payload_bytes,
        resize.purge_count,
        resize.settled_rebuild_count,
        resize.post_consolidation_rebuild_count,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::profile_production_resize_workload;
    use crate::ui::command::test_registry;

    #[test]
    fn resize_profile_records_preview_reflow_and_post_stream_work() {
        let metrics = profile_production_resize_workload(&test_registry(), 100, 40).unwrap();
        assert_eq!(metrics.preview_count, 4);
        assert_eq!(metrics.settled_rebuild_count, 1);
        assert_eq!(metrics.post_consolidation_rebuild_count, 1);
        assert_eq!(metrics.purge_count, 2);
        assert!(metrics.history_rows_formatted <= 80);
        assert_eq!(
            metrics.history_rows_formatted,
            metrics.history_rows_replayed
        );
        assert!(metrics.payload_bytes > 0);
    }
}
