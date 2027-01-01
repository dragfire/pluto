//! Deterministic profiling workloads for the interactive renderer.
//!
//! This is intentionally an opt-in diagnostic, not a timing assertion: it
//! counts terminal work and verifies the reflow replay stays within the cap.

use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use pluto_engine::agent::{
    AgentEvent, ApprovalCall, BudgetUsage, ExternalFileView, ExternalFilesView,
    SubagentOccupancySnapshot, ToolBatchCall, ToolStatus,
};
use pluto_engine::history::ToolCallOccurrence;
use pluto_engine::history::{HistoryEntry, Message, Role};
use pluto_engine::history::{SubagentMode, SubagentTerminalStatus};
use pluto_engine::identity::SubagentId;
use pluto_engine::providers::ToolCallId;
use pluto_engine::tools::subagent::{
    OutcomeTruncation, SubagentEvent, SubagentOutcome, SubagentSnapshot, SubagentStatus,
};
use pluto_engine::tools::{ApprovalReason, ExternalAction, ExternalReadGrant, PathArgument};

use crate::runtime::event_loop::{UiMessage, reduce_ui_message};
use crate::runtime::renderer::{ActiveRenderer, FrameRequest};
use crate::ui::command::availability::AvailabilityFacts;
use crate::ui::command::{CommandRegistry, builtin_registry};
use crate::ui::contract::{Key, PlutoEvent, Reducer, UiEffect, UiEvent};
use crate::ui::screen::Screen;
use crate::ui::screen::statusline::{StatusLineConfig, UiLayout};
use crate::ui::state::{ConfigDefaults, UiState};
use crate::ui::transcript::ActivityDetail;
use crate::ui::view;
use pluto_tui::backend::{Backend, TerminalCommand};
use pluto_tui::driver::{FrameDriver, live_count};
use pluto_tui::frame::{EmissionState, FrameCompiler, plan_scrollback};
use pluto_tui::geometry::{Position, Size, inline_content_width};
use pluto_tui::render::{Region, RenderFrame, RenderIntent, RenderLine, ReplayScope, encode_line};
use pluto_tui::term::VirtualTerminal;
use pluto_tui::theme::{Theme, ThemeCatalog};

/// Repeated unchanged states through the production status comparison and backend.
pub fn profile_program_status_workload(iterations: usize) -> Result<()> {
    let registry = builtin_registry(
        &ThemeCatalog::load(std::path::Path::new(".")),
        &std::collections::BTreeMap::new(),
        &[],
    )?;
    let mut state = UiState::new(Arc::new(registry));
    let mut renderer = ActiveRenderer::with_backend(
        pluto_tui::backend::CrosstermBackend::with_writer(std::io::sink()),
        Theme::dark(),
        80,
        24,
        Position::new(0, 0),
        None,
    );
    renderer.report_status(&state);
    state.reduce(UiEvent::Paste("profile status".into()));
    state.reduce(UiEvent::Key(Key::Enter));
    renderer.report_status(&state);
    for _ in 0..iterations {
        renderer.report_status(std::hint::black_box(&state));
    }
    Ok(())
}

fn set_input_with_registry(
    screen: &mut Screen,
    input: impl Into<String>,
    registry: &CommandRegistry,
) {
    let facts = AvailabilityFacts::new(screen.turn().is_busy(), screen.turn().is_cancelling());
    screen
        .composer_mut()
        .set_input_with_registry(input, registry, facts);
}

#[derive(Debug, Default)]
struct Work {
    commands: usize,
    payload_bytes: usize,
    line_breaks: usize,
    purge_count: usize,
}

#[derive(Debug)]
struct CountingBackend {
    terminal: VirtualTerminal,
    work: Work,
}

impl CountingBackend {
    fn new(width: u16, height: u16) -> Self {
        Self {
            terminal: VirtualTerminal::new(width, height),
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
        self.work.commands += 1;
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
pub struct StreamCancellationMetrics {
    pub frames: usize,
    pub deferred_chunks: usize,
    pub queued_duration: std::time::Duration,
    pub acknowledgement_duration: std::time::Duration,
    pub payload_bytes: usize,
    pub line_breaks: usize,
}

#[derive(Debug, Default)]
pub struct ComposerHistoryMetrics {
    pub frames: usize,
    pub elapsed: std::time::Duration,
    pub payload_bytes: usize,
    pub line_breaks: usize,
    pub terminal_rows: usize,
}

/// Profile repeated composer input over a resumed transcript through the
/// production reducer and renderer. The baseline frames settle the renderer's
/// history cache before timing the key events.
pub fn profile_composer_history_workload(
    registry: Arc<CommandRegistry>,
    history_turns: usize,
    keystrokes: usize,
) -> Result<ComposerHistoryMetrics> {
    anyhow::ensure!(
        history_turns > 0,
        "composer history needs at least one turn"
    );
    anyhow::ensure!(keystrokes > 0, "composer profile needs at least one key");

    let size = Size::new(120, 40);
    let mut entries = Vec::with_capacity(history_turns.saturating_mul(2));
    for turn in 0..history_turns {
        entries.push(HistoryEntry::Message(Message {
            role: Role::User,
            content: format!(
                "profile prompt {turn:04}: {}",
                "inspect this project ".repeat(4)
            ),
            tool_call_id: None,
            tool_calls: Vec::new(),
            reasoning: None,
            tool_status: None,
        }));
        entries.push(HistoryEntry::Message(Message {
            role: Role::Assistant,
            content: format!(
                "profile response {turn:04}: {}",
                "settled transcript row ".repeat(8)
            ),
            tool_call_id: None,
            tool_calls: Vec::new(),
            reasoning: None,
            tool_status: None,
        }));
    }

    let mut state = UiState::new(Arc::clone(&registry));
    state.restore_transcript(&entries, usize::MAX);
    let mut renderer = ActiveRenderer::with_backend(
        CountingBackend::new(size.width, size.height),
        Theme::dark(),
        size.width,
        size.height,
        pluto_tui::geometry::Position::new(0, 0),
        None,
    );
    renderer.render(&mut state, size.width, size.height, FrameRequest::Update)?;
    renderer.backend_mut().take_work();

    let started = Instant::now();
    for index in 0..keystrokes {
        state.reduce(UiEvent::Key(Key::Char(if index % 2 == 0 {
            'x'
        } else {
            'y'
        })));
        renderer.render(&mut state, size.width, size.height, FrameRequest::Update)?;
    }
    let elapsed = started.elapsed();
    let backend = renderer.backend_mut();
    let work = backend.take_work();
    let terminal_rows =
        backend.terminal.scrollback_lines().len() + backend.terminal.visible_lines().len();
    Ok(ComposerHistoryMetrics {
        frames: keystrokes,
        elapsed,
        payload_bytes: work.payload_bytes,
        line_breaks: work.line_breaks,
        terminal_rows,
    })
}

/// Profile queued text through the runtime's production reduction and redraw
/// policy, then render its cancellation acknowledgement with the real coordinator.
pub fn profile_stream_cancellation_workload(
    registry: Arc<CommandRegistry>,
    queued_chunks: usize,
) -> Result<StreamCancellationMetrics> {
    let size = Size::new(80, 24);
    let mut state = UiState::new(registry);
    state.reduce(UiEvent::Resize {
        width: size.width,
        height: size.height,
    });
    let mut renderer = ActiveRenderer::with_backend(
        CountingBackend::new(size.width, size.height),
        Theme::dark(),
        size.width,
        size.height,
        Position::new(0, 0),
        None,
    );
    let mut metrics = StreamCancellationMetrics::default();
    let mut render = |state: &mut UiState, metrics: &mut StreamCancellationMetrics| -> Result<()> {
        renderer.render(state, size.width, size.height, FrameRequest::Update)?;
        metrics.frames += 1;
        Ok(())
    };
    let mut expected = "STREAM-CANCEL-START ".to_string();
    let (_, _, draw) = reduce_ui_message(
        UiMessage::Agent(AgentEvent::TextChunk(expected.clone())),
        &mut state,
    );
    anyhow::ensure!(draw, "initial streaming text did not request a frame");
    render(&mut state, &mut metrics)?;
    let effects = state.reduce(UiEvent::Key(Key::Esc));
    anyhow::ensure!(
        effects == vec![crate::ui::contract::UiEffect::CancelAgent],
        "Escape did not request cancellation"
    );
    render(&mut state, &mut metrics)?;

    let started = Instant::now();
    for index in 0..queued_chunks {
        let chunk = if index + 1 == queued_chunks {
            "STREAM-CANCEL-END".to_string()
        } else {
            format!("piece{index:06} ")
        };
        expected.push_str(&chunk);
        let (effects, _, draw) =
            reduce_ui_message(UiMessage::Agent(AgentEvent::TextChunk(chunk)), &mut state);
        anyhow::ensure!(effects.is_empty(), "queued text emitted an effect");
        if draw {
            render(&mut state, &mut metrics)?;
        } else {
            metrics.deferred_chunks += 1;
        }
    }
    metrics.queued_duration = started.elapsed();
    anyhow::ensure!(
        state.screen().turn().is_cancelling(),
        "queued chunks acknowledged cancellation early"
    );
    let (_, _, draw) = reduce_ui_message(UiMessage::Tick, &mut state);
    anyhow::ensure!(draw, "cancellation stopped the UI clock's redraw");
    render(&mut state, &mut metrics)?;
    let started = Instant::now();
    let (_, _, draw) = reduce_ui_message(
        UiMessage::Agent(AgentEvent::PromptTurnCancelled),
        &mut state,
    );
    anyhow::ensure!(draw, "cancellation acknowledgement did not request a frame");
    render(&mut state, &mut metrics)?;
    metrics.acknowledgement_duration = started.elapsed();
    anyhow::ensure!(
        !state.screen().turn().is_busy(),
        "cancellation acknowledgement did not restore idle"
    );
    let actual: String = state
        .screen()
        .transcript()
        .cemented()
        .iter()
        .filter_map(|item| match &item.content {
            crate::ui::transcript::LiveContent::Markdown(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    anyhow::ensure!(actual == expected, "queued text was lost or duplicated");
    let backend = renderer.backend_mut();
    let rows = [
        backend.terminal.scrollback_lines(),
        backend.terminal.visible_lines(),
    ]
    .concat();
    let text = rows.join("\n");
    anyhow::ensure!(
        text.matches("STREAM-CANCEL-START").count() == 1
            && text.matches("STREAM-CANCEL-END").count() == 1
            && text.matches("Interrupted by user").count() == 1,
        "cancellation frame lost or duplicated the streamed endpoints or notice"
    );
    let work = backend.take_work();
    metrics.payload_bytes = work.payload_bytes;
    metrics.line_breaks = work.line_breaks;
    Ok(metrics)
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
    let compiler = FrameCompiler::new(Theme::dark());
    let mut screen = Screen::new();
    // Production sessions always begin with a durable header, which must be
    // included in the resize-replay workload because it is deliberately kept
    // outside the bounded tail.
    screen.start_session("profile-session-0000-0000-0000-000000000000");
    for index in 0..history_items {
        set_input_with_registry(
            &mut screen,
            format!("canonical profile history {index}"),
            registry,
        );
        screen.submit_input();
        screen.cement_live();
    }
    set_input_with_registry(&mut screen, "profile resize while streaming", registry);
    screen.submit_input();
    screen.on_event(pluto_engine::agent::AgentEvent::ReasoningChunk(
        "## Reasoning\n\nA streaming markdown paragraph with wide text 界. "
            .repeat(24)
            + "\n```rust\nfn resize_probe(width: u16) -> u16 {\n    width.saturating_sub(2)\n}\n```\n",
    ));

    let mut driver = FrameDriver::new(CountingBackend::new(final_size.width, final_size.height));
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
        let started = Instant::now();
        let content_width =
            inline_content_width(size.width).context("resize profile width is too narrow")?;
        let layout = view::layout_live_with_registry(
            &screen,
            content_width,
            size.height,
            compiler.theme(),
            registry,
        );
        let frame = compiler.compile_layout(layout, size);
        driver
            .render_with_intent(&frame, &previous, RenderIntent::ResizePreview)
            .context("production resize preview failed")?
            .expect_drawn();
        metrics.preview_duration += started.elapsed();
        metrics.preview_count += 1;
        previous = frame;
    }
    let preview_work = driver.backend_mut().take_work();
    metrics.payload_bytes += preview_work.payload_bytes;
    metrics.purge_count += preview_work.purge_count;

    for post_consolidation in [false, true] {
        if post_consolidation {
            screen.on_event(pluto_engine::agent::AgentEvent::PromptTurnComplete {
                response: String::new(),
            });
        }
        let started = Instant::now();
        let content_width =
            inline_content_width(final_size.width).context("resize profile width is too narrow")?;
        let mut live = view::normalize_live_with_registry(
            &mut screen,
            compiler.theme(),
            content_width,
            final_size.height,
            registry,
        );
        let (mut history, emission, _, _) =
            view::render_history_tail(&screen, content_width, compiler.theme(), Some(cap));
        metrics.history_rows_formatted += history.len();
        metrics.history_rows_replayed += history.len();
        history.append(&mut live.lines);
        live.lines = history;
        let frame = compiler.compile_layout(live, final_size);
        metrics.reflow_layout_duration += started.elapsed();
        driver
            .render_reflow_with_emission(&frame, emission, ReplayScope::Complete)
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

#[derive(Debug, Default)]
pub struct BusyPhasesWorkloadMetrics {
    pub frames: usize,
    pub max_frame_rows: usize,
    pub payload_bytes: usize,
    pub line_breaks: usize,
}

/// Profile the production busy path across its connecting,
/// reasoning, file-tool preparation, and answer-stream transitions. The
/// workload uses the same injected registry, view layout, frame compiler,
/// driver, and terminal backend as production; only the synthetic agent events
/// are scripted.
pub fn profile_busy_phases_workload(
    registry: &CommandRegistry,
) -> Result<BusyPhasesWorkloadMetrics> {
    let size = Size::new(100, 30);
    let content_width =
        inline_content_width(size.width).context("phased profile width is too narrow")?;
    let compiler = FrameCompiler::new(Theme::dark());
    let mut screen = Screen::new();
    screen.set_activity_detail(ActivityDetail::Compact);
    screen.set_model("anthropic/claude-opus-5".into());
    set_input_with_registry(&mut screen, "profile phased live rendering", registry);
    screen
        .submit_input()
        .context("phased profile prompt was not accepted")?;

    let mut driver = FrameDriver::new(CountingBackend::new(size.width, size.height));
    let mut previous = RenderFrame::default();
    let mut metrics = BusyPhasesWorkloadMetrics::default();
    let mut render = |screen: &Screen,
                      previous: &mut RenderFrame,
                      metrics: &mut BusyPhasesWorkloadMetrics|
     -> Result<()> {
        let frame = compiler.compile_layout(
            view::layout_with_registry(
                screen,
                content_width,
                size.height,
                compiler.theme(),
                registry,
            ),
            size,
        );
        metrics.max_frame_rows = metrics.max_frame_rows.max(frame.lines.len());
        driver
            .render(&frame, previous)
            .context("production phased live render failed")?
            .expect_drawn();
        *previous = frame;
        metrics.frames += 1;
        Ok(())
    };

    render(&screen, &mut previous, &mut metrics)?;
    screen.turn_mut().set_tick(63);
    render(&screen, &mut previous, &mut metrics)?;
    screen.on_reasoning_chunk("Inspecting the workspace before composing the answer.".into());
    screen.turn_mut().set_tick(175);
    render(&screen, &mut previous, &mut metrics)?;
    screen.on_event(AgentEvent::ToolCallPreparing {
        name: "write_file".into(),
        args_bytes: 1_742,
    });
    screen.turn_mut().set_tick(187);
    render(&screen, &mut previous, &mut metrics)?;
    screen.on_text_chunk("The answer is ready.".into());
    render(&screen, &mut previous, &mut metrics)?;

    let work = driver.backend_mut().take_work();
    metrics.payload_bytes = work.payload_bytes;
    metrics.line_breaks = work.line_breaks;
    Ok(metrics)
}

#[derive(Debug, Default)]
pub struct ReasoningFoldWorkloadMetrics {
    pub frames: usize,
    pub max_frame_rows: usize,
    pub payload_bytes: usize,
    pub line_breaks: usize,
}

/// Profile the live reasoning fold through the production reducer and render
/// pipeline, including quiet and fresh provider-update states.
pub fn profile_reasoning_fold_workload(
    registry: &CommandRegistry,
) -> Result<ReasoningFoldWorkloadMetrics> {
    let size = Size::new(100, 30);
    let compiler = FrameCompiler::new(Theme::dark());
    let mut state = UiState::new(Arc::new(registry.clone()));
    state.apply_config(ConfigDefaults {
        layout: Some(UiLayout::Transcript),
        activity_detail: Some(ActivityDetail::Verbose),
        ..ConfigDefaults::default()
    });
    state.set_model("anthropic/claude-opus-5".into());
    for character in "profile reasoning fold".chars() {
        state.reduce(UiEvent::Key(Key::Char(character)));
    }
    let submitted = state.reduce(UiEvent::Key(Key::Enter));
    anyhow::ensure!(
        submitted
            .iter()
            .any(|effect| matches!(effect, UiEffect::SubmitPrompt(_))),
        "reasoning-fold profile prompt was not accepted"
    );
    state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ReasoningChunk(
        "Inspecting **the live fold** and `its markdown` before reporting.".into(),
    ))));

    let mut driver = FrameDriver::new(CountingBackend::new(size.width, size.height));
    let mut previous = RenderFrame::default();
    let mut metrics = ReasoningFoldWorkloadMetrics::default();
    let render = |state: &mut UiState,
                  previous: &mut RenderFrame,
                  metrics: &mut ReasoningFoldWorkloadMetrics,
                  driver: &mut FrameDriver<CountingBackend>|
     -> Result<()> {
        let frame = compiler.compile_layout(
            state.render_frame(compiler.theme(), size.width, size.height),
            size,
        );
        metrics.max_frame_rows = metrics.max_frame_rows.max(frame.lines.len());
        driver
            .render(&frame, previous)
            .context("production reasoning-fold render failed")?
            .expect_drawn();
        *previous = frame;
        metrics.frames += 1;
        Ok(())
    };

    render(&mut state, &mut previous, &mut metrics, &mut driver)?;
    state.reduce(UiEvent::Key(Key::Ctrl('r')));
    render(&mut state, &mut previous, &mut metrics, &mut driver)?;
    let quiet_ticks = crate::ui::screen::MODEL_UPDATE_QUIET_AFTER
        .as_millis()
        .div_ceil(crate::ui::contract::TICK_INTERVAL.as_millis()) as usize;
    for _ in 0..quiet_ticks {
        state.reduce(UiEvent::Tick);
    }
    render(&mut state, &mut previous, &mut metrics, &mut driver)?;
    state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ReasoningChunk(
        " A fresh chunk restores the live spinner.".into(),
    ))));
    render(&mut state, &mut previous, &mut metrics, &mut driver)?;
    state.reduce(UiEvent::Key(Key::Ctrl('R')));
    render(&mut state, &mut previous, &mut metrics, &mut driver)?;

    let work = driver.backend_mut().take_work();
    metrics.payload_bytes = work.payload_bytes;
    metrics.line_breaks = work.line_breaks;
    Ok(metrics)
}

#[derive(Debug, Default)]
pub struct StateBandWorkloadMetrics {
    pub frames: usize,
    pub max_frame_rows: usize,
    pub payload_bytes: usize,
    pub line_breaks: usize,
    pub child_outcome_frames: usize,
}

const SUBAGENT_PROFILE_SESSION: &str = "profile-state-band-root";

fn seed_subagent_profile_workload(screen: &mut Screen) -> Result<()> {
    let calls = (1..=3)
        .map(|ordinal| ToolBatchCall {
            id: format!("profile-delegate-{ordinal}"),
            name: "delegate".to_string(),
        })
        .collect();
    screen.on_event(AgentEvent::ToolBatch {
        issuing_message_id: 90.into(),
        calls,
    });
    for ordinal in 1..=3u16 {
        let id = SubagentId::try_from(format!("sa_{ordinal:032x}"))
            .with_context(|| format!("invalid profile child id for ordinal {ordinal}"))?;
        screen.on_subagent_event(
            id.clone(),
            ordinal,
            SubagentEvent::Spawned {
                snapshot: SubagentSnapshot {
                    id: id.clone(),
                    ordinal,
                    agent: "reviewer".into(),
                    title: format!("Review module {ordinal}"),
                    mode: SubagentMode::Spawn,
                    status: SubagentStatus::Working,
                },
                occurrence: ToolCallOccurrence {
                    parent_session_id: SUBAGENT_PROFILE_SESSION.to_string(),
                    issuing_message_id: 90.into(),
                    call_id: ToolCallId::from(format!("profile-delegate-{ordinal}")),
                },
                model: "anthropic/claude-opus-5".into(),
                child_session_id: format!("profile-child-{ordinal}"),
            },
        );
    }
    // Settle the delegate calls too, so the profile covers receipt suppression
    // alongside child lifecycle rows and child views.
    for ordinal in 1..=3u16 {
        screen.on_event(AgentEvent::ToolStarted {
            id: format!("profile-delegate-{ordinal}"),
            name: "delegate".to_string(),
            args: serde_json::json!({
                "agent": "reviewer",
                "prompt": "Review the changed module and report anything its tests do not cover.",
                "mode": "spawn",
                "title": format!("Review module {ordinal}")
            })
            .to_string(),
        });
        screen.on_event(AgentEvent::ToolResult {
            id: format!("profile-delegate-{ordinal}"),
            name: "delegate".to_string(),
            output: serde_json::json!({
                "id": format!("sa_{ordinal:032x}"),
                "ordinal": ordinal,
                "outcome": serde_json::Value::Null
            })
            .to_string(),
            status: ToolStatus::Ok,
        });
    }
    // One steer as well: its row names its child from neither payload, so it
    // is the shape that resolves a child record at cement time and renders the
    // frozen result per frame. The delegate rows above cover neither.
    screen.on_event(AgentEvent::ToolStarted {
        id: "profile-steer".to_string(),
        name: "subagent_send".to_string(),
        args: serde_json::json!({
            "id": format!("sa_{:032x}", 1),
            "text": "Stop editing the parser and report what you have so far."
        })
        .to_string(),
    });
    screen.on_event(AgentEvent::ToolResult {
        id: "profile-steer".to_string(),
        name: "subagent_send".to_string(),
        output: r#"{"route":"steered"}"#.to_string(),
        status: ToolStatus::Ok,
    });
    if let Some(id) = screen.cycle_subagent_selection(true) {
        screen.select_subagent_for_inspection();
        screen.on_subagent_event(
            id.clone(),
            1,
            SubagentEvent::Inner(Box::new(AgentEvent::TextChunk(
                "Checking the changed module and its tests.".into(),
            ))),
        );
        screen.on_subagent_event(
            id,
            1,
            SubagentEvent::Inner(Box::new(AgentEvent::ToolBatch {
                issuing_message_id: 91.into(),
                calls: vec![ToolBatchCall {
                    id: "reused-child-call".into(),
                    name: "read_file".into(),
                }],
            })),
        );
    }
    Ok(())
}

fn finish_profile_child(screen: &mut Screen, ordinal: u16) -> Result<()> {
    let id = SubagentId::try_from(format!("sa_{ordinal:032x}"))
        .with_context(|| format!("invalid profile child id for ordinal {ordinal}"))?;
    screen.on_subagent_event(
        id.clone(),
        ordinal,
        SubagentEvent::Terminal {
            snapshot: SubagentSnapshot {
                id,
                ordinal,
                agent: "reviewer".into(),
                title: format!("Review module {ordinal}"),
                mode: SubagentMode::Spawn,
                status: SubagentStatus::Finished(SubagentTerminalStatus::Completed),
            },
            outcome: SubagentOutcome {
                status: SubagentTerminalStatus::Completed,
                summary: "Profiled child completed its review.".into(),
                changed_files: Default::default(),
                verification: Vec::new(),
                unresolved: Vec::new(),
                truncation: OutcomeTruncation::default(),
            },
            usage: BudgetUsage::default(),
        },
    );
    Ok(())
}

/// Profile the persistent state band's recurring repaint path. The scripted
/// events cover its owned surfaces in the same production frame pipeline: a
/// connecting request, fresh reasoning, a quiet model wait, an owned-child wait
/// and resumed request, pending and settled report collection, an executing
/// compact activity rail, a dedicated approval surface, and the terminal fault
/// block.
pub fn profile_state_band_workload(registry: &CommandRegistry) -> Result<StateBandWorkloadMetrics> {
    let size = Size::new(100, 30);
    let content_width =
        inline_content_width(size.width).context("state-band profile width is too narrow")?;
    let compiler = FrameCompiler::new(Theme::dark());
    let mut screen = Screen::new();
    screen.start_session(SUBAGENT_PROFILE_SESSION);
    screen.set_activity_detail(ActivityDetail::Compact);
    screen.set_model("anthropic/claude-opus-5".into());
    set_input_with_registry(&mut screen, "profile state-band rendering", registry);
    screen
        .submit_input()
        .context("state-band profile prompt was not accepted")?;

    let mut driver = FrameDriver::new(CountingBackend::new(size.width, size.height));
    let mut previous = RenderFrame::default();
    let mut metrics = StateBandWorkloadMetrics::default();
    let mut render = |screen: &Screen,
                      previous: &mut RenderFrame,
                      metrics: &mut StateBandWorkloadMetrics|
     -> Result<()> {
        let frame = compiler.compile_layout(
            view::layout_with_registry(
                screen,
                content_width,
                size.height,
                compiler.theme(),
                registry,
            ),
            size,
        );
        metrics.max_frame_rows = metrics.max_frame_rows.max(frame.lines.len());
        metrics.child_outcome_frames += usize::from(
            frame
                .lines
                .iter()
                .any(|line| line.plain_text().contains("#3 Review module 3 · completed")),
        );
        driver
            .render(&frame, previous)
            .context("production state-band render failed")?
            .expect_drawn();
        *previous = frame;
        metrics.frames += 1;
        Ok(())
    };

    render(&screen, &mut previous, &mut metrics)?;
    screen.turn_mut().set_tick(63);
    render(&screen, &mut previous, &mut metrics)?;

    screen.on_event(AgentEvent::ReasoningChunk(
        "Checking the state-band timing before the next tool batch.".into(),
    ));
    render(&screen, &mut previous, &mut metrics)?;
    // Exercise the same quiet-model branch that the live state band reaches
    // when a provider stops sending reasoning without ending the turn.
    let quiet_tick = screen.turn().tick() + 225;
    screen.turn_mut().set_tick(quiet_tick);
    render(&screen, &mut previous, &mut metrics)?;

    seed_subagent_profile_workload(&mut screen)?;
    screen.on_event(AgentEvent::ChildrenWaitStarted);
    render(&screen, &mut previous, &mut metrics)?;
    screen.on_event(AgentEvent::ChildrenWaitEnded);
    render(&screen, &mut previous, &mut metrics)?;
    screen.on_event(AgentEvent::TextChunk(
        "The model resumes after its owned children finish.".into(),
    ));
    render(&screen, &mut previous, &mut metrics)?;

    screen.on_event(AgentEvent::ToolStarted {
        id: "state-band-profile-report".into(),
        name: "subagent_result".into(),
        args: r#"{"mode":"all"}"#.into(),
    });
    render(&screen, &mut previous, &mut metrics)?;
    screen.on_event(AgentEvent::ToolResult {
        id: "state-band-profile-report".into(),
        name: "subagent_result".into(),
        output: r#"{"finished":[],"pending":[],"failed":[],"failed_rows":[],"timed_out":false}"#
            .into(),
        status: ToolStatus::Ok,
    });
    render(&screen, &mut previous, &mut metrics)?;

    screen.on_event(AgentEvent::ToolStarted {
        id: "state-band-profile-plan".into(),
        name: "update_plan".into(),
        args: "{}".into(),
    });
    screen.on_event(AgentEvent::ToolResult {
        id: "state-band-profile-plan".into(),
        name: "update_plan".into(),
        output: serde_json::json!({
            "items": [
                {"content": "inspect state-band load", "status": "done"},
                {"content": "profile task-list rows", "status": "in_progress"},
                {"content": "compare repaint volume", "status": "pending"}
            ],
            "done": 1,
            "total": 3
        })
        .to_string(),
        status: ToolStatus::Ok,
    });
    render(&screen, &mut previous, &mut metrics)?;

    let calls = (0..5)
        .map(|index| ToolBatchCall {
            id: format!("state-band-profile-tool-{index}"),
            name: "read_file".into(),
        })
        .collect::<Vec<_>>();
    screen.on_event(AgentEvent::ToolBatch {
        issuing_message_id: 1.into(),
        calls,
    });
    for index in 0..5 {
        screen.on_event(AgentEvent::ToolStarted {
            id: format!("state-band-profile-tool-{index}"),
            name: "read_file".into(),
            args: format!(r#"{{"absolute_path":"src/profile_{index}.rs"}}"#),
        });
    }
    set_input_with_registry(&mut screen, "draft while the batch runs", registry);
    render(&screen, &mut previous, &mut metrics)?;

    screen.on_event(AgentEvent::ApprovalRequested {
        issuing_message_id: pluto_engine::history::MessageId::from(1),
        request_id: "state-band-profile-approval".into(),
        calls: vec![ApprovalCall::new(
            "state-band-profile-call",
            "bash",
            r#"{"command":"cargo test -p pluto-cli","cwd":"/workspace/pluto"}"#,
            ApprovalReason::ExplicitHostRequest,
        )],
    });
    render(&screen, &mut previous, &mut metrics)?;

    finish_profile_child(&mut screen, 3)?;
    render(&screen, &mut previous, &mut metrics)?;

    screen.on_event(AgentEvent::Error(
        "profile terminal fault after held approval".into(),
    ));
    render(&screen, &mut previous, &mut metrics)?;

    let work = driver.backend_mut().take_work();
    metrics.payload_bytes = work.payload_bytes;
    metrics.line_breaks = work.line_breaks;
    Ok(metrics)
}

#[derive(Debug, Default)]
pub struct LargeCementAppendMetrics {
    pub frames: usize,
    pub discontinuity_frames: usize,
    pub payload_bytes: usize,
    pub line_breaks: usize,
}

/// Profile the ordinary non-purge append path on large-cement frames: tall
/// answers cementing at `PromptTurnComplete` while the live block shrinks — the
/// growth-repair case handled by `driver::cement_inline_rows`.
///
/// Uses the same injected dependencies and public execution paths as
/// production (`CountingBackend` + `view::normalize_with_registry` +
/// `FrameDriver::render`), per the profiling gate; no test-only helpers. The
/// scrollback plan is mirrored via the public `plan_scrollback` watermark so
/// `discontinuity_frames` counts frames whose append outgrows the remaining
/// live block — the growth-repair's trigger shape.
pub fn profile_large_cement_append_workload(
    registry: &CommandRegistry,
    turns: usize,
) -> Result<LargeCementAppendMetrics> {
    let size = Size::new(120, 40);
    let compiler = FrameCompiler::new(Theme::dark());
    let content_width =
        inline_content_width(size.width).context("append profile width is too narrow")?;
    let mut screen = Screen::new();
    let mut driver = FrameDriver::new(CountingBackend::new(size.width, size.height));
    let mut previous = RenderFrame::default();
    let mut emission = EmissionState::default();
    let mut metrics = LargeCementAppendMetrics::default();

    for turn in 0..turns {
        set_input_with_registry(&mut screen, format!("profile append turn {turn}"), registry);
        screen.submit_input();
        screen.on_text_chunk(
            (0..48)
                .map(|line| {
                    format!("turn {turn} answer row {line:02}: lorem ipsum dolor sit amet\n")
                })
                .collect(),
        );
        for complete in [false, true] {
            if complete {
                screen.on_event(pluto_engine::agent::AgentEvent::PromptTurnComplete {
                    response: String::new(),
                });
            }
            let layout = view::normalize_with_registry(
                &mut screen,
                compiler.theme(),
                content_width,
                size.height,
                registry,
            );
            let frame = compiler.compile_layout(layout, size);
            let plan = plan_scrollback(&frame, emission);
            emission = plan.next_emission;
            if plan.append.len() > live_count(&frame) {
                metrics.discontinuity_frames += 1;
            }
            driver
                .render(&frame, &previous)
                .context("production large-cement append failed")?
                .expect_drawn();
            previous = frame;
            metrics.frames += 1;
        }
    }
    std::hint::black_box(&previous);
    let work = driver.backend_mut().take_work();
    metrics.payload_bytes = work.payload_bytes;
    metrics.line_breaks = work.line_breaks;
    Ok(metrics)
}

#[derive(Debug, Default)]
pub struct StartupFloorAppendMetrics {
    pub frames: usize,
    pub payload_bytes: usize,
    /// Terminal scrolls spent placing cement above a surviving shell floor.
    pub line_breaks: usize,
    /// Shell rows the appends pushed into native scrollback.
    pub banked_rows: usize,
}

#[derive(Debug, Default)]
pub struct NarrowBandAppendMetrics {
    pub frames: usize,
    pub commands: usize,
    pub payload_bytes: usize,
    pub line_breaks: usize,
    pub banked_rows: usize,
}

/// Profile the driver's one-row transcript band through its public frame API.
/// Command counts include the cursor moves and erases needed when a scroll
/// borrows a volatile row; payload and newline counts alone miss that cost.
pub fn profile_narrow_band_append_workload(appends: usize) -> Result<NarrowBandAppendMetrics> {
    let size = Size::new(40, 4);
    let mut driver = FrameDriver::with_viewport(
        CountingBackend::new(size.width, size.height),
        size,
        Position::new(0, 0),
    );
    let mut previous = RenderFrame::default();
    for count in 1..=appends.saturating_add(1) {
        let frame = RenderFrame {
            lines: (1..=count)
                .map(|id| RenderLine {
                    cement_id: Some(id as u64),
                    ..RenderLine::new(Region::Cement, format!("cement {id}"))
                })
                .chain(
                    ["live", "status", "composer"]
                        .into_iter()
                        .map(|text| RenderLine::new(Region::Live, text)),
                )
                .collect(),
            cursor: None,
            viewport: size,
        };
        driver
            .render(&frame, &previous)
            .context("narrow-band append failed")?
            .expect_drawn();
        previous = frame;
        if count == 1 {
            driver.backend_mut().take_work();
        }
    }
    let banked_rows = driver.backend().terminal.scrollback_lines().len();
    let work = driver.backend_mut().take_work();
    Ok(NarrowBandAppendMetrics {
        frames: appends,
        commands: work.commands,
        payload_bytes: work.payload_bytes,
        line_breaks: work.line_breaks,
        banked_rows,
    })
}

/// Profile appending cement into a band that still holds the shell's own
/// startup output.
///
/// This is the shape the first turns of every real session take: Pluto starts
/// below whatever the shell printed, and the transcript grows into the rows
/// between that output and the composer. The block descends past them while the
/// pane has room, so the appends are written in place and cost no terminal
/// scroll and no scrollback. Scrolling one shell row out per cemented row would
/// spend a `NewLine` each time and move visible shell output into native history
/// to make room on a mostly empty screen.
///
/// `FrameDriver::with_viewport` is the production constructor the runtime uses
/// when it knows where the shell left its cursor, and `CountingBackend` is fed
/// through `FrameDriver::render` as everywhere else here; no test-only helper.
pub fn profile_startup_floor_append_workload(
    registry: &CommandRegistry,
    turns: usize,
) -> Result<StartupFloorAppendMetrics> {
    let size = Size::new(120, 40);
    let floor = 6;
    let compiler = FrameCompiler::new(Theme::dark());
    let content_width =
        inline_content_width(size.width).context("startup floor profile width is too narrow")?;
    let mut screen = Screen::new();
    let mut backend = CountingBackend::new(size.width, size.height);
    for row in 0..floor {
        backend.command(TerminalCommand::MoveTo { column: 0, row })?;
        backend.write(&RenderLine::new(
            Region::Cement,
            format!("shell startup row {row}"),
        ))?;
    }
    backend.command(TerminalCommand::MoveTo {
        column: 0,
        row: floor,
    })?;
    backend.take_work();
    let mut driver = FrameDriver::with_viewport(backend, size, Position::new(0, floor));
    let mut previous = RenderFrame::default();
    let mut metrics = StartupFloorAppendMetrics::default();

    for turn in 0..turns {
        set_input_with_registry(&mut screen, format!("profile floor turn {turn}"), registry);
        screen.submit_input();
        screen.on_text_chunk(format!("turn {turn} answer\n"));
        screen.on_event(pluto_engine::agent::AgentEvent::PromptTurnComplete {
            response: String::new(),
        });
        let layout = view::normalize_with_registry(
            &mut screen,
            compiler.theme(),
            content_width,
            size.height,
            registry,
        );
        let frame = compiler.compile_layout(layout, size);
        driver
            .render(&frame, &previous)
            .context("production startup-floor append failed")?
            .expect_drawn();
        previous = frame;
        metrics.frames += 1;
    }
    std::hint::black_box(&previous);
    metrics.banked_rows = driver.backend().terminal.scrollback_lines().len();
    let work = driver.backend_mut().take_work();
    metrics.payload_bytes = work.payload_bytes;
    metrics.line_breaks = work.line_breaks;
    Ok(metrics)
}

#[derive(Debug, Default)]
pub struct ThemeSwitchMetrics {
    pub append_payload_bytes: usize,
    pub repaint_payload_bytes: usize,
    pub history_rows_replayed: usize,
    pub purge_count: usize,
    pub repaint_layout_duration: std::time::Duration,
}

/// Profile what a `/theme` switch costs the terminal.
///
/// `ActiveRenderer::set_theme` schedules an immediate reflow because cement is
/// emit-once and an append-only `Update` cannot revise it. That makes a theme
/// swap a purge-and-replay of the whole transcript, so the volume is worth
/// measuring rather than assuming: `append_payload_bytes` is what building the
/// transcript cost, `repaint_payload_bytes` what re-issuing it under a new
/// palette costs.
///
/// Same injected dependencies and public paths as production: `CountingBackend`
/// over `FrameCompiler::set_theme` and `render_reflow_with_emission`, with no
/// test-only helpers.
pub fn profile_theme_switch_workload(
    registry: &CommandRegistry,
    history_items: usize,
    cap: usize,
) -> Result<ThemeSwitchMetrics> {
    let size = Size::new(100, 30);
    let content_width =
        inline_content_width(size.width).context("theme profile width is too narrow")?;
    let mut compiler = FrameCompiler::new(Theme::dark());
    let mut screen = Screen::new();
    for index in 0..history_items {
        set_input_with_registry(
            &mut screen,
            format!("canonical theme profile history {index}"),
            registry,
        );
        screen.submit_input();
        screen.cement_live();
    }

    let mut driver = FrameDriver::new(CountingBackend::new(size.width, size.height));
    let mut metrics = ThemeSwitchMetrics::default();

    let layout = view::normalize_with_registry(
        &mut screen,
        compiler.theme(),
        content_width,
        size.height,
        registry,
    );
    let frame = compiler.compile_layout(layout, size);
    driver
        .render(&frame, &RenderFrame::default())
        .context("production pre-switch append failed")?
        .expect_drawn();
    metrics.append_payload_bytes = driver.backend_mut().take_work().payload_bytes;

    compiler.set_theme(Theme::light());
    let started = Instant::now();
    let mut live = view::normalize_live_with_registry(
        &mut screen,
        compiler.theme(),
        content_width,
        size.height,
        registry,
    );
    let (mut history, emission, _, _) =
        view::render_history_tail(&screen, content_width, compiler.theme(), Some(cap));
    metrics.history_rows_replayed = history.len();
    history.append(&mut live.lines);
    live.lines = history;
    let repainted = compiler.compile_layout(live, size);
    metrics.repaint_layout_duration = started.elapsed();
    driver
        .render_reflow_with_emission(&repainted, emission, ReplayScope::Complete)
        .context("production theme repaint failed")?;
    let work = driver.backend_mut().take_work();
    metrics.repaint_payload_bytes = work.payload_bytes;
    metrics.purge_count = work.purge_count;
    Ok(metrics)
}

#[derive(Debug, Default)]
pub struct ApprovalWorkloadMetrics {
    pub frames: usize,
    pub payload_bytes: usize,
    pub line_breaks: usize,
}

/// Profile the focused approval palette's repaint path.
///
/// This uses the same injected registry, frame compiler, structured driver,
/// and terminal backend as production. The only synthetic input is the agent
/// approval event and the arrow navigation that changes the selected row.
pub fn profile_approval_workload(
    registry: &CommandRegistry,
    navigation_steps: usize,
) -> Result<ApprovalWorkloadMetrics> {
    let calls = vec![ApprovalCall::new(
        "profile-approval-call",
        "bash",
        r#"{"command":"cargo test -p pluto-cli","cwd":"/workspace/pluto"}"#,
        ApprovalReason::ExplicitHostRequest,
    )];
    profile_approval_calls(registry, navigation_steps, calls)
}

/// Profile the prompt for external files, which fits itself to the pane on
/// every frame, with more arguments than there is room for.
pub fn profile_external_approval_workload(
    registry: &CommandRegistry,
    navigation_steps: usize,
) -> Result<ApprovalWorkloadMetrics> {
    profile_approval_calls(registry, navigation_steps, external_approval_calls())
}

/// A folder read and a write of a large file outside the workspace.
pub(super) fn external_approval_calls() -> Vec<ApprovalCall> {
    let target = |raw: &str, path: &str, exists| ExternalFileView {
        argument: PathArgument::Named("absolute_path"),
        raw: raw.to_string(),
        path: path.into(),
        exists,
        missing_folders: 0,
        is_credential: false,
    };
    let write_args = serde_json::json!({
        "absolute_path": "/data/reports/new.txt",
        "content": "one line of the report\n".repeat(400),
    });
    vec![
        ApprovalCall::for_external_files(
            "profile-external-read",
            "list_directory",
            r#"{"absolute_path":"reports","max_depth":3}"#,
            ExternalFilesView {
                action: ExternalAction::ReadFolder,
                targets: vec![target("reports", "/data/reports", true)],
                session_scope: Some(ExternalReadGrant::DirSubtree {
                    canonical_dir: "/data/reports".into(),
                }),
            },
        ),
        ApprovalCall::for_external_files(
            "profile-external-write",
            "write_file",
            write_args.to_string(),
            ExternalFilesView {
                action: ExternalAction::Create,
                targets: vec![target(
                    "/data/reports/new.txt",
                    "/data/reports/new.txt",
                    false,
                )],
                session_scope: None,
            },
        ),
    ]
}

fn profile_approval_calls(
    registry: &CommandRegistry,
    navigation_steps: usize,
    calls: Vec<ApprovalCall>,
) -> Result<ApprovalWorkloadMetrics> {
    let size = Size::new(100, 30);
    let content_width =
        inline_content_width(size.width).context("approval profile width is too narrow")?;
    let mut screen = Screen::new();
    screen.on_event(AgentEvent::ApprovalRequested {
        issuing_message_id: pluto_engine::history::MessageId::from(1),
        request_id: "profile-approval".into(),
        calls,
    });

    let compiler = FrameCompiler::new(Theme::dark());
    let mut driver = FrameDriver::new(CountingBackend::new(size.width, size.height));
    let initial = compiler.compile_layout(
        view::layout_with_registry(
            &screen,
            content_width,
            size.height,
            compiler.theme(),
            registry,
        ),
        size,
    );
    driver
        .render(&initial, &RenderFrame::default())
        .context("production approval initial render failed")?
        .expect_drawn();

    let mut previous = initial;
    let mut metrics = ApprovalWorkloadMetrics {
        frames: 1,
        ..Default::default()
    };
    // A triangle wave over the whole action list rather than a toggle between
    // the first two rows: the palette's repaint cost depends on which row the
    // marker leaves and enters. Read from the open menu so it keeps covering
    // the list as that changes.
    let rows = screen
        .modals()
        .approval()
        .map_or(0, |approval| approval.actions().len());
    let span = rows.saturating_sub(1).max(1);
    for step in 0..navigation_steps {
        if let Some(approval) = screen.modals_mut().approval_mut() {
            approval.move_selection(if step % (2 * span) < span { 1 } else { -1 });
        }
        let next = compiler.compile_layout(
            view::layout_with_registry(
                &screen,
                content_width,
                size.height,
                compiler.theme(),
                registry,
            ),
            size,
        );
        driver
            .render(&next, &previous)
            .context("production approval navigation render failed")?
            .expect_drawn();
        previous = next;
        metrics.frames += 1;
    }
    let work = driver.backend_mut().take_work();
    metrics.payload_bytes = work.payload_bytes;
    metrics.line_breaks = work.line_breaks;
    Ok(metrics)
}

/// Profile the full-height command-palette open/close transition. The small
/// viewport is deliberate: it drives the same canonical visible reflow used
/// when a palette has displaced the transcript into native scrollback.
pub fn profile_palette_reflow_workload(
    registry: &CommandRegistry,
) -> Result<ApprovalWorkloadMetrics> {
    let size = Size::new(100, 12);
    let content_width =
        inline_content_width(size.width).context("palette profile width is too narrow")?;
    let mut screen = Screen::new();
    screen.start_session("profile-palette-session");
    for index in 0..4 {
        set_input_with_registry(
            &mut screen,
            format!("profile palette history {index}"),
            registry,
        );
        screen.submit_input();
        screen.cement_live();
    }

    let compiler = FrameCompiler::new(Theme::dark());
    let mut driver = FrameDriver::new(CountingBackend::new(size.width, size.height));
    let initial = compiler.compile_layout(
        view::layout_with_registry(
            &screen,
            content_width,
            size.height,
            compiler.theme(),
            registry,
        ),
        size,
    );
    driver
        .render(&initial, &RenderFrame::default())
        .context("production palette initial render failed")?
        .expect_drawn();

    set_input_with_registry(&mut screen, "/", registry);
    let open = compiler.compile_layout(
        view::layout_with_registry(
            &screen,
            content_width,
            size.height,
            compiler.theme(),
            registry,
        ),
        size,
    );
    driver
        .render(&open, &initial)
        .context("production palette open render failed")?
        .expect_drawn();

    screen.palette_dismiss();
    let closed = compiler.compile_layout(
        view::layout_with_registry(
            &screen,
            content_width,
            size.height,
            compiler.theme(),
            registry,
        ),
        size,
    );
    driver
        .render(&closed, &open)
        .context("production palette close render failed")?
        .expect_drawn();

    let work = driver.backend_mut().take_work();
    Ok(ApprovalWorkloadMetrics {
        frames: 3,
        payload_bytes: work.payload_bytes,
        line_breaks: work.line_breaks,
    })
}

#[derive(Debug, Default)]
pub struct PaletteCoverageMetrics {
    pub frames: usize,
    pub payload_bytes: usize,
    /// Terminal scrolls spent while the palette covered the transcript.
    pub covered_line_breaks: usize,
    /// Bytes written into the band while the palette covered the transcript.
    pub covered_payload_bytes: usize,
    /// Terminal scrolls the close spent banking what no longer fits.
    pub close_line_breaks: usize,
    /// Whether the close rebuilt rather than redrawing the visible rows.
    pub close_purge_count: usize,
}

/// Profile tool receipts cementing while a command palette covers the
/// transcript — the shape `profile_palette_reflow_workload` cannot reach,
/// because a quiescent open/close has nothing to append.
///
/// The workload records work while cement reaches the visible band under the
/// palette, then measures the close separately. This distinguishes ordinary
/// covered repaint from the cost of restoring the transcript after the overlay.
/// It uses the same injected dependencies and public paths as production.
pub fn profile_palette_coverage_append_workload(
    registry: &CommandRegistry,
    receipts: usize,
) -> Result<PaletteCoverageMetrics> {
    // Tall enough that the palette leaves a band above it, and enough history
    // that the palette covers part of the transcript rather than none: those
    // two together are what the filling-overlay workload cannot reach.
    let size = Size::new(100, 40);
    let content_width =
        inline_content_width(size.width).context("palette profile width is too narrow")?;
    let mut screen = Screen::new();
    screen.start_session("profile-palette-coverage");
    for index in 0..8 {
        set_input_with_registry(
            &mut screen,
            format!("profile palette coverage history {index}"),
            registry,
        );
        screen.submit_input();
        screen.cement_live();
    }
    set_input_with_registry(&mut screen, "profile palette coverage", registry);
    screen.submit_input();

    let compiler = FrameCompiler::new(Theme::dark());
    let mut driver = FrameDriver::new(CountingBackend::new(size.width, size.height));
    let mut metrics = PaletteCoverageMetrics::default();
    let compile = |screen: &mut Screen| {
        compiler.compile_layout(
            view::normalize_with_registry(
                screen,
                compiler.theme(),
                content_width,
                size.height,
                registry,
            ),
            size,
        )
    };

    let mut previous = compile(&mut screen);
    driver
        .render(&previous, &RenderFrame::default())
        .context("production coverage initial render failed")?
        .expect_drawn();
    metrics.frames += 1;

    set_input_with_registry(&mut screen, "/", registry);
    let open = compile(&mut screen);
    driver
        .render(&open, &previous)
        .context("production coverage palette open failed")?
        .expect_drawn();
    previous = open;
    metrics.frames += 1;
    metrics.payload_bytes += driver.backend_mut().take_work().payload_bytes;

    for index in 0..receipts {
        screen.on_event(AgentEvent::ToolStarted {
            id: format!("coverage-{index}"),
            name: "read_file".into(),
            args: format!(r#"{{"absolute_path":"coverage-{index}.rs"}}"#),
        });
        screen.on_event(AgentEvent::ToolResult {
            id: format!("coverage-{index}"),
            name: "read_file".into(),
            output: format!("read coverage-{index}.rs"),
            status: ToolStatus::Ok,
        });
        let cemented = compile(&mut screen);
        driver
            .render(&cemented, &previous)
            .context("production coverage append failed")?
            .expect_drawn();
        previous = cemented;
        metrics.frames += 1;
    }
    let covered = driver.backend_mut().take_work();
    metrics.payload_bytes += covered.payload_bytes;
    metrics.covered_line_breaks = covered.line_breaks;
    metrics.covered_payload_bytes = covered.payload_bytes;

    screen.palette_dismiss();
    let closed = compile(&mut screen);
    driver
        .render(&closed, &previous)
        .context("production coverage palette close failed")?
        .expect_drawn();
    metrics.frames += 1;
    let close = driver.backend_mut().take_work();
    metrics.payload_bytes += close.payload_bytes;
    metrics.close_line_breaks = close.line_breaks;
    metrics.close_purge_count = close.purge_count;
    Ok(metrics)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ChildSessionViewMetrics {
    pub frames: usize,
    pub payload_bytes: usize,
    /// Bytes written while the view streamed child output and scrolled.
    pub view_payload_bytes: usize,
    /// Streamed frames that showed the viewed child's progress.
    pub progress_frames: usize,
    /// Streamed frames that showed the viewed child's running call.
    pub running_call_frames: usize,
    /// Bytes the child's animation wrote over idle-root ticks.
    pub idle_tick_payload_bytes: usize,
    /// Idle-root ticks whose frame differed from the one before.
    pub idle_ticks_changed: usize,
    /// Rows those ticks pushed into scrollback.
    pub idle_tick_scrollback_rows: usize,
    /// Terminal scrolls spent while root cement arrived under the view.
    pub covered_line_breaks: usize,
    /// Terminal scrolls the close spent banking what no longer fits.
    pub close_line_breaks: usize,
    /// Whether the close rebuilt rather than redrawing the visible rows.
    pub close_purge_count: usize,
}

const IDLE_CHILD_TICKS: usize = 8;

/// Profile the full child session view: child output streaming into it,
/// scrolling, root cement arriving underneath, the child animating after the
/// root goes idle, and the close. Production screen entry points and the real
/// frame driver throughout.
pub fn profile_child_session_view_workload(
    registry: &CommandRegistry,
    root_receipts: usize,
) -> Result<ChildSessionViewMetrics> {
    let size = Size::new(100, 30);
    let content_width =
        inline_content_width(size.width).context("child view profile width is too narrow")?;
    let mut screen = Screen::new();
    screen.start_session("profile-state-band-root");
    for index in 0..8 {
        set_input_with_registry(&mut screen, format!("child view history {index}"), registry);
        screen.submit_input();
        screen.cement_live();
    }
    set_input_with_registry(&mut screen, "profile the child session view", registry);
    screen.submit_input();
    seed_subagent_profile_workload(&mut screen)?;
    if screen.selected_subagent_child().is_none() {
        screen.cycle_subagent_selection(true);
    }
    let (child, ordinal) = screen
        .selected_subagent_child()
        .map(|child| (child.snapshot.id.clone(), child.snapshot.ordinal))
        .context("the profile seeded no child to view")?;

    let compiler = FrameCompiler::new(Theme::dark());
    let mut driver = FrameDriver::new(CountingBackend::new(size.width, size.height));
    let mut metrics = ChildSessionViewMetrics::default();
    let frame_of = |screen: &mut Screen| {
        view::normalize_with_registry(
            screen,
            compiler.theme(),
            content_width,
            size.height,
            registry,
        )
    };
    let compile = |screen: &mut Screen| compiler.compile_layout(frame_of(screen), size);
    let shows = |frame: &view::Frame, text: &str| {
        frame
            .lines
            .iter()
            .any(|line| line.plain_text().contains(text))
    };
    let mut previous = compile(&mut screen);
    driver
        .render(&previous, &RenderFrame::default())
        .context("child view initial render failed")?
        .expect_drawn();
    metrics.frames += 1;
    metrics.payload_bytes += driver.backend_mut().take_work().payload_bytes;

    screen
        .open_child_session()
        .context("the profile child was not selected")?;
    for index in 0..48 {
        let call = format!("child-view-call-{}", index / 8);
        let event = match index % 8 {
            2 => AgentEvent::ToolStarted {
                id: call.clone(),
                name: "bash".into(),
                args: format!(r#"{{"command":"{call}"}}"#),
            },
            5 => AgentEvent::ToolResult {
                id: call.clone(),
                name: "bash".into(),
                output: format!("{call} done"),
                status: ToolStatus::Ok,
            },
            _ => AgentEvent::Progress(format!("child view progress {index}")),
        };
        screen.on_subagent_event(
            child.clone(),
            ordinal,
            SubagentEvent::Inner(Box::new(event)),
        );
        if index % 8 == 7 {
            screen.handle_overlay_key(Key::PageUp);
        }
        let frame = frame_of(&mut screen);
        metrics.progress_frames += usize::from(shows(&frame, "child view progress"));
        metrics.running_call_frames +=
            usize::from(index % 8 > 2 && index % 8 < 5 && shows(&frame, &call));
        let next = compiler.compile_layout(frame, size);
        driver
            .render(&next, &previous)
            .context("child view stream frame failed")?
            .expect_drawn();
        previous = next;
        metrics.frames += 1;
    }
    let streamed = driver.backend_mut().take_work();
    metrics.payload_bytes += streamed.payload_bytes;
    metrics.view_payload_bytes = streamed.payload_bytes;

    for index in 0..root_receipts {
        screen.on_event(AgentEvent::ToolStarted {
            id: format!("view-coverage-{index}"),
            name: "read_file".into(),
            args: format!(r#"{{"absolute_path":"view-coverage-{index}.rs"}}"#),
        });
        screen.on_event(AgentEvent::ToolResult {
            id: format!("view-coverage-{index}"),
            name: "read_file".into(),
            output: format!("read view-coverage-{index}.rs"),
            status: ToolStatus::Ok,
        });
        let cemented = compile(&mut screen);
        driver
            .render(&cemented, &previous)
            .context("child view covered append failed")?
            .expect_drawn();
        previous = cemented;
        metrics.frames += 1;
    }
    let covered = driver.backend_mut().take_work();
    metrics.payload_bytes += covered.payload_bytes;
    metrics.covered_line_breaks = covered.line_breaks;

    screen.on_event(AgentEvent::PromptTurnComplete {
        response: "profile root done".into(),
    });
    screen.handle_overlay_key(Key::End);
    screen.on_subagent_event(
        child.clone(),
        ordinal,
        SubagentEvent::Inner(Box::new(AgentEvent::ToolStarted {
            id: "child-view-idle-call".into(),
            name: "bash".into(),
            args: r#"{"command":"child-view-idle-call"}"#.into(),
        })),
    );
    let settled = compile(&mut screen);
    driver
        .render(&settled, &previous)
        .context("child view root idle frame failed")?
        .expect_drawn();
    previous = settled;
    metrics.frames += 1;
    metrics.payload_bytes += driver.backend_mut().take_work().payload_bytes;
    let scrollback_before_idle = driver.backend_mut().terminal.scrollback_lines().len();
    for _ in 0..IDLE_CHILD_TICKS {
        screen.advance_subagent_tick();
        let next = compile(&mut screen);
        metrics.idle_ticks_changed += usize::from(next != previous);
        driver
            .render(&next, &previous)
            .context("child view idle tick failed")?
            .expect_drawn();
        previous = next;
        metrics.frames += 1;
    }
    let idle = driver.backend_mut().take_work();
    metrics.payload_bytes += idle.payload_bytes;
    metrics.idle_tick_payload_bytes = idle.payload_bytes;
    metrics.idle_tick_scrollback_rows = driver
        .backend_mut()
        .terminal
        .scrollback_lines()
        .len()
        .saturating_sub(scrollback_before_idle);

    finish_profile_child(&mut screen, ordinal)?;
    screen.handle_overlay_key(Key::Esc);
    let closed_view = frame_of(&mut screen);
    if !shows(&closed_view, "#1 Review module 1 · completed") {
        anyhow::bail!("child session profile did not render its parent outcome row");
    }
    let closed = compiler.compile_layout(closed_view, size);
    driver
        .render(&closed, &previous)
        .context("child view close failed")?
        .expect_drawn();
    metrics.frames += 1;
    let close = driver.backend_mut().take_work();
    metrics.payload_bytes += close.payload_bytes;
    metrics.close_line_breaks = close.line_breaks;
    metrics.close_purge_count = close.purge_count;
    Ok(metrics)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SubagentPickerMetrics {
    pub frames: usize,
    pub payload_bytes: usize,
    pub list_payload_bytes: usize,
    pub child_session_payload_bytes: usize,
    pub return_payload_bytes: usize,
    pub editor_payload_bytes: usize,
}

/// Profile the list, child transcript round trip, message editor, and pending
/// action. Keystrokes go through the same overlay handler as terminal input.
pub fn profile_subagent_picker_workload(
    registry: &CommandRegistry,
) -> Result<SubagentPickerMetrics> {
    let size = Size::new(100, 30);
    let content_width =
        inline_content_width(size.width).context("subagent picker profile width is too narrow")?;
    let mut screen = Screen::new();
    screen.start_session(SUBAGENT_PROFILE_SESSION);
    seed_subagent_profile_workload(&mut screen)?;
    set_input_with_registry(&mut screen, "/subagents", registry);
    let effects = crate::ui::command::dispatch::submit(&mut screen, registry);
    if !effects.is_empty()
        || screen
            .modals()
            .overlay()
            .is_none_or(|overlay| overlay.subagent_picker_ref().is_none())
    {
        anyhow::bail!("/subagents did not open the picker locally");
    }

    let compiler = FrameCompiler::new(Theme::dark());
    let mut driver = FrameDriver::new(CountingBackend::new(size.width, size.height));
    let compile = |screen: &mut Screen| {
        compiler.compile_layout(
            view::layout_with_registry(
                screen,
                content_width,
                size.height,
                compiler.theme(),
                registry,
            ),
            size,
        )
    };
    let mut metrics = SubagentPickerMetrics::default();
    let mut previous = compile(&mut screen);
    driver
        .render(&previous, &RenderFrame::default())
        .context("subagent picker initial render failed")?
        .expect_drawn();
    metrics.frames += 1;
    let initial = driver.backend_mut().take_work();
    metrics.payload_bytes += initial.payload_bytes;
    metrics.list_payload_bytes += initial.payload_bytes;

    let open = screen.handle_overlay_key(Key::Enter);
    let [crate::ui::contract::UiEffect::LoadSubagentTranscript { id, request }] = open.as_slice()
    else {
        anyhow::bail!("subagent picker did not request the selected transcript");
    };
    screen.install_subagent_transcript(id, *request, Ok(Vec::new()));
    if screen
        .modals()
        .overlay()
        .is_none_or(|overlay| overlay.child_session_ref().is_none())
    {
        anyhow::bail!("subagent picker did not open the child transcript");
    }
    let child_view = compile(&mut screen);
    driver
        .render(&child_view, &previous)
        .context("subagent child transcript render failed")?
        .expect_drawn();
    previous = child_view;
    metrics.frames += 1;
    let child_work = driver.backend_mut().take_work();
    metrics.payload_bytes += child_work.payload_bytes;
    metrics.child_session_payload_bytes += child_work.payload_bytes;

    if !screen.handle_overlay_key(Key::Esc).is_empty()
        || screen
            .modals()
            .overlay()
            .is_none_or(|overlay| overlay.subagent_picker_ref().is_none())
    {
        anyhow::bail!("Escape did not return to the subagent picker");
    }
    let returned = compile(&mut screen);
    driver
        .render(&returned, &previous)
        .context("subagent picker return render failed")?
        .expect_drawn();
    previous = returned;
    metrics.frames += 1;
    let return_work = driver.backend_mut().take_work();
    metrics.payload_bytes += return_work.payload_bytes;
    metrics.return_payload_bytes += return_work.payload_bytes;

    let mut render_after_key = |screen: &mut Screen, message: &'static str| -> Result<()> {
        let next = compile(screen);
        driver
            .render(&next, &previous)
            .context(message)?
            .expect_drawn();
        previous = next;
        metrics.frames += 1;
        let work = driver.backend_mut().take_work();
        metrics.payload_bytes += work.payload_bytes;
        metrics.editor_payload_bytes += work.payload_bytes;
        Ok(())
    };
    screen.handle_overlay_key(Key::Char('m'));
    render_after_key(&mut screen, "subagent message editor render failed")?;
    for character in "Please inspect the updated parsing path and its error cases.".chars() {
        screen.handle_overlay_key(Key::Char(character));
    }
    render_after_key(&mut screen, "subagent message typing render failed")?;
    let action = screen.handle_overlay_key(Key::Enter);
    if !action.iter().any(|effect| {
        matches!(
            effect,
            crate::ui::contract::UiEffect::ExecuteSubagentAction { .. }
        )
    }) {
        anyhow::bail!("subagent picker did not emit its message action");
    }
    render_after_key(&mut screen, "subagent pending action render failed")?;
    Ok(metrics)
}

/// Profile the persistent status-line indicator used while automatic host
/// approval is active. The screen and renderer are the production path; input
/// token changes provide the ordinary status-line redraw shape across frames.
pub fn profile_auto_approve_status_workload(
    registry: &CommandRegistry,
    frames: usize,
) -> Result<ApprovalWorkloadMetrics> {
    let size = Size::new(100, 30);
    let content_width =
        inline_content_width(size.width).context("auto-approve profile width is too narrow")?;
    let mut screen = Screen::new();
    screen.set_auto_approve(true);
    screen.set_model("provider/model".into());
    let compiler = FrameCompiler::new(Theme::dark());
    let mut driver = FrameDriver::new(CountingBackend::new(size.width, size.height));
    let mut previous = compiler.compile_layout(
        view::layout_with_registry(
            &screen,
            content_width,
            size.height,
            compiler.theme(),
            registry,
        ),
        size,
    );
    driver
        .render(&previous, &RenderFrame::default())
        .context("production auto-approve initial render failed")?
        .expect_drawn();
    for input_tokens in 1..=frames {
        screen.tokens_mut().set_input_tokens(input_tokens as u64);
        let next = compiler.compile_layout(
            view::layout_with_registry(
                &screen,
                content_width,
                size.height,
                compiler.theme(),
                registry,
            ),
            size,
        );
        driver
            .render(&next, &previous)
            .context("production auto-approve status render failed")?
            .expect_drawn();
        previous = next;
    }
    let work = driver.backend_mut().take_work();
    Ok(ApprovalWorkloadMetrics {
        frames: frames + 1,
        payload_bytes: work.payload_bytes,
        line_breaks: work.line_breaks,
    })
}

#[derive(Debug, Default)]
pub struct SubagentOccupancyWorkloadMetrics {
    pub frames: usize,
    pub payload_bytes: usize,
    pub line_breaks: usize,
}

/// Profile changing child occupancy while Zen and a hidden preference exercise
/// the live status-line override through the production renderer.
pub fn profile_subagent_occupancy_workload(
    registry: &CommandRegistry,
    frames: usize,
) -> Result<SubagentOccupancyWorkloadMetrics> {
    let size = Size::new(100, 30);
    let content_width = inline_content_width(size.width)
        .context("subagent occupancy profile width is too narrow")?;
    let mut screen = Screen::new();
    screen.set_layout(UiLayout::Zen);
    let hidden: [String; 0] = [];
    screen
        .statusline_state_mut()
        .set_config(StatusLineConfig::from_labels_with_order(
            Some(&hidden),
            None,
        ));
    let capacity = SubagentOccupancySnapshot::default().capacity;
    screen.update_subagent_occupancy(SubagentOccupancySnapshot {
        capacity,
        operation_owned: usize::from(capacity > 0),
    });

    let compiler = FrameCompiler::new(Theme::dark());
    let mut driver = FrameDriver::new(CountingBackend::new(size.width, size.height));
    let mut previous = compiler.compile_layout(
        view::layout_with_registry(
            &screen,
            content_width,
            size.height,
            compiler.theme(),
            registry,
        ),
        size,
    );
    driver
        .render(&previous, &RenderFrame::default())
        .context("production subagent occupancy initial render failed")?
        .expect_drawn();

    for step in 0..frames {
        let total = step % capacity.saturating_add(1);
        screen.update_subagent_occupancy(SubagentOccupancySnapshot {
            capacity,
            operation_owned: total,
        });
        let next = compiler.compile_layout(
            view::layout_with_registry(
                &screen,
                content_width,
                size.height,
                compiler.theme(),
                registry,
            ),
            size,
        );
        driver
            .render(&next, &previous)
            .context("production subagent occupancy status render failed")?
            .expect_drawn();
        previous = next;
    }

    let work = driver.backend_mut().take_work();
    Ok(SubagentOccupancyWorkloadMetrics {
        frames: frames + 1,
        payload_bytes: work.payload_bytes,
        line_breaks: work.line_breaks,
    })
}

#[derive(Debug, Default)]
pub struct CompactActivityWorkloadMetrics {
    pub frames: usize,
    pub payload_bytes: usize,
    pub line_breaks: usize,
    pub max_frame_rows: usize,
}

/// Profile the compact activity path while a mixed tool sequence is running,
/// including the static provider-wait row after the final tool result.
///
/// The workload deliberately uses the ordinary event reducer and renderer
/// entry points. Its row cap is the behavior being protected: adding more
/// calls changes the receipt text, not the size of the volatile live block.
pub fn profile_compact_activity_workload(
    registry: &CommandRegistry,
    calls: usize,
) -> Result<CompactActivityWorkloadMetrics> {
    profile_compact_activity_workload_with_mode(registry, calls, false)
}

/// Profile the compact activity path while a long successful read burst runs.
/// The reducer still receives one production event per call; only the rail
/// presentation coalesces the resulting chronology.
pub fn profile_compact_read_burst_workload(
    registry: &CommandRegistry,
    calls: usize,
) -> Result<CompactActivityWorkloadMetrics> {
    profile_compact_activity_workload_with_mode(registry, calls, true)
}

fn profile_compact_activity_workload_with_mode(
    registry: &CommandRegistry,
    calls: usize,
    read_burst: bool,
) -> Result<CompactActivityWorkloadMetrics> {
    let size = Size::new(100, 30);
    let content_width =
        inline_content_width(size.width).context("compact activity profile width is too narrow")?;
    let mut screen = Screen::new();
    screen.set_activity_detail(crate::ui::transcript::ActivityDetail::Compact);
    screen.submit_input();

    let compiler = FrameCompiler::new(Theme::dark());
    let mut driver = FrameDriver::new(CountingBackend::new(size.width, size.height));
    let mut previous = RenderFrame::default();
    let mut metrics = CompactActivityWorkloadMetrics::default();

    let mut render = |screen: &mut Screen,
                      previous: &mut RenderFrame,
                      metrics: &mut CompactActivityWorkloadMetrics|
     -> Result<()> {
        let layout = view::layout_with_registry(
            screen,
            content_width,
            size.height,
            compiler.theme(),
            registry,
        );
        let frame = compiler.compile_layout(layout, size);
        metrics.max_frame_rows = metrics.max_frame_rows.max(frame.lines.len());
        driver
            .render(&frame, previous)
            .context("production compact activity render failed")?
            .expect_drawn();
        *previous = frame;
        metrics.frames += 1;
        Ok(())
    };

    screen.on_event(AgentEvent::ReasoningChunk(
        "Checking independent inputs before reporting the result.".into(),
    ));
    render(&mut screen, &mut previous, &mut metrics)?;
    for index in 0..calls {
        let name = if read_burst {
            "read_file"
        } else {
            // The mutation is not decoration: it closes the activity segment,
            // cementing a receipt and reopening a rail. That is the compact
            // path's only recurring allocation-and-cement step, so a workload
            // without it measures the cheap half of production.
            match index % 5 {
                0 => "read_file",
                1 => "search_files",
                2 => "bash",
                3 => "edit_file",
                _ => "list_directory",
            }
        };
        let id = format!("profile-compact-{index}");
        screen.on_event(AgentEvent::ToolStarted {
            id: id.clone(),
            name: name.into(),
            args: format!(r#"{{"absolute_path":"pluto-cli/src/profile_{index}.rs"}}"#),
        });
        render(&mut screen, &mut previous, &mut metrics)?;
        screen.on_event(AgentEvent::ToolResult {
            id,
            name: name.into(),
            output: if name == "edit_file" {
                serde_json::json!({
                    "operation": "edit",
                    "path": format!("pluto-cli/src/profile_{index}.rs"),
                    "lines_added": 3,
                    "lines_removed": 1,
                    "diff": "@@ -1,2 +1,4 @@\n-let a = 1;\n+let a = 2;\n+let b = 3;\n+let c = 4;"
                })
                .to_string()
            } else {
                format!("profile result {index}")
            },
            status: pluto_engine::agent::ToolStatus::Ok,
        });
        render(&mut screen, &mut previous, &mut metrics)?;
    }
    // The quiet state is an independent hot render path: all activity rows are
    // settled, so the rail must stop cycling the spinner and format the
    // model-update age plus its recovery affordance.
    let quiet_tick = screen.turn().tick() + 225;
    screen.turn_mut().set_tick(quiet_tick);
    render(&mut screen, &mut previous, &mut metrics)?;
    screen.on_event(AgentEvent::PromptTurnComplete {
        response: String::new(),
    });
    render(&mut screen, &mut previous, &mut metrics)?;

    let work = driver.backend_mut().take_work();
    metrics.payload_bytes = work.payload_bytes;
    metrics.line_breaks = work.line_breaks;
    Ok(metrics)
}

#[derive(Debug, Default)]
pub struct CoveredAppendMetrics {
    pub frames: usize,
    pub payload_bytes: usize,
    /// Terminal scrolls spent while the palette covered the transcript.
    pub covered_line_breaks: usize,
    /// Purges the coordinator performed across the covered appends.
    ///
    /// The number this workload exists for. A refused frame costs one bounded
    /// replay, so a count equal to the append count means correctness bought a
    /// reconstruction per frame; a count of one means the first refusal restored
    /// a canonical offset and the rest were ordinary.
    pub covered_purges: usize,
    /// Every terminal scroll the workload spent, the replay's included. Not rows
    /// replayed: a purge-and-replay and a band scroll both land here, which is
    /// what makes it a cost figure rather than a row count.
    pub line_breaks: usize,
}

#[derive(Debug, Default)]
pub struct BlockedReflowMetrics {
    pub frames: usize,
    /// Replay preparations spent while the request was blocked. The invariant
    /// this workload exists for: blocked time costs none, however long it
    /// lasts and however much the user navigates under the overlay.
    ///
    /// Preparations, not purges. A deferred attempt formats the bounded
    /// history and then discards it, writing nothing to the terminal, so a
    /// backend counting purges reports zero for the retry loop this measures.
    pub blocked_replays: usize,
    /// Bytes written while blocked. Not zero — the overlay still repaints —
    /// but it must not scale with the replay the request is waiting for.
    pub blocked_payload_bytes: usize,
    /// Replay preparations spent once the transcript was uncovered. One, or
    /// the request was served twice.
    pub resumed_replays: usize,
    pub resumed_payload_bytes: usize,
    /// Replay preparations spent by the ordinary update after the
    /// reconstruction settled. A stale request shows up here.
    pub settled_replays: usize,
}

/// Profile the blocked-and-resumed reconstruction lifecycle: a long transcript
/// under a full-height overlay, resized, navigated while covered, waited out,
/// then uncovered.
///
/// The deferred lifecycle is a recurring interaction state and the independent
/// resize and palette workloads do not reach it: both measure a reconstruction
/// that runs, and the cost in question is the one a *blocked* request must not
/// spend. Time is injected rather than slept through, so the quiet period
/// elapsing is part of what is measured.
///
/// Driven through the real `ActiveRenderer` for the same reason the covered
/// append workload is: the decision is the coordinator's.
pub fn profile_blocked_reflow_workload(
    registry: &CommandRegistry,
    covered_navigations: usize,
    max_rows: usize,
) -> Result<BlockedReflowMetrics> {
    // Short enough that the model picker fills it, which is the state with no
    // band to replay into.
    let size = Size::new(100, 12);
    let mut state = UiState::new(std::sync::Arc::new(registry.clone()));
    state.start_session("profile-blocked-reflow");
    for index in 0..24 {
        for character in format!("profile blocked reflow history {index}").chars() {
            state.reduce(UiEvent::Key(Key::Char(character)));
        }
        state.reduce(UiEvent::Key(Key::Enter));
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::PromptTurnComplete {
                response: format!("history {index}"),
            },
        )));
    }

    let mut renderer = ActiveRenderer::with_backend(
        CountingBackend::new(size.width, size.height),
        Theme::dark(),
        size.width,
        size.height,
        Position::new(0, 0),
        Some(max_rows),
    );
    let mut metrics = BlockedReflowMetrics::default();

    renderer
        .render(&mut state, size.width, size.height, FrameRequest::Update)
        .context("settled frame failed")?;
    metrics.frames += 1;
    for character in "/model".chars() {
        state.reduce(UiEvent::Key(Key::Char(character)));
    }
    state.reduce(UiEvent::Key(Key::Enter));
    renderer
        .render(&mut state, size.width, size.height, FrameRequest::Update)
        .context("opening the picker failed")?;
    metrics.frames += 1;
    let _ = renderer.backend_mut().take_work();
    let replays_before_block = renderer.reconstruction_entries();

    // The resize that schedules the request, and the attempt that discovers
    // the overlay and blocks.
    let start = Instant::now();
    renderer.observe_resize(size.width, size.height - 1, false, start);
    renderer
        .reconstruct_now(&mut state, size.width, size.height)
        .context("blocked reconstruction failed")?;
    metrics.frames += 1;
    // The attempt that discovers the overlay is the one the request is
    // entitled to. Everything after it, until a frame uncovers the
    // transcript, is the retry this measures.
    let blocked_baseline = renderer.reconstruction_entries();
    anyhow::ensure!(
        blocked_baseline == replays_before_block + 1,
        "the blocked-reflow fixture never reached a blocked request"
    );

    // Navigation under the overlay, then time passing. Neither is allowed to
    // prepare a replay.
    for _ in 0..covered_navigations {
        state.reduce(UiEvent::Key(Key::Down));
        renderer
            .render(&mut state, size.width, size.height, FrameRequest::Update)
            .context("covered navigation failed")?;
        metrics.frames += 1;
    }
    let waited = start + std::time::Duration::from_secs(60);
    if renderer.reflow_due(waited) {
        renderer
            .reconstruct_now(&mut state, size.width, size.height)
            .context("idle blocked reconstruction failed")?;
        metrics.frames += 1;
    }
    metrics.blocked_replays = renderer.reconstruction_entries() - blocked_baseline;
    metrics.blocked_payload_bytes = renderer.backend_mut().take_work().payload_bytes;
    let resumed_baseline = renderer.reconstruction_entries();

    // Uncovering re-arms the request; the event loop's reflow arm is what
    // serves it, so the workload runs both steps in that order. A close that
    // the driver refuses would reconstruct inside the draw instead, and the
    // purge count is the same either way — which is the point of counting
    // purges rather than calls.
    state.reduce(UiEvent::Key(Key::Esc));
    renderer
        .render(&mut state, size.width, size.height, FrameRequest::Update)
        .context("closing the picker failed")?;
    metrics.frames += 1;
    if renderer.reflow_due(Instant::now()) {
        renderer
            .reconstruct_now(&mut state, size.width, size.height)
            .context("resumed reconstruction failed")?;
        metrics.frames += 1;
    }
    metrics.resumed_replays = renderer.reconstruction_entries() - resumed_baseline;
    metrics.resumed_payload_bytes = renderer.backend_mut().take_work().payload_bytes;
    let settled_baseline = renderer.reconstruction_entries();

    state.reduce(UiEvent::Key(Key::Char('x')));
    renderer
        .render(&mut state, size.width, size.height, FrameRequest::Update)
        .context("settled update after the reconstruction failed")?;
    metrics.frames += 1;
    metrics.settled_replays = renderer.reconstruction_entries() - settled_baseline;
    Ok(metrics)
}

/// Profile appends arriving under a palette when native history holds only a
/// bounded replay — the path a covered append now takes through the coordinator.
///
/// This is the cost the reconstruction request introduced. The driver refuses a
/// frame it cannot place, and `ActiveRenderer` answers with a replay bounded by
/// `resize_reflow_max_rows`; the question this measures is how often that
/// happens, because a reconstruction per ordinary frame would be a bad trade for
/// the ordering it buys.
///
/// Driven through the real `ActiveRenderer`, not a stand-in: the decision being
/// measured is the coordinator's, and a profiler that re-implemented it would
/// measure its own copy.
pub fn profile_covered_append_under_bounded_history_workload(
    registry: &CommandRegistry,
    receipts: usize,
    max_rows: usize,
) -> Result<CoveredAppendMetrics> {
    // A short pane, so a filtered palette hides transcript rows while still
    // leaving a band: that is the state a covered append is refused in, and a
    // tall pane never reaches it.
    let size = Size::new(100, 14);
    let mut state = UiState::new(std::sync::Arc::new(registry.clone()));
    state.start_session("profile-covered-append");
    // Through the reducer, which is how a prompt reaches the transcript in
    // production: `UiState` deliberately exposes no way to mutate the model.
    for index in 0..24 {
        for character in format!("profile covered append history {index}").chars() {
            state.reduce(UiEvent::Key(Key::Char(character)));
        }
        state.reduce(UiEvent::Key(Key::Enter));
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::PromptTurnComplete {
                response: format!("history {index}"),
            },
        )));
    }

    let mut renderer = ActiveRenderer::with_backend(
        CountingBackend::new(size.width, size.height),
        Theme::dark(),
        size.width,
        size.height,
        Position::new(0, 0),
        Some(max_rows),
    );
    let mut metrics = CoveredAppendMetrics::default();

    // The bounded replay that leaves no canonical offset. Same entry point the
    // settled resize uses.
    renderer
        .reconstruct_now(&mut state, size.width, size.height)
        .context("bounded reconstruction failed")?;
    metrics.frames += 1;
    let replay = renderer.backend_mut().take_work();
    metrics.payload_bytes += replay.payload_bytes;
    metrics.line_breaks += replay.line_breaks;

    // A filtered palette: it hides transcript rows and still leaves a band, which
    // is the state where a fresh row has somewhere to go and the append is refused.
    for character in "/theme".chars() {
        state.reduce(UiEvent::Key(Key::Char(character)));
    }
    renderer
        .render(&mut state, size.width, size.height, FrameRequest::Update)
        .context("palette open failed")?;
    metrics.frames += 1;
    metrics.payload_bytes += renderer.backend_mut().take_work().payload_bytes;

    for index in 0..receipts {
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolStarted {
            id: format!("covered-{index}"),
            name: "read_file".into(),
            args: format!(r#"{{"absolute_path":"covered-{index}.rs"}}"#),
        })));
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolResult {
            id: format!("covered-{index}"),
            name: "read_file".into(),
            output: format!("read covered-{index}.rs"),
            status: ToolStatus::Ok,
        })));
        renderer
            .render(&mut state, size.width, size.height, FrameRequest::Update)
            .context("covered append failed")?;
        metrics.frames += 1;
    }
    let covered = renderer.backend_mut().take_work();
    metrics.payload_bytes += covered.payload_bytes;
    metrics.covered_line_breaks = covered.line_breaks;
    metrics.covered_purges = covered.purge_count;
    metrics.line_breaks += covered.line_breaks;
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
    let catalog = ThemeCatalog::bundled();
    let registry = Arc::new(builtin_registry(
        &catalog,
        &std::collections::BTreeMap::new(),
        &[],
    )?);
    let project_mcp: crate::runtime::ProjectMcpProfileMetrics =
        crate::runtime::profile_project_mcp_workload();
    println!(
        "project MCP approval prompt: renders={} elapsed={:.1}ms rows={} bytes={}",
        project_mcp.renders,
        project_mcp.elapsed.as_secs_f64() * 1e3,
        project_mcp.rows,
        project_mcp.payload_bytes,
    );
    let cancellation = profile_stream_cancellation_workload(Arc::clone(&registry), 192)?;
    println!(
        "source-backed stream cancellation: frames={} deferred-chunks={} queued={:.1}ms \
         acknowledgement={:.1}ms bytes={} line-breaks={}",
        cancellation.frames,
        cancellation.deferred_chunks,
        cancellation.queued_duration.as_secs_f64() * 1e3,
        cancellation.acknowledgement_duration.as_secs_f64() * 1e3,
        cancellation.payload_bytes,
        cancellation.line_breaks,
    );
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
    let theme = profile_theme_switch_workload(&registry, 10_100, 10_000)?;
    println!(
        "source-backed theme switch: repaint-layout={:.1}ms replayed-rows={} \
         append-bytes={} repaint-bytes={} purges={}",
        theme.repaint_layout_duration.as_secs_f64() * 1e3,
        theme.history_rows_replayed,
        theme.append_payload_bytes,
        theme.repaint_payload_bytes,
        theme.purge_count,
    );
    let phased = profile_busy_phases_workload(&registry)?;
    println!(
        "source-backed busy phases: frames={} max-rows={} bytes={} line-breaks={}",
        phased.frames, phased.max_frame_rows, phased.payload_bytes, phased.line_breaks,
    );
    let composer = profile_composer_history_workload(Arc::clone(&registry), 80, 64)?;
    println!(
        "source-backed composer over settled history: keys={} elapsed={:.1}ms bytes={} \
         line-breaks={} terminal-rows={}",
        composer.frames,
        composer.elapsed.as_secs_f64() * 1e3,
        composer.payload_bytes,
        composer.line_breaks,
        composer.terminal_rows,
    );
    let reasoning_fold = profile_reasoning_fold_workload(&registry)?;
    println!(
        "source-backed reasoning fold: frames={} max-rows={} bytes={} line-breaks={}",
        reasoning_fold.frames,
        reasoning_fold.max_frame_rows,
        reasoning_fold.payload_bytes,
        reasoning_fold.line_breaks,
    );
    let state_band = profile_state_band_workload(&registry)?;
    println!(
        "source-backed state band: frames={} max-rows={} bytes={} line-breaks={} child-outcome-frames={}",
        state_band.frames,
        state_band.max_frame_rows,
        state_band.payload_bytes,
        state_band.line_breaks,
        state_band.child_outcome_frames,
    );
    let occupancy = profile_subagent_occupancy_workload(&registry, 12)?;
    println!(
        "source-backed subagent occupancy: frames={} bytes={} line-breaks={}",
        occupancy.frames, occupancy.payload_bytes, occupancy.line_breaks,
    );
    let subagent_picker = profile_subagent_picker_workload(&registry)?;
    println!(
        "source-backed subagent picker: frames={} bytes={} list-bytes={} child-view-bytes={} \
         return-bytes={} editor-bytes={}",
        subagent_picker.frames,
        subagent_picker.payload_bytes,
        subagent_picker.list_payload_bytes,
        subagent_picker.child_session_payload_bytes,
        subagent_picker.return_payload_bytes,
        subagent_picker.editor_payload_bytes,
    );
    let palette = profile_palette_reflow_workload(&registry)?;
    println!(
        "source-backed palette reflow: frames={} bytes={} line-breaks={}",
        palette.frames, palette.payload_bytes, palette.line_breaks,
    );
    let child_view = profile_child_session_view_workload(&registry, 4)?;
    println!(
        "source-backed child session view: frames={} bytes={} view-bytes={} \
         covered-line-breaks={} idle-tick-bytes={} idle-tick-scrollback-rows={} \
         close-line-breaks={} close-purges={}",
        child_view.frames,
        child_view.payload_bytes,
        child_view.view_payload_bytes,
        child_view.covered_line_breaks,
        child_view.idle_tick_payload_bytes,
        child_view.idle_tick_scrollback_rows,
        child_view.close_line_breaks,
        child_view.close_purge_count,
    );
    let coverage = profile_palette_coverage_append_workload(&registry, 4)?;
    println!(
        "source-backed palette coverage: frames={} bytes={} covered-line-breaks={} \
         close-line-breaks={}",
        coverage.frames,
        coverage.payload_bytes,
        coverage.covered_line_breaks,
        coverage.close_line_breaks,
    );
    println!(
        "source-backed palette coverage close: purges={}",
        coverage.close_purge_count,
    );
    let covered = profile_covered_append_under_bounded_history_workload(&registry, 6, 12)?;
    println!(
        "source-backed covered append under bounded history: frames={} appends={} \
         purges={} line-breaks={} bytes={}",
        covered.frames, 6, covered.covered_purges, covered.line_breaks, covered.payload_bytes,
    );
    let blocked = profile_blocked_reflow_workload(&registry, 6, 12)?;
    println!(
        "source-backed blocked reflow: frames={} blocked-replays={} blocked-bytes={} \
         resumed-replays={} resumed-bytes={} settled-replays={}",
        blocked.frames,
        blocked.blocked_replays,
        blocked.blocked_payload_bytes,
        blocked.resumed_replays,
        blocked.resumed_payload_bytes,
        blocked.settled_replays,
    );
    let floor = profile_startup_floor_append_workload(&registry, 4)?;
    println!(
        "source-backed startup floor append: frames={} bytes={} line-breaks={} banked-rows={}",
        floor.frames, floor.payload_bytes, floor.line_breaks, floor.banked_rows,
    );
    let narrow = profile_narrow_band_append_workload(4)?;
    println!(
        "narrow-band append: frames={} commands={} bytes={} line-breaks={} banked-rows={}",
        narrow.frames,
        narrow.commands,
        narrow.payload_bytes,
        narrow.line_breaks,
        narrow.banked_rows,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        profile_approval_workload, profile_auto_approve_status_workload,
        profile_blocked_reflow_workload, profile_busy_phases_workload,
        profile_child_session_view_workload, profile_compact_activity_workload,
        profile_compact_read_burst_workload, profile_composer_history_workload,
        profile_covered_append_under_bounded_history_workload, profile_external_approval_workload,
        profile_large_cement_append_workload, profile_palette_coverage_append_workload,
        profile_palette_reflow_workload, profile_production_resize_workload,
        profile_reasoning_fold_workload, profile_startup_floor_append_workload,
        profile_state_band_workload, profile_subagent_occupancy_workload,
        profile_subagent_picker_workload, profile_theme_switch_workload,
    };
    use crate::ui::command::test_registry;

    #[test]
    fn project_mcp_approval_profile_covers_scrolling_and_rendering() {
        let metrics = crate::runtime::profile_project_mcp_workload();
        assert_eq!(metrics.renders, 96);
        assert!(metrics.rows > 0);
        assert!(metrics.payload_bytes > 0);
    }

    #[test]
    fn narrow_band_profile_counts_scroll_repair_commands() {
        let metrics = super::profile_narrow_band_append_workload(4).unwrap();
        assert_eq!(metrics.frames, 4);
        assert_eq!(metrics.banked_rows, 4);
        assert_eq!(metrics.line_breaks, 4);
        assert_eq!(metrics.commands, 108, "{metrics:?}");
        assert!(metrics.payload_bytes > 0);
    }

    #[test]
    fn theme_switch_profile_records_a_full_purge_and_replay() {
        let metrics = profile_theme_switch_workload(&test_registry(), 100, 40).unwrap();
        // One purge: the swap replays history rather than appending to it.
        assert_eq!(metrics.purge_count, 1);
        assert!(metrics.history_rows_replayed > 0);
        assert!(metrics.append_payload_bytes > 0);
        // The repaint re-issues every replayed row with its palette, so its
        // payload scales with the replay depth (the cap here, not the full
        // history) rather than with what actually changed.
        assert!(
            metrics.repaint_payload_bytes > metrics.history_rows_replayed * 20,
            "theme repaint looks too cheap to be a real replay: {metrics:?}"
        );
    }

    #[test]
    fn append_profile_records_frames_and_work() {
        let metrics = profile_large_cement_append_workload(&test_registry(), 3).unwrap();
        assert_eq!(metrics.frames, 6);
        assert!(
            metrics.discontinuity_frames > 0,
            "tall-answer turns must trigger the growth-repair shape: {metrics:?}"
        );
        assert!(metrics.payload_bytes > 0);
    }

    #[test]
    fn resize_profile_records_preview_reflow_and_post_stream_work() {
        let metrics = profile_production_resize_workload(&test_registry(), 100, 40).unwrap();
        assert_eq!(metrics.preview_count, 4);
        assert_eq!(metrics.settled_rebuild_count, 1);
        assert_eq!(metrics.post_consolidation_rebuild_count, 1);
        assert_eq!(metrics.purge_count, 2);
        // Two capped tails plus the six-row root header retained outside each
        // cap (including its separator before replayed transcript).
        assert!(metrics.history_rows_formatted <= 92);
        assert_eq!(
            metrics.history_rows_formatted,
            metrics.history_rows_replayed
        );
        assert!(metrics.payload_bytes > 0);
    }

    #[test]
    fn busy_phases_profile_covers_each_busy_transition() {
        let metrics = profile_busy_phases_workload(&test_registry()).unwrap();
        assert_eq!(metrics.frames, 5);
        assert!(metrics.max_frame_rows > 0);
        assert!(metrics.payload_bytes > 0);
        assert!(metrics.line_breaks > 0);
    }

    #[test]
    fn composer_history_profile_runs_repeated_input_over_a_resumed_transcript() {
        let metrics = profile_composer_history_workload(test_registry(), 80, 12).unwrap();
        assert_eq!(metrics.frames, 12);
        assert!(metrics.terminal_rows > 0);
        assert!(metrics.payload_bytes > 0);
        assert!(metrics.line_breaks > 0);
    }

    #[test]
    fn reasoning_fold_profile_runs_reducer_and_live_render_transitions() {
        let metrics = profile_reasoning_fold_workload(&test_registry()).unwrap();
        assert_eq!(metrics.frames, 5);
        assert!(metrics.max_frame_rows > 0);
        assert!(metrics.payload_bytes > 0);
        assert!(metrics.line_breaks > 0);
    }

    #[test]
    fn state_band_profile_covers_its_owned_state_transitions() {
        let metrics = profile_state_band_workload(&test_registry()).unwrap();
        assert_eq!(metrics.frames, 14);
        assert!(metrics.max_frame_rows > 0);
        assert!(metrics.payload_bytes > 0);
        assert!(metrics.line_breaks > 0);
        assert!(metrics.child_outcome_frames > 0);
    }

    #[test]
    fn subagent_picker_profile_covers_child_view_return_navigation() {
        let metrics = profile_subagent_picker_workload(&test_registry()).unwrap();
        assert_eq!(metrics.frames, 6);
        assert!(metrics.child_session_payload_bytes > 0);
        assert!(metrics.return_payload_bytes > 0);
    }

    #[test]
    fn approval_profile_records_navigation_repaints() {
        let metrics = profile_approval_workload(&test_registry(), 4).unwrap();
        assert_eq!(metrics.frames, 5);
        assert!(metrics.payload_bytes > 0);
        assert!(metrics.line_breaks > 0);
    }

    #[test]
    fn external_approval_profile_records_navigation_repaints() {
        let metrics = profile_external_approval_workload(&test_registry(), 4).unwrap();
        assert_eq!(metrics.frames, 5);
        assert!(metrics.payload_bytes > 0);
        assert!(metrics.line_breaks > 0);
    }

    /// Not `> 0`: while the pane has room above the composer, cement is written
    /// into it rather than scrolled through it, so these turns cost the terminal
    /// no scroll and put nothing in native scrollback. Every line break here
    /// would be a row of the shell's own startup output pushed off a screen that
    /// is mostly empty, and every banked row would be that output leaving the
    /// display — which is how a blank row ended up in native history behind it.
    #[test]
    fn startup_floor_append_profile_neither_scrolls_nor_banks_while_the_pane_has_room() {
        let metrics = profile_startup_floor_append_workload(&test_registry(), 4).unwrap();
        assert_eq!(metrics.frames, 4);
        assert!(metrics.payload_bytes > 0);
        assert_eq!(
            metrics.line_breaks, 0,
            "appending below a startup floor scrolled the terminal: {metrics:?}"
        );
        assert_eq!(
            metrics.banked_rows, 0,
            "appending below a startup floor banked a row: {metrics:?}"
        );
    }

    #[test]
    fn palette_profile_covers_full_height_open_and_close() {
        let metrics = profile_palette_reflow_workload(&test_registry()).unwrap();
        assert_eq!(metrics.frames, 3);
        assert!(metrics.payload_bytes > 0);
        // Not `> 0`: a palette covers the transcript and gives it back, so the
        // whole open/close must not scroll the terminal even once. Every line
        // break here would evict a visible transcript row into native
        // scrollback, where the restore then draws it a second time — one
        // duplicate per open/close cycle.
        assert_eq!(
            metrics.line_breaks, 0,
            "opening and closing a palette scrolled the terminal"
        );
    }

    /// What the reconstruction request costs, measured.
    ///
    /// The number that matters is purges per covered append. One bounded replay
    /// restores a canonical offset, so the appends after the first are ordinary;
    /// a purge per append would mean the ordering guarantee costs a
    /// reconstruction every frame, which is the trade this asserts against.
    ///
    /// Two configurations, because they answer different halves of the question.
    /// Under the shipped row cap the replay is complete, so a canonical offset
    /// exists and a covered append is an ordinary frame: nothing is refused and
    /// the terminal is not scrolled at all. Under a cap small enough to bite,
    /// each covered append that carries cement costs one bounded replay — never
    /// more than one, which is what rules out a retry loop.
    #[test]
    fn a_covered_append_costs_nothing_under_the_shipped_cap_and_one_replay_under_a_biting_one() {
        let appends = 12;
        let shipped = profile_covered_append_under_bounded_history_workload(
            &test_registry(),
            appends,
            // `UiConfig::default_resize_reflow_max_rows`.
            10_000,
        )
        .unwrap();
        assert_eq!(
            shipped.covered_purges, 0,
            "the shipped cap made a covered append reconstruct: {shipped:?}"
        );
        assert_eq!(
            shipped.covered_line_breaks, 0,
            "appending under the palette scrolled the terminal: {shipped:?}"
        );

        let biting =
            profile_covered_append_under_bounded_history_workload(&test_registry(), appends, 12)
                .unwrap();
        assert!(
            biting.covered_purges >= 1,
            "no append was refused, so this measures nothing: {biting:?}"
        );
        assert!(
            biting.covered_purges <= appends,
            "a covered append cost more than one reconstruction: {biting:?}"
        );
    }

    /// Blocked time is free and eligibility costs exactly one reconstruction.
    ///
    /// Covered navigation and a minute of elapsed time must prepare no replay:
    /// the whole point of the blocked state is that neither the timer nor the
    /// refusal route re-enters the path. The frame that uncovers the
    /// transcript serves the request, and the ordinary update after it must
    /// not find a stale one.
    #[test]
    fn a_blocked_request_costs_nothing_until_the_transcript_is_uncovered() {
        let metrics = profile_blocked_reflow_workload(&test_registry(), 6, 12).unwrap();

        assert_eq!(
            metrics.blocked_replays, 0,
            "a blocked request prepared a replay while covered: {metrics:?}"
        );
        assert_eq!(
            metrics.resumed_replays, 1,
            "uncovering did not buy exactly one reconstruction: {metrics:?}"
        );
        assert_eq!(
            metrics.settled_replays, 0,
            "a stale request reconstructed again after it was served: {metrics:?}"
        );
        assert!(
            metrics.blocked_payload_bytes > 0,
            "the covered frames were not drawn, so this measures nothing: {metrics:?}"
        );
    }

    #[test]
    fn palette_coverage_keeps_the_band_live_and_the_close_cheap() {
        let metrics = profile_palette_coverage_append_workload(&test_registry(), 4).unwrap();
        assert_eq!(metrics.frames, 7);
        assert!(metrics.payload_bytes > 0);
        // The band above a shorter palette keeps taking cement as it arrives.
        // Suppressing that would hide a durable notice until the palette
        // closes, which is what the transcript is for.
        assert!(
            metrics.covered_payload_bytes > 0,
            "cement arriving under a palette never reached the band"
        );
        // It reaches the band by repaint, not by scrolling. A scroll would bank
        // a row from after the ones the palette hides, and native scrollback is
        // append-only, so nothing short of a purge could take it back.
        assert_eq!(
            metrics.covered_line_breaks, 0,
            "cement arriving under a palette scrolled the terminal"
        );
        // So the close costs nothing extra: scrollback is still a prefix of the
        // transcript, and the visible rows are redrawn rather than rebuilt.
        assert_eq!(
            metrics.close_purge_count, 0,
            "the close rebuilt when a restore would have done"
        );
    }

    #[test]
    fn child_session_view_holds_covered_cement_and_banks_it_on_close() {
        let metrics = profile_child_session_view_workload(&test_registry(), 4).unwrap();
        assert_eq!(metrics.frames, 63);
        assert_eq!(
            metrics.idle_ticks_changed,
            super::IDLE_CHILD_TICKS,
            "the child froze when the root went idle"
        );
        assert_eq!(
            metrics.idle_tick_scrollback_rows, 0,
            "an idle tick pushed rows into scrollback"
        );
        assert!(metrics.view_payload_bytes > 0, "the view was never drawn");
        assert!(
            metrics.progress_frames > 0,
            "the view never showed the child the workload streams to"
        );
        assert!(
            metrics.running_call_frames > 0,
            "the view never showed the child's running call"
        );
        // A scroll under the covering view would bank a row out of order, and
        // native scrollback is append-only.
        assert_eq!(
            metrics.covered_line_breaks, 0,
            "root cement arriving under the child view scrolled the terminal"
        );
        assert!(
            metrics.close_line_breaks > 0,
            "the close banked nothing, so the covered receipts never reached scrollback"
        );
        assert_eq!(
            metrics.close_purge_count, 0,
            "the close rebuilt when a restore would have done"
        );
    }

    #[test]
    fn auto_approve_profile_records_status_repaints() {
        let metrics = profile_auto_approve_status_workload(&test_registry(), 4).unwrap();
        assert_eq!(metrics.frames, 5);
        assert!(metrics.payload_bytes > 0);
        assert!(metrics.line_breaks > 0);
    }

    #[test]
    fn subagent_occupancy_profile_records_hidden_zen_status_repaints() {
        let metrics = profile_subagent_occupancy_workload(&test_registry(), 4).unwrap();
        assert_eq!(metrics.frames, 5);
        assert!(metrics.payload_bytes > 0);
        assert!(metrics.line_breaks > 0);
    }

    #[test]
    fn compact_activity_profile_keeps_live_frame_bounded() {
        let metrics = profile_compact_activity_workload(&test_registry(), 18).unwrap();
        assert_eq!(metrics.frames, 39);
        assert!(metrics.max_frame_rows > 0);
        assert!(metrics.payload_bytes > 0);
        assert!(metrics.line_breaks > 0);
    }

    #[test]
    fn compact_read_burst_profile_keeps_the_live_path_bounded() {
        let metrics = profile_compact_read_burst_workload(&test_registry(), 64).unwrap();
        assert_eq!(metrics.frames, 131);
        assert!(metrics.max_frame_rows > 0);
        assert!(metrics.payload_bytes > 0);
        assert!(metrics.line_breaks > 0);
    }
}
