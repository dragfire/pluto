//! Deterministic legacy/new renderer profiling over bundled UI fixtures.
//!
//! This is intentionally an opt-in diagnostic, not a timing assertion. It
//! measures production-equivalent end-to-end draws, counts terminal work, and
//! verifies both pipelines leave identical terminal state after every event.

use std::collections::BTreeMap;
use std::io::Result as IoResult;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use termimad::MadSkin;

use crate::mock::{ALL_FIXTURES, FIXTURES_DIR, FixtureAction, FixtureLine, load_fixture};
use crate::theme::{Theme, ThemeCatalog};
use crate::ui::Renderer;
use crate::ui::backend::{Backend, TerminalCommand};
use crate::ui::command::{CommandRegistry, builtin_registry};
use crate::ui::contract::{Key, Reducer, UiEvent};
use crate::ui::frame::FrameCompiler;
use crate::ui::geometry::Size;
use crate::ui::model::{Screen, UiLayout};
use crate::ui::render::{RenderFrame, RenderLine, encode_line};
use crate::ui::shadow::{NewDriver, TerminalState};
use crate::ui::state::UiState;
use crate::ui::term::{TermOp, TermSink, VirtualTerminal};
use crate::ui::view;

const PROFILE_WIDTHS: [u16; 5] = [20, 40, 80, 120, 240];
const PROFILE_HEIGHTS: [u16; 4] = [8, 12, 24, 40];
const PROFILE_LAYOUTS: [UiLayout; 2] = [UiLayout::Transcript, UiLayout::Zen];
const WARMUP_RUNS: usize = 1;
const MEASURED_RUNS: usize = 5;

#[derive(Debug, Clone, Copy, Default)]
struct Work {
    payload_bytes: usize,
    line_breaks: usize,
}

#[derive(Debug, Default)]
struct Samples {
    durations: Vec<Duration>,
    normalize: Vec<Duration>,
    compile: Vec<Duration>,
    emit: Vec<Duration>,
    work: Work,
}

impl Samples {
    fn record(&mut self, timing: DrawTiming, work: Work) {
        self.durations.push(timing.total);
        self.normalize.push(timing.normalize);
        self.compile.push(timing.compile);
        self.emit.push(timing.emit);
        self.work.payload_bytes += work.payload_bytes;
        self.work.line_breaks += work.line_breaks;
    }

    fn summary(&self) -> Summary {
        Summary {
            samples: self.durations.len(),
            median: percentile(&self.durations, 0.50),
            p95: percentile(&self.durations, 0.95),
            p99: percentile(&self.durations, 0.99),
            max: self.durations.iter().copied().max().unwrap_or_default(),
            work: self.work,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct DrawTiming {
    total: Duration,
    normalize: Duration,
    compile: Duration,
    emit: Duration,
}

#[derive(Debug, Clone, Copy, Default)]
struct Summary {
    samples: usize,
    median: Duration,
    p95: Duration,
    p99: Duration,
    max: Duration,
    work: Work,
}

#[derive(Debug, Default)]
struct PairSamples {
    legacy: Samples,
    new: Samples,
    divergences: usize,
}

#[derive(Debug, Default)]
struct ProfileResult {
    #[cfg_attr(not(test), allow(dead_code))]
    events: BTreeMap<&'static str, PairSamples>,
    divergence_examples: Vec<String>,
}

struct ProfileAccumulator<'a> {
    total: &'a mut PairSamples,
    events: &'a mut BTreeMap<&'static str, PairSamples>,
    divergence_examples: &'a mut Vec<String>,
}

#[derive(Debug, Clone, Copy)]
struct ProfileCase {
    layout: UiLayout,
    width: u16,
    height: u16,
    measured: bool,
    order_offset: usize,
}

#[derive(Debug)]
struct CountingSink {
    terminal: VirtualTerminal,
    work: Work,
}

impl CountingSink {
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

impl TermSink for CountingSink {
    fn exec(&mut self, op: &TermOp) -> IoResult<()> {
        if let TermOp::Write(text) = op {
            self.work.payload_bytes += text.len();
            self.work.line_breaks += text.matches("\r\n").count();
        }
        self.terminal.exec(op)
    }

    fn flush(&mut self) -> IoResult<()> {
        TermSink::flush(&mut self.terminal)
    }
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
        if matches!(command, TerminalCommand::NewLine) {
            self.work.payload_bytes += 2;
            self.work.line_breaks += 1;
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

struct NewProfileRenderer {
    screen: Screen,
    compiler: FrameCompiler,
    driver: NewDriver<CountingBackend>,
    previous: RenderFrame,
}

impl NewProfileRenderer {
    fn new(layout: UiLayout, width: u16, height: u16) -> Self {
        let mut screen = Screen::new();
        screen.layout = layout;
        Self {
            screen,
            compiler: FrameCompiler::new(MadSkin::default(), Theme::dark()),
            driver: NewDriver::new(CountingBackend::new(width, height)),
            previous: RenderFrame::default(),
        }
    }
}

fn apply(screen: &mut Screen, line: &FixtureLine) {
    match &line.action {
        FixtureAction::Prompt { text } => {
            screen.input = text.clone();
            screen.submit_input();
        }
        FixtureAction::Cancel => screen.cancel(),
        FixtureAction::Quit => {}
        action => {
            if let Some(event) = action.agent_event() {
                screen.on_event(event);
            }
        }
    }
    screen.tick();
}

fn event_label(action: &FixtureAction) -> &'static str {
    match action {
        FixtureAction::Prompt { .. } => "prompt",
        FixtureAction::TextChunk { .. } => "text",
        FixtureAction::ReasoningChunk { .. } => "reasoning",
        FixtureAction::ToolStarted { .. } => "tool-start",
        FixtureAction::ToolResult { .. } => "tool-result",
        FixtureAction::StreamUsage { .. } => "usage",
        FixtureAction::TurnComplete => "turn-complete",
        FixtureAction::Error { .. } => "error",
        FixtureAction::Cancel => "cancel",
        FixtureAction::Quit => "quit",
    }
}

fn profile_once(
    fixture: &[FixtureLine],
    case: ProfileCase,
    output: &mut ProfileAccumulator<'_>,
    registry: &CommandRegistry,
) -> Result<()> {
    let ProfileCase {
        layout,
        width,
        height,
        measured,
        order_offset,
    } = case;
    let mut legacy_screen = Screen::new();
    legacy_screen.layout = layout;
    let mut legacy = Renderer::with_sink(CountingSink::new(width, height), Theme::dark());
    let mut new = NewProfileRenderer::new(layout, width, height);

    for (event_index, line) in fixture.iter().enumerate() {
        apply(&mut legacy_screen, line);
        apply(&mut new.screen, line);

        let (legacy_timing, new_timing) = if (event_index + order_offset).is_multiple_of(2) {
            let legacy_timing =
                draw_legacy(&mut legacy_screen, &mut legacy, width, height, registry)?;
            let new_timing = draw_new(&mut new, width, height, registry)?;
            (legacy_timing, new_timing)
        } else {
            let new_timing = draw_new(&mut new, width, height, registry)?;
            let legacy_timing =
                draw_legacy(&mut legacy_screen, &mut legacy, width, height, registry)?;
            (legacy_timing, new_timing)
        };
        let legacy_work = legacy.sink_mut().take_work();
        let new_work = new.driver.backend_mut().take_work();

        let legacy_terminal = TerminalState::sample(&legacy.sink().terminal);
        let new_terminal = TerminalState::sample(&new.driver.backend().terminal);
        let diverged = legacy_terminal != new_terminal;

        if measured {
            output.total.legacy.record(legacy_timing, legacy_work);
            output.total.new.record(new_timing, new_work);
            let event = output.events.entry(event_label(&line.action)).or_default();
            event.legacy.record(legacy_timing, legacy_work);
            event.new.record(new_timing, new_work);
            if diverged {
                output.total.divergences += 1;
                event.divergences += 1;
                if output.divergence_examples.len() < 10 {
                    output.divergence_examples.push(format!(
                        "{}x{} {:?} at {} after {:?}: visible={} cursor={} scrollback-row-delta={}",
                        width,
                        height,
                        layout,
                        line.at_ms,
                        line.action,
                        legacy_terminal.visible != new_terminal.visible,
                        legacy_terminal.cursor != new_terminal.cursor,
                        legacy_terminal
                            .scrollback
                            .len()
                            .abs_diff(new_terminal.scrollback.len()),
                    ));
                }
            }
        }
    }
    Ok(())
}

fn draw_legacy(
    screen: &mut Screen,
    renderer: &mut Renderer<CountingSink>,
    width: u16,
    height: u16,
    registry: &CommandRegistry,
) -> Result<DrawTiming> {
    let total_started = Instant::now();
    let started = Instant::now();
    let frame = view::normalize_with_registry(
        screen,
        renderer.skin(),
        renderer.theme(),
        width,
        height,
        registry,
    );
    let normalize = started.elapsed();
    let started = Instant::now();
    renderer
        .draw_frame(frame, height)
        .context("legacy renderer failed during profiling")?;
    Ok(DrawTiming {
        total: total_started.elapsed(),
        normalize,
        compile: Duration::default(),
        emit: started.elapsed(),
    })
}

fn draw_new(
    renderer: &mut NewProfileRenderer,
    width: u16,
    height: u16,
    registry: &CommandRegistry,
) -> Result<DrawTiming> {
    let total_started = Instant::now();
    let started = Instant::now();
    let normalized = view::normalize_with_registry(
        &mut renderer.screen,
        renderer.compiler.skin(),
        renderer.compiler.theme(),
        width,
        height,
        registry,
    );
    let normalize = started.elapsed();
    let started = Instant::now();
    let frame = renderer
        .compiler
        .compile_layout(normalized, Size::new(width, height));
    let compile = started.elapsed();
    let started = Instant::now();
    renderer
        .driver
        .render(&frame, &renderer.previous)
        .context("new renderer failed during profiling")?;
    let emit = started.elapsed();
    renderer.previous = frame;
    Ok(DrawTiming {
        total: total_started.elapsed(),
        normalize,
        compile,
        emit,
    })
}

fn percentile(samples: &[Duration], percentile: f64) -> Duration {
    if samples.is_empty() {
        return Duration::default();
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let index = ((sorted.len() - 1) as f64 * percentile).round() as usize;
    sorted[index]
}

fn ratio(new: Duration, legacy: Duration) -> f64 {
    let legacy = legacy.as_secs_f64();
    if legacy == 0.0 {
        0.0
    } else {
        new.as_secs_f64() / legacy
    }
}

fn print_pair(label: &str, pair: &PairSamples) {
    let legacy = pair.legacy.summary();
    let new = pair.new.summary();
    println!(
        "{label:<28} {:>7} {:>9.1} {:>9.1} {:>7.2}x {:>11} {:>11} {:>9} {:>9} {:>6}",
        legacy.samples,
        legacy.p95.as_secs_f64() * 1e6,
        new.p95.as_secs_f64() * 1e6,
        ratio(new.p95, legacy.p95),
        legacy.work.payload_bytes,
        new.work.payload_bytes,
        legacy.work.line_breaks,
        new.work.line_breaks,
        pair.divergences,
    );
}

fn print_detail(label: &str, pair: &PairSamples) {
    let legacy = pair.legacy.summary();
    let new = pair.new.summary();
    println!("\n{label}");
    println!(
        "  legacy median={:.1}µs p95={:.1}µs p99={:.1}µs max={:.1}µs",
        legacy.median.as_secs_f64() * 1e6,
        legacy.p95.as_secs_f64() * 1e6,
        legacy.p99.as_secs_f64() * 1e6,
        legacy.max.as_secs_f64() * 1e6,
    );
    println!(
        "  new    median={:.1}µs p95={:.1}µs p99={:.1}µs max={:.1}µs",
        new.median.as_secs_f64() * 1e6,
        new.p95.as_secs_f64() * 1e6,
        new.p99.as_secs_f64() * 1e6,
        new.max.as_secs_f64() * 1e6,
    );
    println!(
        "  legacy stage p95: normalize={:.1}µs emit={:.1}µs",
        percentile(&pair.legacy.normalize, 0.95).as_secs_f64() * 1e6,
        percentile(&pair.legacy.emit, 0.95).as_secs_f64() * 1e6,
    );
    println!(
        "  new stage p95:    normalize={:.1}µs compile={:.1}µs emit={:.1}µs",
        percentile(&pair.new.normalize, 0.95).as_secs_f64() * 1e6,
        percentile(&pair.new.compile, 0.95).as_secs_f64() * 1e6,
        percentile(&pair.new.emit, 0.95).as_secs_f64() * 1e6,
    );
}

fn run_profile(
    widths: &[u16],
    heights: &[u16],
    layouts: &[UiLayout],
    warmups: usize,
    iterations: usize,
    print: bool,
    registry: &CommandRegistry,
) -> Result<ProfileResult> {
    let fixtures = ALL_FIXTURES
        .iter()
        .map(|name| {
            load_fixture(&Path::new(FIXTURES_DIR).join(name))
                .with_context(|| format!("failed to load profiling fixture {name}"))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut events = BTreeMap::new();
    let mut divergence_examples = Vec::new();

    if print {
        println!(
            "renderer comparison: {} fixtures, {} layouts, {} sizes, {} warmup + {} measured runs",
            fixtures.len(),
            layouts.len(),
            widths.len() * heights.len(),
            warmups,
            iterations,
        );
        println!(
            "{:<28} {:>7} {:>9} {:>9} {:>8} {:>11} {:>11} {:>9} {:>9} {:>6}",
            "layout/size",
            "samples",
            "old p95",
            "new p95",
            "ratio",
            "old bytes",
            "new bytes",
            "old breaks",
            "new breaks",
            "div",
        );
    }

    for &layout in layouts {
        for &width in widths {
            for &height in heights {
                let mut pair = PairSamples::default();
                for fixture in &fixtures {
                    for iteration in 0..warmups {
                        let mut output = ProfileAccumulator {
                            total: &mut pair,
                            events: &mut events,
                            divergence_examples: &mut divergence_examples,
                        };
                        profile_once(
                            fixture,
                            ProfileCase {
                                layout,
                                width,
                                height,
                                measured: false,
                                order_offset: iteration,
                            },
                            &mut output,
                            registry,
                        )?;
                    }
                    for iteration in 0..iterations {
                        let mut output = ProfileAccumulator {
                            total: &mut pair,
                            events: &mut events,
                            divergence_examples: &mut divergence_examples,
                        };
                        profile_once(
                            fixture,
                            ProfileCase {
                                layout,
                                width,
                                height,
                                measured: true,
                                order_offset: iteration,
                            },
                            &mut output,
                            registry,
                        )?;
                    }
                }
                if print {
                    print_pair(&format!("{layout:?} {width}x{height}"), &pair);
                }
            }
        }
    }

    if print {
        println!("\nby event type:");
        println!(
            "{:<28} {:>7} {:>9} {:>9} {:>8} {:>11} {:>11} {:>9} {:>9} {:>6}",
            "event",
            "samples",
            "old p95",
            "new p95",
            "ratio",
            "old bytes",
            "new bytes",
            "old breaks",
            "new breaks",
            "div",
        );
        for (event, pair) in &events {
            print_pair(event, pair);
        }
        let aggregate = events
            .values()
            .fold(PairSamples::default(), |mut all, pair| {
                all.legacy
                    .durations
                    .extend(pair.legacy.durations.iter().copied());
                all.legacy
                    .normalize
                    .extend(pair.legacy.normalize.iter().copied());
                all.legacy
                    .compile
                    .extend(pair.legacy.compile.iter().copied());
                all.legacy.emit.extend(pair.legacy.emit.iter().copied());
                all.new.durations.extend(pair.new.durations.iter().copied());
                all.new.normalize.extend(pair.new.normalize.iter().copied());
                all.new.compile.extend(pair.new.compile.iter().copied());
                all.new.emit.extend(pair.new.emit.iter().copied());
                all.legacy.work.payload_bytes += pair.legacy.work.payload_bytes;
                all.legacy.work.line_breaks += pair.legacy.work.line_breaks;
                all.new.work.payload_bytes += pair.new.work.payload_bytes;
                all.new.work.line_breaks += pair.new.work.line_breaks;
                all.divergences += pair.divergences;
                all
            });
        print_detail("aggregate detail:", &aggregate);
        println!("\ndivergences: {}", aggregate.divergences);
        for example in &divergence_examples {
            println!("  {example}");
        }
    }

    Ok(ProfileResult {
        events,
        divergence_examples,
    })
}

/// Exercise the production reducer's slash-palette path through both
/// renderers. The fixture profiler intentionally remains prompt/agent-only;
/// this scenario is the focused palette companion and shares one registry
/// snapshot between the two states.
fn profile_palette_scenario(registry: &CommandRegistry) -> Result<()> {
    let registry = Arc::new(registry.clone());
    let mut legacy_state = UiState::new(Arc::clone(&registry));
    let mut new_state = UiState::new(registry);
    let width = 80;
    let height = 24;
    let mut legacy = Renderer::with_sink(CountingSink::new(width, height), Theme::dark());
    let compiler = FrameCompiler::new(MadSkin::default(), Theme::dark());
    let mut driver = NewDriver::new(CountingBackend::new(width, height));
    let mut previous = RenderFrame::default();
    let keys = ['/', 't', 'h', 'e', 'm', 'e', ' ', 'd']
        .into_iter()
        .map(Key::Char)
        .chain([Key::Down, Key::Up])
        .collect::<Vec<_>>();

    for key in keys {
        legacy_state.reduce(UiEvent::Key(key));
        new_state.reduce(UiEvent::Key(key));

        let legacy_frame =
            legacy_state.render_frame(compiler.skin(), compiler.theme(), width, height);
        legacy
            .draw_frame(legacy_frame, height)
            .context("legacy palette profile render failed")?;

        let normalized = new_state.render_frame(compiler.skin(), compiler.theme(), width, height);
        let frame = compiler.compile_layout(normalized, Size::new(width, height));
        driver
            .render(&frame, &previous)
            .context("new palette profile render failed")?;
        previous = frame;

        let old_terminal = TerminalState::sample(&legacy.sink().terminal);
        let new_terminal = TerminalState::sample(&driver.backend().terminal);
        if old_terminal != new_terminal {
            bail!("palette renderer divergence after key {key:?}");
        }
    }
    Ok(())
}

/// Profile both renderers over the exhaustive built-in matrix and print a
/// side-by-side report. Intended for `pluto --profile-renderers`.
pub fn run_renderer_comparison() -> Result<()> {
    if cfg!(debug_assertions) {
        eprintln!(
            "warning: debug build timings are diagnostic only; use `cargo run --release -p pluto-cli -- --profile-renderers` for comparisons"
        );
    }
    let catalog = ThemeCatalog::load(std::env::current_dir()?);
    let registry = builtin_registry(&catalog)?;
    let result = run_profile(
        &PROFILE_WIDTHS,
        &PROFILE_HEIGHTS,
        &PROFILE_LAYOUTS,
        WARMUP_RUNS,
        MEASURED_RUNS,
        true,
        &registry,
    )?;
    profile_palette_scenario(&registry)?;
    println!("palette scenario: reducer/filter/navigation render parity OK");
    if !result.divergence_examples.is_empty() {
        bail!("renderer comparison found correctness divergences; see the examples above");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{profile_palette_scenario, run_profile};
    use crate::ui::command::test_registry;
    use crate::ui::model::UiLayout;

    #[test]
    fn comparison_smoke_test_covers_both_renderers_and_event_categories() {
        let registry = test_registry();
        let result = run_profile(
            &[40],
            &[12],
            &[UiLayout::Transcript],
            0,
            1,
            false,
            &registry,
        )
        .unwrap();
        assert!(result.events.contains_key("prompt"));
        assert!(result.events.contains_key("text"));
        assert!(result.events.contains_key("tool-result"));
        assert!(result.divergence_examples.is_empty());
        assert!(
            result
                .events
                .values()
                .all(|pair| !pair.legacy.durations.is_empty() && !pair.new.durations.is_empty())
        );
        for (event, pair) in &result.events {
            assert_eq!(
                pair.legacy.work.payload_bytes, pair.new.work.payload_bytes,
                "{event} payload bytes"
            );
            assert_eq!(
                pair.legacy.work.line_breaks, pair.new.work.line_breaks,
                "{event} line breaks"
            );
        }
    }

    #[test]
    fn palette_scenario_keeps_both_renderers_in_sync() {
        profile_palette_scenario(&test_registry()).unwrap();
    }

    /// Named regression for the terminal-edge full-redraw bug found by the
    /// exhaustive profiler. Repeated redraws at these geometries used to add
    /// eleven duplicate scrollback rows while leaving the viewport identical.
    #[test]
    fn terminal_edge_redraw_does_not_duplicate_scrollback() {
        for (width, height, layout) in [(20, 24, UiLayout::Transcript), (20, 40, UiLayout::Zen)] {
            let registry = test_registry();
            let result =
                run_profile(&[width], &[height], &[layout], 0, 1, false, &registry).unwrap();
            assert!(
                result.divergence_examples.is_empty(),
                "{layout:?} {width}x{height}: {:?}",
                result.divergence_examples
            );
        }
    }
}
