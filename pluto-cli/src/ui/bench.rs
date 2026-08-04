//! Stable benchmark workloads for renderer profiling tools.

use std::sync::Arc;

use termimad::MadSkin;
use pluto_engine::agent::{AgentEvent, ToolStatus};

use crate::theme::{Theme, ThemeCatalog};
use crate::ui::Renderer;
use crate::ui::command::CommandRegistry;
use crate::ui::frame::{EmissionState, FrameCompiler, plan_scrollback};
use crate::ui::geometry::{Position, Size};
use crate::ui::model::{Screen, UiLayout};
use crate::ui::render::{RenderFrame, RenderIntent};
use crate::ui::shadow::NewDriver;
use crate::ui::term::VirtualTerminal;
use crate::ui::view;

/// Build the process snapshot used by standalone benchmark binaries.
///
/// Benchmarks may be launched from any working directory, so their fixture
/// registry must resolve themes relative to the package rather than the
/// caller's current directory.
pub fn benchmark_registry() -> Arc<CommandRegistry> {
    let package_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    Arc::new(
        crate::ui::command::builtin_registry(&ThemeCatalog::load(
            package_root.parent().unwrap_or(package_root),
        ))
        .expect("bundled benchmark registry"),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Workload {
    Keystroke,
    StreamingMarkdown,
    ToolOutput,
    LargeToolCancellation,
    Overflow,
    Resize,
}

#[derive(Debug, Clone)]
pub struct RenderCase {
    pub screen: Screen,
    pub size: Size,
    pub registry: Arc<CommandRegistry>,
    workload: Workload,
}

impl RenderCase {
    pub fn new(
        workload: Workload,
        layout: UiLayout,
        size: Size,
        registry: Arc<CommandRegistry>,
    ) -> Self {
        let mut screen = Screen::new();
        screen.layout = layout;
        match workload {
            Workload::Keystroke => {
                screen.on_text_chunk("A stable live answer above the input.".repeat(4));
                screen.input = "hello worl".to_string();
                screen.input.push('d');
            }
            Workload::StreamingMarkdown => {
                screen.input = "render markdown".to_string();
                screen.submit_input();
                screen.on_text_chunk(
                    "## Report\n\n| backend | latency |\n|---|---:|\n| sqlite | 90µs |\n".repeat(8),
                );
            }
            Workload::ToolOutput => {
                screen.on_event(AgentEvent::ToolStarted {
                    id: "bench-tool".into(),
                    name: "bash".into(),
                    args: "cargo test".into(),
                });
                screen.on_event(AgentEvent::ToolResult {
                    id: "bench-tool".into(),
                    name: "bash".into(),
                    output: (0..80)
                        .map(|line| format!("diagnostic line {line}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    status: ToolStatus::Ok,
                });
            }
            Workload::LargeToolCancellation => {
                screen.on_event(AgentEvent::ToolStarted {
                    id: "large-result".into(),
                    name: "bash".into(),
                    args: "produce bounded diagnostics".into(),
                });
                screen.on_event(AgentEvent::ToolResult {
                    id: "large-result".into(),
                    name: "bash".into(),
                    output: (0..2_000)
                        .map(|line| format!("bounded diagnostic line {line}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    status: ToolStatus::Ok,
                });
                screen.on_event(AgentEvent::ToolStarted {
                    id: "cancelled-tool".into(),
                    name: "bash".into(),
                    args: "long-running operation".into(),
                });
                screen.on_event(AgentEvent::TurnCancelled);
            }
            Workload::Overflow => {
                screen.on_text_chunk(
                    (0..120)
                        .map(|line| format!("overflow transcript row {line}\n"))
                        .collect(),
                );
            }
            Workload::Resize => {
                for index in 0..10_050 {
                    screen.input = format!("canonical resize history row {index}");
                    screen.submit_input();
                    screen.cement_live();
                }
                screen.input = "resize while streaming".to_string();
                screen.submit_input();
                screen.on_event(AgentEvent::ReasoningChunk(
                    "## Active reasoning\n\nA markdown paragraph that is deliberately reflowed \
                     across terminal widths. "
                        .repeat(30),
                ));
            }
        }
        Self {
            screen,
            size,
            registry,
            workload,
        }
    }
}

pub fn normalize(case: &mut RenderCase) -> usize {
    let width = crate::ui::geometry::inline_content_width(case.size.width)
        .expect("benchmark widths have an inline content column");
    let frame = view::normalize_with_registry(
        &mut case.screen,
        &MadSkin::default(),
        &Theme::dark(),
        width,
        case.size.height,
        &case.registry,
    );
    frame.lines.len()
}

pub fn normalized_layout(case: &RenderCase) -> view::Frame {
    let compiler = FrameCompiler::new(MadSkin::default(), Theme::dark());
    let width = crate::ui::geometry::inline_content_width(case.size.width)
        .expect("benchmark widths have an inline content column");
    view::layout_with_registry(
        &case.screen,
        width,
        case.size.height,
        compiler.skin(),
        compiler.theme(),
        &case.registry,
    )
}

pub fn compile(layout: view::Frame, size: Size) -> RenderFrame {
    FrameCompiler::new(MadSkin::default(), Theme::dark()).compile_layout(layout, size)
}

pub fn plan(frame: &RenderFrame) -> usize {
    let mut emission = EmissionState::default();
    let plan = plan_scrollback(frame, &mut emission);
    plan.append.len() + plan.live_tail.len()
}

pub fn legacy_end_to_end(mut case: RenderCase) -> usize {
    if case.workload == Workload::Resize {
        return legacy_resize_cycle(case);
    }
    let mut renderer = Renderer::with_sink(
        VirtualTerminal::new(case.size.width, case.size.height),
        Theme::dark(),
    );
    renderer
        .draw_with_registry(
            &mut case.screen,
            case.size.width,
            case.size.height,
            &case.registry,
        )
        .expect("virtual legacy renderer");
    renderer.sink().scrollback_lines().len() + renderer.sink().visible_lines().len()
}

pub fn new_end_to_end(mut case: RenderCase) -> usize {
    if case.workload == Workload::Resize {
        return new_resize_cycle(case);
    }
    let compiler = FrameCompiler::new(MadSkin::default(), Theme::dark());
    let mut driver = NewDriver::new(VirtualTerminal::new(case.size.width, case.size.height));
    let previous = RenderFrame::default();
    let content_width = crate::ui::geometry::inline_content_width(case.size.width)
        .expect("benchmark widths have an inline content column");
    let normalized = view::normalize_with_registry(
        &mut case.screen,
        compiler.skin(),
        compiler.theme(),
        content_width,
        case.size.height,
        &case.registry,
    );
    let frame = compiler.compile_layout(normalized, case.size);
    driver
        .render(&frame, &previous)
        .expect("virtual new renderer");
    driver.backend().scrollback_lines().len() + driver.backend().visible_lines().len()
}

fn reflow_layout(
    screen: &mut Screen,
    compiler: &FrameCompiler,
    registry: &CommandRegistry,
    size: Size,
) -> (view::Frame, EmissionState) {
    let content_width = crate::ui::geometry::inline_content_width(size.width)
        .expect("benchmark widths have an inline content column");
    let mut live = view::normalize_live_with_registry(
        screen,
        compiler.skin(),
        compiler.theme(),
        content_width,
        size.height,
        registry,
    );
    let (mut history, emission, _) = view::render_history_tail(
        screen,
        content_width,
        compiler.skin(),
        compiler.theme(),
        Some(10_000),
    );
    history.append(&mut live.lines);
    live.lines = history;
    (live, emission)
}

fn resize_preview(
    screen: &Screen,
    compiler: &FrameCompiler,
    registry: &CommandRegistry,
    size: Size,
) -> RenderFrame {
    let content_width = crate::ui::geometry::inline_content_width(size.width)
        .expect("benchmark widths have an inline content column");
    let layout = view::layout_live_with_registry(
        screen,
        content_width,
        size.height,
        compiler.skin(),
        compiler.theme(),
        registry,
    );
    compiler.compile_layout(layout, size)
}

fn resize_sizes(final_size: Size) -> [Size; 3] {
    [
        Size::new(
            final_size.width.saturating_div(2).max(10),
            final_size.height,
        ),
        Size::new(
            final_size.width.saturating_mul(2).max(10),
            final_size.height.saturating_div(2).max(2),
        ),
        final_size,
    ]
}

fn legacy_resize_cycle(mut case: RenderCase) -> usize {
    let compiler = FrameCompiler::new(MadSkin::default(), Theme::dark());
    let mut renderer = Renderer::with_viewport(
        VirtualTerminal::new(case.size.width, case.size.height),
        Theme::dark(),
        case.size,
        Position::new(0, 0),
        Some(10_000),
    );

    for size in resize_sizes(case.size) {
        renderer.sink_mut().resize(size.width, size.height);
        renderer.on_resize();
        let preview = resize_preview(&case.screen, &compiler, &case.registry, size);
        let live_height = preview
            .lines
            .iter()
            .filter(|line| line.region != crate::ui::render::Region::Cement)
            .count();
        renderer
            .draw_frame_with_intent_at(
                crate::ui::view::Frame {
                    lines: preview.lines,
                    caret: preview.cursor.map(|cursor| crate::ui::view::Caret {
                        rows_up: cursor.rows_up,
                        col: cursor.column,
                    }),
                    live_height,
                    cement_live: false,
                },
                size,
                RenderIntent::ResizePreview,
            )
            .expect("virtual legacy resize preview");
    }

    let (settled, emission) = reflow_layout(&mut case.screen, &compiler, &case.registry, case.size);
    renderer
        .draw_reflow_at(settled, case.size, emission)
        .expect("virtual legacy settled reflow");
    case.screen.on_event(AgentEvent::TurnComplete);
    let (consolidated, emission) =
        reflow_layout(&mut case.screen, &compiler, &case.registry, case.size);
    renderer
        .draw_reflow_at(consolidated, case.size, emission)
        .expect("virtual legacy post-stream reflow");
    renderer.sink().scrollback_lines().len() + renderer.sink().visible_lines().len()
}

fn new_resize_cycle(mut case: RenderCase) -> usize {
    let compiler = FrameCompiler::new(MadSkin::default(), Theme::dark());
    let mut driver = NewDriver::with_viewport(
        VirtualTerminal::new(case.size.width, case.size.height),
        case.size,
        Position::new(0, 0),
        Some(10_000),
    );
    let mut previous = RenderFrame::default();

    for size in resize_sizes(case.size) {
        driver.backend_mut().resize(size.width, size.height);
        driver.on_resize();
        let preview = resize_preview(&case.screen, &compiler, &case.registry, size);
        driver
            .render_with_intent(
                &preview,
                &previous,
                RenderIntent::ResizePreview,
                Some(10_000),
            )
            .expect("virtual new resize preview");
        previous = preview;
    }

    let (settled, emission) = reflow_layout(&mut case.screen, &compiler, &case.registry, case.size);
    let settled = compiler.compile_layout(settled, case.size);
    driver
        .render_reflow_with_emission(&settled, emission)
        .expect("virtual new settled reflow");
    case.screen.on_event(AgentEvent::TurnComplete);
    let (consolidated, emission) =
        reflow_layout(&mut case.screen, &compiler, &case.registry, case.size);
    let consolidated = compiler.compile_layout(consolidated, case.size);
    driver
        .render_reflow_with_emission(&consolidated, emission)
        .expect("virtual new post-stream reflow");
    driver.backend().scrollback_lines().len() + driver.backend().visible_lines().len()
}
