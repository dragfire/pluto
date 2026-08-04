//! Stable benchmark workloads for renderer profiling tools.

use std::sync::Arc;

use termimad::MadSkin;
use pluto_engine::agent::{AgentEvent, ToolStatus};

use crate::theme::{Theme, ThemeCatalog};
use crate::ui::Renderer;
use crate::ui::command::CommandRegistry;
use crate::ui::frame::{EmissionState, FrameCompiler, plan_scrollback};
use crate::ui::geometry::Size;
use crate::ui::model::{Screen, UiLayout};
use crate::ui::render::RenderFrame;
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
                screen.on_text_chunk(
                    "A long paragraph that is deliberately reflowed across terminal widths. "
                        .repeat(30),
                );
            }
        }
        Self {
            screen,
            size,
            registry,
        }
    }
}

pub fn normalize(case: &mut RenderCase) -> usize {
    let frame = view::normalize_with_registry(
        &mut case.screen,
        &MadSkin::default(),
        &Theme::dark(),
        case.size.width,
        case.size.height,
        &case.registry,
    );
    frame.lines.len()
}

pub fn normalized_layout(case: &RenderCase) -> view::Frame {
    let compiler = FrameCompiler::new(MadSkin::default(), Theme::dark());
    view::layout_with_registry(
        &case.screen,
        case.size.width,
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
    let compiler = FrameCompiler::new(MadSkin::default(), Theme::dark());
    let normalized = view::normalize_with_registry(
        &mut case.screen,
        compiler.skin(),
        compiler.theme(),
        case.size.width,
        case.size.height,
        &case.registry,
    );
    let frame = compiler.compile_layout(normalized, case.size);
    let mut driver = NewDriver::new(VirtualTerminal::new(case.size.width, case.size.height));
    driver
        .render(&frame, &RenderFrame::default())
        .expect("virtual new renderer");
    driver.backend().scrollback_lines().len() + driver.backend().visible_lines().len()
}
