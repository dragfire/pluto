//! Stateful scrollback planning for compiled terminal frames.

use crate::geometry::Size;
use crate::render::{CursorTarget, Region, RenderFrame, RenderLine, ScrollbackPlan};
use crate::theme::Theme;

/// The layout produced by an application-facing compositor and consumed by
/// the pure frame compiler.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Frame {
    pub lines: Vec<RenderLine>,
    pub cement_live: bool,
    pub live_height: usize,
    pub caret: Option<Caret>,
}

/// Terminal cursor position for the input caret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caret {
    pub rows_up: u16,
    pub col: u16,
}

/// Converts an already-normalized application layout into a render frame.
#[derive(Debug)]
pub struct FrameCompiler {
    theme: Theme,
}

impl FrameCompiler {
    pub fn new(theme: Theme) -> Self {
        Self { theme }
    }

    /// Current theme used by the application compositor.
    pub fn theme(&self) -> &Theme {
        &self.theme
    }

    /// Swap the runtime theme (e.g. `UiEffect::SetTheme`).
    pub fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
    }

    /// Convert an already-normalized layout into the structured render frame.
    pub fn compile_layout(&self, frame: Frame, size: Size) -> RenderFrame {
        let lines = frame.lines;
        let cursor = frame.caret.map(|caret| CursorTarget {
            rows_up: caret.rows_up,
            column: caret.col,
        });
        RenderFrame {
            lines,
            cursor,
            viewport: size,
        }
    }
}

/// Watermark tracking which cement rows have been emitted into scrollback.
/// The row count is required because layout may append a separator to the
/// current cement id after that block's content rows were already emitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EmissionState {
    pub emitted_cement: u64,
    pub emitted_rows: usize,
}

/// Splits a compiled frame into rows that are appended once into scrollback
/// (`append`) vs. the redrawn live tail (`live_tail`). A pure function of the
/// frame and `state`; never inspects frame-to-frame diffs.
///
/// The advanced watermark is returned in `ScrollbackPlan::next_emission` rather
/// than written back through `state`, so planning cannot move the watermark on
/// its own — a caller that plans and then discards the result leaves nothing
/// behind, and a caller that emits `append` has the advance in hand.
#[must_use]
pub fn plan_scrollback(frame: &RenderFrame, state: EmissionState) -> ScrollbackPlan {
    let state = &state;
    let mut plan = ScrollbackPlan::default();
    let mut current_id = None;
    let mut row_within_id = 0usize;
    let mut final_state = *state;
    for line in &frame.lines {
        match line.region {
            Region::Cement => {
                let id = line.cement_id.unwrap_or(0);
                if current_id != Some(id) {
                    current_id = Some(id);
                    row_within_id = 0;
                }
                if id > state.emitted_cement
                    || (id == state.emitted_cement && row_within_id >= state.emitted_rows)
                {
                    plan.append.push(line.clone());
                }
                row_within_id += 1;
                if id > final_state.emitted_cement {
                    final_state = EmissionState {
                        emitted_cement: id,
                        emitted_rows: row_within_id,
                    };
                } else if id == final_state.emitted_cement {
                    final_state.emitted_rows = final_state.emitted_rows.max(row_within_id);
                }
            }
            Region::Live
            | Region::Palette
            | Region::StateBand
            | Region::InputChrome
            | Region::InputContent
            | Region::Status => plan.live_tail.push(line.clone()),
        }
    }
    plan.next_emission = final_state;
    plan
}

/// Emission watermark representing the complete logical cement layout.
pub fn complete_emission_state(frame: &RenderFrame) -> EmissionState {
    complete_emission_for_lines(&frame.lines)
}

pub fn complete_emission_for_lines(lines: &[RenderLine]) -> EmissionState {
    let mut state = EmissionState::default();
    let mut current_id = None;
    let mut rows_for_id = 0usize;
    for line in lines.iter().filter(|line| line.region == Region::Cement) {
        let id = line.cement_id.unwrap_or_default();
        if current_id != Some(id) {
            current_id = Some(id);
            rows_for_id = 0;
        }
        rows_for_id += 1;
        if id >= state.emitted_cement {
            state = EmissionState {
                emitted_cement: id,
                emitted_rows: rows_for_id,
            };
        }
    }
    state
}
