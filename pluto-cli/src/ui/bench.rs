//! Stable benchmark workloads for renderer profiling tools.

use termimad::MadSkin;
use pluto_engine::agent::{AgentEvent, ToolStatus};

use crate::theme::Theme;
use crate::ui::Renderer;
use crate::ui::frame::{EmissionState, FrameCompiler, plan_scrollback};
use crate::ui::geometry::Size;
use crate::ui::model::{Screen, UiLayout};
use crate::ui::render::RenderFrame;
use crate::ui::shadow::NewDriver;
use crate::ui::term::VirtualTerminal;
use crate::ui::view;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Workload {
    Keystroke,
    StreamingMarkdown,
    ToolOutput,
    Overflow,
    Resize,
}

#[derive(Debug, Clone)]
pub struct RenderCase {
    pub screen: Screen,
    pub size: Size,
}

impl RenderCase {
    pub fn new(workload: Workload, layout: UiLayout, size: Size) -> Self {
        let mut screen = Screen::new();
        screen.layout = layout;
        match workload {
            Workload::Keystroke => {
                screen.on_text_chunk("A stable live answer above the input.".repeat(4));
                screen.input = "hello worl".to_string();
                screen.push_char('d');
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
        Self { screen, size }
    }
}

pub fn normalize(case: &mut RenderCase) -> usize {
    let frame = view::normalize(
        &mut case.screen,
        &MadSkin::default(),
        &Theme::dark(),
        case.size.width,
        case.size.height,
    );
    frame.lines.len()
}

pub fn normalized_layout(case: &RenderCase) -> view::Frame {
    let compiler = FrameCompiler::new(MadSkin::default(), Theme::dark());
    view::layout(
        &case.screen,
        case.size.width,
        case.size.height,
        compiler.skin(),
        compiler.theme(),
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
        .draw(&mut case.screen, case.size.width, case.size.height)
        .expect("virtual legacy renderer");
    renderer.sink().scrollback_lines().len() + renderer.sink().visible_lines().len()
}

pub fn new_end_to_end(mut case: RenderCase) -> usize {
    let compiler = FrameCompiler::new(MadSkin::default(), Theme::dark());
    let normalized = view::normalize(
        &mut case.screen,
        compiler.skin(),
        compiler.theme(),
        case.size.width,
        case.size.height,
    );
    let frame = compiler.compile_layout(normalized, case.size);
    let mut driver = NewDriver::new(VirtualTerminal::new(case.size.width, case.size.height));
    driver
        .render(&frame, &RenderFrame::default())
        .expect("virtual new renderer");
    driver.backend().scrollback_lines().len() + driver.backend().visible_lines().len()
}
