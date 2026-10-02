use pluto_tui::backend::{Backend, CrosstermBackend, TerminalCommand};
use pluto_tui::driver::FrameDriver;
use pluto_tui::frame::complete_emission_state;
use pluto_tui::geometry::{Position, Size};
use pluto_tui::render::{
    CursorTarget, FrameOutcome, ReflowOutcome, Region, RenderFrame, RenderLine, ReplayScope,
};
use std::cell::RefCell;
use std::io::{self, Write};
use std::rc::Rc;

#[derive(Clone, Default)]
struct SharedBytes(Rc<RefCell<Vec<u8>>>);

impl Write for SharedBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum ScenarioKind {
    BatchAppend,
    Reconstruction,
    LiveGrowth,
    OverlayCoversShell,
    OverlayAppendLiftsShell,
    OverlayCloseEvictsShell,
    TwoRowPane,
    OneRowPane,
    CursorUpdate,
    ReplayComplete,
    ReplayBounded,
    WidthResize,
    HeightResize,
}

impl ScenarioKind {
    fn name(self) -> &'static str {
        match self {
            Self::BatchAppend => "batch-append",
            Self::Reconstruction => "reconstruction",
            Self::LiveGrowth => "live-growth",
            Self::OverlayCoversShell => "overlay-covers-shell",
            Self::OverlayAppendLiftsShell => "overlay-append-lifts-shell",
            Self::OverlayCloseEvictsShell => "overlay-close-evicts-shell",
            Self::TwoRowPane => "two-row-pane",
            Self::OneRowPane => "one-row-pane",
            Self::CursorUpdate => "cursor-in-place-update",
            Self::ReplayComplete => "replay-complete-append",
            Self::ReplayBounded => "replay-bounded-append",
            Self::WidthResize => "resize-width-cycle",
            Self::HeightResize => "resize-height-only-cycle",
        }
    }

    fn initial_geometry(self) -> Size {
        match self {
            Self::TwoRowPane => Size::new(8, 2),
            Self::OneRowPane => Size::new(8, 1),
            Self::WidthResize | Self::HeightResize => Size::new(40, 10),
            Self::BatchAppend
            | Self::Reconstruction
            | Self::LiveGrowth
            | Self::OverlayCoversShell
            | Self::OverlayAppendLiftsShell
            | Self::OverlayCloseEvictsShell
            | Self::CursorUpdate
            | Self::ReplayComplete
            | Self::ReplayBounded => Size::new(8, 4),
        }
    }

    fn floor(self) -> u16 {
        match self {
            Self::OverlayCoversShell
            | Self::OverlayAppendLiftsShell
            | Self::OverlayCloseEvictsShell => 1,
            Self::BatchAppend
            | Self::Reconstruction
            | Self::LiveGrowth
            | Self::TwoRowPane
            | Self::OneRowPane
            | Self::CursorUpdate
            | Self::ReplayComplete
            | Self::ReplayBounded
            | Self::WidthResize
            | Self::HeightResize => 0,
        }
    }

    fn resize_envelope(self) -> bool {
        matches!(self, Self::WidthResize | Self::HeightResize)
    }
}

#[derive(Clone, Copy)]
enum ActionKind {
    Seed,
    Update,
    ReplayComplete,
    ReplayBounded,
    NativeResize,
}

impl ActionKind {
    fn label(self) -> &'static str {
        match self {
            Self::Seed => "seed",
            Self::Update => "update",
            Self::ReplayComplete => "replay-complete",
            Self::ReplayBounded => "replay-bounded",
            Self::NativeResize => "native-resize",
        }
    }
}

#[derive(Clone, Copy)]
enum ShellLocation {
    Absent,
    Screen,
    History,
    Either,
}

impl ShellLocation {
    fn label(self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::Screen => "screen",
            Self::History => "history",
            Self::Either => "either",
        }
    }
}

#[derive(Clone)]
enum CursorContract {
    None,
    Absolute {
        x: u16,
        y: u16,
    },
    Anchor {
        x: u16,
        rows_up: u16,
        marker: String,
    },
}

impl CursorContract {
    fn fields(&self) -> (&'static str, String, String, String) {
        match self {
            Self::None => ("none", "-".into(), "-".into(), "-".into()),
            Self::Absolute { x, y } => ("absolute", x.to_string(), y.to_string(), "-".into()),
            Self::Anchor { x, rows_up, marker } => {
                ("anchor", x.to_string(), rows_up.to_string(), marker.clone())
            }
        }
    }
}

struct ExpectedState {
    cement: Vec<String>,
    live: Vec<String>,
    cursor: CursorContract,
    shell: ShellLocation,
}

#[derive(Clone)]
struct FrameSpec {
    frame: RenderFrame,
    cement: Vec<String>,
    live: Vec<String>,
    cursor: CursorContract,
}

impl FrameSpec {
    fn expected(&self, shell: ShellLocation) -> ExpectedState {
        ExpectedState {
            cement: self.cement.clone(),
            live: self.live.clone(),
            cursor: self.cursor.clone(),
            shell,
        }
    }

    fn resized(&self, size: Size) -> Self {
        let mut frame = self.frame.clone();
        frame.viewport = size;
        Self {
            frame,
            ..self.clone()
        }
    }
}

enum Action {
    Seed,
    Update {
        frame: RenderFrame,
        previous: RenderFrame,
    },
    Replay {
        frame: RenderFrame,
        canonical: RenderFrame,
        scope: ReplayScope,
    },
    NativeResize,
}

struct StepSpec {
    label: &'static str,
    kind: ActionKind,
    size: Size,
    action: Action,
    expected: ExpectedState,
}

struct Scenario {
    kind: ScenarioKind,
    initial: Size,
    floor: u16,
    steps: Vec<StepSpec>,
}

#[derive(Clone, Copy)]
enum OutcomeRecord {
    Seeded,
    Frame(FrameOutcome),
    Reflow(ReflowOutcome),
    NativeResize,
}

impl OutcomeRecord {
    fn label(self) -> String {
        match self {
            Self::Seeded => "Seeded".into(),
            Self::Frame(FrameOutcome::Drawn) => "Drawn".into(),
            Self::Frame(FrameOutcome::ReconstructionRequired(reason)) => {
                format!("ReconstructionRequired:{reason:?}")
            }
            Self::Reflow(ReflowOutcome::Reconstructed) => "Reconstructed".into(),
            Self::Reflow(ReflowOutcome::Deferred) => "Deferred".into(),
            Self::NativeResize => "NativeResize".into(),
        }
    }
}

fn line(region: Region, text: impl Into<String>, cement_id: Option<u64>) -> RenderLine {
    RenderLine {
        cement_id,
        ..RenderLine::new(region, text)
    }
}

fn frame_spec(
    size: Size,
    cement_ids: Vec<u64>,
    live: Vec<String>,
    live_region: Region,
    cursor: Option<CursorTarget>,
) -> io::Result<FrameSpec> {
    let cement = cement_ids
        .iter()
        .map(|id| format!("c{id:02}"))
        .collect::<Vec<_>>();
    let cursor_contract = match cursor {
        None => CursorContract::None,
        Some(target) => {
            let Some(anchor) = live
                .len()
                .checked_sub(1 + usize::from(target.rows_up))
                .and_then(|index| live.get(index))
            else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "cursor target rows_up does not address a live fixture row",
                ));
            };
            CursorContract::Anchor {
                x: target.column,
                rows_up: target.rows_up,
                marker: anchor.clone(),
            }
        }
    };
    let lines = cement_ids
        .into_iter()
        .zip(cement.iter())
        .map(|(id, marker)| line(Region::Cement, marker.clone(), Some(id)))
        .chain(
            live.iter()
                .map(|marker| line(live_region, marker.clone(), None)),
        )
        .collect();
    Ok(FrameSpec {
        frame: RenderFrame {
            lines,
            cursor,
            viewport: size,
        },
        cement,
        live,
        cursor: cursor_contract,
    })
}

fn live_ids(rows: usize) -> Vec<String> {
    (0..rows).map(|row| format!("v{row}")).collect()
}

fn contract_step(
    label: &'static str,
    kind: ActionKind,
    size: Size,
    action: Action,
    frame: &FrameSpec,
    shell: ShellLocation,
) -> StepSpec {
    StepSpec {
        label,
        kind,
        size,
        action,
        expected: frame.expected(shell),
    }
}

fn update_step(
    label: &'static str,
    frame: &FrameSpec,
    previous: &FrameSpec,
    shell: ShellLocation,
) -> StepSpec {
    contract_step(
        label,
        ActionKind::Update,
        frame.frame.viewport,
        Action::Update {
            frame: frame.frame.clone(),
            previous: previous.frame.clone(),
        },
        frame,
        shell,
    )
}

fn update_step_with_expected(
    label: &'static str,
    frame: &FrameSpec,
    previous: &FrameSpec,
    expected: ExpectedState,
) -> StepSpec {
    StepSpec {
        label,
        kind: ActionKind::Update,
        size: frame.frame.viewport,
        action: Action::Update {
            frame: frame.frame.clone(),
            previous: previous.frame.clone(),
        },
        expected,
    }
}

fn replay_step(
    label: &'static str,
    frame: &FrameSpec,
    canonical: &FrameSpec,
    scope: ReplayScope,
    shell: ShellLocation,
) -> StepSpec {
    let kind = match scope {
        ReplayScope::Complete => ActionKind::ReplayComplete,
        ReplayScope::Bounded => ActionKind::ReplayBounded,
    };
    contract_step(
        label,
        kind,
        frame.frame.viewport,
        Action::Replay {
            frame: frame.frame.clone(),
            canonical: canonical.frame.clone(),
            scope,
        },
        frame,
        shell,
    )
}

fn native_resize_step(
    label: &'static str,
    size: Size,
    frame: &FrameSpec,
    shell: ShellLocation,
) -> StepSpec {
    contract_step(
        label,
        ActionKind::NativeResize,
        size,
        Action::NativeResize,
        frame,
        shell,
    )
}

fn scenario(kind: ScenarioKind) -> io::Result<Scenario> {
    let initial = kind.initial_geometry();
    let floor = kind.floor();
    let size = initial;
    let blank = frame_spec(size, vec![], vec![], Region::Live, None)?;
    let mut steps = Vec::new();

    match kind {
        ScenarioKind::BatchAppend => {
            let first = frame_spec(size, vec![1], live_ids(3), Region::Live, None)?;
            let appended = frame_spec(size, vec![1, 2, 3, 4], live_ids(3), Region::Live, None)?;
            steps.push(update_step(
                "first-frame",
                &first,
                &blank,
                ShellLocation::Absent,
            ));
            steps.push(update_step(
                "appended-frame",
                &appended,
                &first,
                ShellLocation::Absent,
            ));
        }
        ScenarioKind::Reconstruction => {
            let frame = frame_spec(size, vec![1, 2, 3, 4], live_ids(3), Region::Live, None)?;
            steps.push(replay_step(
                "complete-reconstruction",
                &frame,
                &frame,
                ReplayScope::Complete,
                ShellLocation::Absent,
            ));
        }
        ScenarioKind::LiveGrowth => {
            let first = frame_spec(size, vec![1], live_ids(3), Region::Live, None)?;
            let grown = frame_spec(size, vec![1], live_ids(4), Region::Live, None)?;
            steps.push(update_step(
                "initial-live",
                &first,
                &blank,
                ShellLocation::Absent,
            ));
            steps.push(update_step(
                "grown-live",
                &grown,
                &first,
                ShellLocation::Absent,
            ));
        }
        ScenarioKind::OverlayCoversShell => {
            let idle = frame_spec(size, vec![], live_ids(3), Region::Live, None)?;
            let overlay = frame_spec(size, vec![], live_ids(4), Region::Palette, None)?;
            steps.push(update_step(
                "idle-over-shell",
                &idle,
                &blank,
                ShellLocation::Either,
            ));
            steps.push(update_step(
                "overlay-covers-shell",
                &overlay,
                &idle,
                ShellLocation::Either,
            ));
        }
        ScenarioKind::OverlayAppendLiftsShell => {
            let idle = frame_spec(size, vec![], live_ids(3), Region::Live, None)?;
            let appended = frame_spec(size, vec![1], live_ids(3), Region::Palette, None)?;
            steps.push(update_step(
                "idle-over-shell",
                &idle,
                &blank,
                ShellLocation::Either,
            ));
            steps.push(update_step(
                "overlay-appends-cement",
                &appended,
                &idle,
                ShellLocation::History,
            ));
        }
        ScenarioKind::OverlayCloseEvictsShell => {
            let small = frame_spec(size, vec![], live_ids(1), Region::Live, None)?;
            let overlay = frame_spec(size, vec![], live_ids(3), Region::Palette, None)?;
            let closed = frame_spec(size, vec![1], live_ids(3), Region::Live, None)?;
            steps.push(update_step(
                "initial-live",
                &small,
                &blank,
                ShellLocation::Either,
            ));
            steps.push(update_step(
                "overlay-open",
                &overlay,
                &small,
                ShellLocation::Either,
            ));
            steps.push(update_step(
                "overlay-close-appends",
                &closed,
                &overlay,
                ShellLocation::History,
            ));
        }
        ScenarioKind::TwoRowPane => {
            let first = frame_spec(size, vec![1], live_ids(1), Region::Live, None)?;
            let appended = frame_spec(size, vec![1, 2, 3, 4], live_ids(1), Region::Live, None)?;
            steps.push(update_step(
                "first-frame",
                &first,
                &blank,
                ShellLocation::Absent,
            ));
            steps.push(update_step(
                "appended-frame",
                &appended,
                &first,
                ShellLocation::Absent,
            ));
        }
        ScenarioKind::OneRowPane => {
            let first = frame_spec(size, vec![1], live_ids(1), Region::Live, None)?;
            let appended = frame_spec(size, vec![1, 2, 3, 4], live_ids(1), Region::Live, None)?;
            steps.push(update_step(
                "first-frame",
                &first,
                &blank,
                ShellLocation::Absent,
            ));
            steps.push(update_step(
                "appended-frame",
                &appended,
                &first,
                ShellLocation::Absent,
            ));
        }
        ScenarioKind::CursorUpdate => {
            let first = frame_spec(
                size,
                vec![],
                vec!["v0".into(), "v1".into()],
                Region::Live,
                Some(CursorTarget {
                    rows_up: 0,
                    column: 2,
                }),
            )?;
            let changed = frame_spec(
                size,
                vec![],
                vec!["v0".into(), "v2".into()],
                Region::Live,
                Some(CursorTarget {
                    rows_up: 0,
                    column: 3,
                }),
            )?;
            steps.push(update_step(
                "cursor-bearing-frame",
                &first,
                &blank,
                ShellLocation::Absent,
            ));
            steps.push(update_step(
                "in-place-row-update",
                &changed,
                &first,
                ShellLocation::Absent,
            ));
        }
        ScenarioKind::ReplayComplete => {
            let canonical = frame_spec(size, (1..=6).collect(), live_ids(2), Region::Live, None)?;
            let appended = frame_spec(size, (1..=7).collect(), live_ids(2), Region::Live, None)?;
            steps.push(update_step(
                "canonical-before-replay",
                &canonical,
                &blank,
                ShellLocation::Absent,
            ));
            steps.push(replay_step(
                "complete-replay",
                &canonical,
                &canonical,
                ReplayScope::Complete,
                ShellLocation::Absent,
            ));
            steps.push(update_step(
                "append-after-complete-replay",
                &appended,
                &canonical,
                ShellLocation::Absent,
            ));
        }
        ScenarioKind::ReplayBounded => {
            let canonical = frame_spec(size, (1..=9).collect(), live_ids(2), Region::Live, None)?;
            let bounded = frame_spec(size, vec![1, 7, 8, 9], live_ids(2), Region::Live, None)?;
            let appended = frame_spec(size, (1..=10).collect(), live_ids(2), Region::Live, None)?;
            steps.push(update_step(
                "canonical-before-replay",
                &canonical,
                &blank,
                ShellLocation::Absent,
            ));
            steps.push(replay_step(
                "bounded-replay",
                &bounded,
                &canonical,
                ReplayScope::Bounded,
                ShellLocation::Absent,
            ));
            let mut expected_after_append = appended.expected(ShellLocation::Absent);
            expected_after_append.cement = [1, 7, 8, 9, 10]
                .into_iter()
                .map(|id| format!("c{id:02}"))
                .collect();
            steps.push(update_step_with_expected(
                "append-after-bounded-replay",
                &appended,
                &canonical,
                expected_after_append,
            ));
        }
        ScenarioKind::WidthResize | ScenarioKind::HeightResize => {
            let cursor = Some(CursorTarget {
                rows_up: 0,
                column: 2,
            });
            let content = frame_spec(
                initial,
                (1..=12).collect(),
                live_ids(2),
                Region::Live,
                cursor,
            )?;
            let initial_contract = content.expected(ShellLocation::Absent);
            steps.push(StepSpec {
                label: "initial-frame",
                kind: ActionKind::Update,
                size: initial,
                action: Action::Update {
                    frame: content.frame.clone(),
                    previous: blank.frame.clone(),
                },
                expected: initial_contract,
            });
            let narrow = match kind {
                ScenarioKind::WidthResize => Size::new(32, 7),
                ScenarioKind::HeightResize => Size::new(40, 7),
                ScenarioKind::BatchAppend
                | ScenarioKind::Reconstruction
                | ScenarioKind::LiveGrowth
                | ScenarioKind::OverlayCoversShell
                | ScenarioKind::OverlayAppendLiftsShell
                | ScenarioKind::OverlayCloseEvictsShell
                | ScenarioKind::TwoRowPane
                | ScenarioKind::OneRowPane
                | ScenarioKind::CursorUpdate
                | ScenarioKind::ReplayComplete
                | ScenarioKind::ReplayBounded => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "non-resize scenario requested a narrowed resize geometry",
                    ));
                }
            };
            let narrowed = content.resized(narrow);
            steps.push(native_resize_step(
                "native-shrink",
                narrow,
                &content,
                ShellLocation::Absent,
            ));
            steps.push(replay_step(
                "caller-replay-after-shrink",
                &narrowed,
                &content,
                ReplayScope::Complete,
                ShellLocation::Absent,
            ));
            steps.push(native_resize_step(
                "native-grow",
                initial,
                &narrowed,
                ShellLocation::Absent,
            ));
            steps.push(replay_step(
                "caller-replay-after-grow",
                &content,
                &content,
                ReplayScope::Complete,
                ShellLocation::Absent,
            ));
        }
    }

    Ok(Scenario {
        kind,
        initial,
        floor,
        steps,
    })
}

fn csv(values: &[String]) -> String {
    if values.is_empty() {
        "-".into()
    } else {
        values.join(",")
    }
}

fn record_step(
    output: &mut impl Write,
    scenario: ScenarioKind,
    index: usize,
    step: &StepSpec,
    outcome: OutcomeRecord,
    bytes: &SharedBytes,
    offset: &mut usize,
) -> io::Result<()> {
    let all_bytes = bytes.0.borrow();
    let delta = all_bytes.get(*offset..).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "encoder byte offset exceeded output length",
        )
    })?;
    *offset = all_bytes.len();
    let hex = delta
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let (cursor_mode, cursor_x, cursor_value, cursor_anchor) = step.expected.cursor.fields();
    let emission = match &step.action {
        Action::Replay { canonical, .. } => {
            let state = complete_emission_state(canonical);
            format!("{},{}", state.emitted_cement, state.emitted_rows)
        }
        Action::Seed | Action::Update { .. } | Action::NativeResize => "-".into(),
    };
    let (resize_width, resize_height) = if matches!(&step.action, Action::NativeResize) {
        (step.size.width.to_string(), step.size.height.to_string())
    } else {
        ("-".into(), "-".into())
    };
    writeln!(
        output,
        "STEP\t{}\t{index}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{cursor_mode}\t{cursor_x}\t{cursor_value}\t{cursor_anchor}\t{}\t{emission}\t{resize_width}\t{resize_height}\t{hex}",
        scenario.name(),
        step.label,
        step.kind.label(),
        outcome.label(),
        step.size.width,
        step.size.height,
        csv(&step.expected.cement),
        csv(&step.expected.live),
        step.expected.shell.label(),
    )
}

fn run_scenario(output: &mut impl Write, scenario: Scenario) -> io::Result<()> {
    writeln!(
        output,
        "CASE\t{}\t{}\t{}\t{}\t{}",
        scenario.kind.name(),
        scenario.initial.width,
        scenario.initial.height,
        scenario.floor,
        scenario.kind.resize_envelope(),
    )?;

    let bytes = SharedBytes::default();
    let mut backend = CrosstermBackend::with_writer(bytes.clone());
    if scenario.floor > 0 {
        backend.write(&line(Region::Cement, "shell", None))?;
        backend.command(TerminalCommand::MoveTo {
            column: 0,
            row: scenario.floor,
        })?;
        backend.flush()?;
    }
    let mut driver =
        FrameDriver::with_viewport(backend, scenario.initial, Position::new(0, scenario.floor));
    let mut offset = 0;
    let seed = StepSpec {
        label: "seed",
        kind: ActionKind::Seed,
        size: scenario.initial,
        action: Action::Seed,
        expected: ExpectedState {
            cement: vec![],
            live: vec![],
            cursor: CursorContract::Absolute {
                x: 0,
                y: scenario.floor,
            },
            shell: if scenario.floor > 0 {
                ShellLocation::Screen
            } else {
                ShellLocation::Absent
            },
        },
    };
    record_step(
        output,
        scenario.kind,
        0,
        &seed,
        OutcomeRecord::Seeded,
        &bytes,
        &mut offset,
    )?;

    for (position, step) in scenario.steps.iter().enumerate() {
        let outcome = match &step.action {
            Action::Seed => OutcomeRecord::Seeded,
            Action::Update { frame, previous } => {
                OutcomeRecord::Frame(driver.render(frame, previous)?)
            }
            Action::Replay {
                frame,
                canonical,
                scope,
            } => {
                let emission = complete_emission_state(canonical);
                OutcomeRecord::Reflow(driver.render_reflow_with_emission(frame, emission, *scope)?)
            }
            Action::NativeResize => OutcomeRecord::NativeResize,
        };
        record_step(
            output,
            scenario.kind,
            position + 1,
            step,
            outcome,
            &bytes,
            &mut offset,
        )?;
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut output = io::BufWriter::new(io::stdout().lock());
    let scenarios = [
        ScenarioKind::BatchAppend,
        ScenarioKind::Reconstruction,
        ScenarioKind::LiveGrowth,
        ScenarioKind::OverlayCoversShell,
        ScenarioKind::OverlayAppendLiftsShell,
        ScenarioKind::OverlayCloseEvictsShell,
        ScenarioKind::TwoRowPane,
        ScenarioKind::OneRowPane,
        ScenarioKind::CursorUpdate,
        ScenarioKind::ReplayComplete,
        ScenarioKind::ReplayBounded,
        ScenarioKind::WidthResize,
        ScenarioKind::HeightResize,
    ];
    for kind in scenarios {
        run_scenario(&mut output, scenario(kind)?)?;
    }
    output.flush()?;
    Ok(())
}
