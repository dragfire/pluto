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

/// Metadata needed when an application sends a partial transcript frame.
///
/// Incremental transcript layout may append rows to a previously emitted
/// cement id without formatting that block again. The offset lets the planner
/// number those rows after the block's emitted rows. The canonical total keeps
/// overlay coverage anchored when the partial frame omits settled history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartialHistory {
    pub canonical_rows: usize,
    pub first_id_prefix: Option<CementPrefix>,
}

/// Rows already emitted for the first cement id in a partial frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CementPrefix {
    pub id: u64,
    pub rows: usize,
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
    plan_scrollback_with_partial(frame, state, None)
}

/// Whether the prefix in `partial` is compatible with `state`.
///
/// The planner honours a continuation prefix only when its row count equals the
/// emitted watermark. Numbering the continuing rows from any other offset
/// either re-emits rows scrollback already holds or drops the rows this frame
/// is the only chance to write — and neither is recoverable, because
/// scrollback is append-only. A prefix for an older id is already covered by
/// the later watermark. The frame driver separately verifies that a supplied
/// prefix names the first cement row in the frame. A caller that gets `false`
/// must render a canonical frame rather than append from this metadata; that is
/// what `FrameDriver::render_with_intent_and_prefix` refuses on.
#[must_use]
pub fn partial_prefix_matches_watermark(state: EmissionState, partial: PartialHistory) -> bool {
    partial.first_id_prefix.is_none_or(|prefix| {
        prefix.id < state.emitted_cement
            || (prefix.id == state.emitted_cement && prefix.rows == state.emitted_rows)
    })
}

/// Whether a supplied prefix describes the first cement id carried by a frame.
pub(crate) fn partial_prefix_matches_first_cement(
    frame: &RenderFrame,
    partial: PartialHistory,
) -> bool {
    let Some(prefix) = partial.first_id_prefix else {
        return true;
    };
    frame
        .lines
        .iter()
        .find(|line| line.region == Region::Cement)
        .is_some_and(|line| line.cement_id.unwrap_or_default() == prefix.id)
}

/// Plan a partial cement frame whose first id may continue rows already
/// emitted in `state`.
///
/// `partial` must satisfy [`partial_prefix_matches_watermark`]. A prefix that
/// does not is ignored rather than honoured, which keeps its rows out of
/// scrollback; the driver refuses the frame so the caller can render it whole.
#[must_use]
pub(crate) fn plan_scrollback_with_partial(
    frame: &RenderFrame,
    state: EmissionState,
    partial: Option<PartialHistory>,
) -> ScrollbackPlan {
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
                    let first_cement_id = current_id.is_none();
                    current_id = Some(id);
                    // Only an exact match continues the block. A prefix that
                    // reaches here mismatched would be numbered from the wrong
                    // offset, so it is dropped instead — see
                    // `partial_prefix_matches_watermark` for why the caller is
                    // the layer that has to notice.
                    let continuation =
                        partial
                            .and_then(|partial| partial.first_id_prefix)
                            .filter(|prefix| {
                                first_cement_id
                                    && prefix.id == id
                                    && id == state.emitted_cement
                                    && prefix.rows == state.emitted_rows
                            });
                    row_within_id = continuation.map_or(0, |prefix| prefix.rows);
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

#[cfg(test)]
mod tests {
    use super::{
        CementPrefix, EmissionState, PartialHistory, partial_prefix_matches_watermark,
        plan_scrollback_with_partial,
    };
    use crate::geometry::Size;
    use crate::render::{Region, RenderFrame, RenderLine};

    fn cement(id: u64, text: &str) -> RenderLine {
        let mut line = RenderLine::new(Region::Cement, text);
        line.cement_id = Some(id);
        line
    }

    fn partial(lines: Vec<RenderLine>) -> RenderFrame {
        RenderFrame {
            lines,
            cursor: None,
            viewport: Size::new(80, 24),
        }
    }

    #[test]
    fn partial_prefix_appends_one_separator_then_starts_next_id_at_zero() {
        let state = EmissionState {
            emitted_cement: 7,
            emitted_rows: 3,
        };
        let separator = partial(vec![cement(7, "")]);
        let separator_plan = plan_scrollback_with_partial(
            &separator,
            state,
            Some(PartialHistory {
                canonical_rows: 4,
                first_id_prefix: Some(CementPrefix { id: 7, rows: 3 }),
            }),
        );
        assert_eq!(separator_plan.append, separator.lines);
        assert_eq!(
            separator_plan.next_emission,
            EmissionState {
                emitted_cement: 7,
                emitted_rows: 4,
            }
        );

        let next_block = partial(vec![cement(7, ""), cement(8, "new block")]);
        let next_plan = plan_scrollback_with_partial(
            &next_block,
            separator_plan.next_emission,
            Some(PartialHistory {
                canonical_rows: 5,
                first_id_prefix: Some(CementPrefix { id: 7, rows: 3 }),
            }),
        );
        assert_eq!(next_plan.append, vec![cement(8, "new block")]);
        assert_eq!(
            next_plan.next_emission,
            EmissionState {
                emitted_cement: 8,
                emitted_rows: 1,
            }
        );
    }

    #[test]
    fn mismatched_prefix_neither_emits_nor_advances_the_watermark() {
        // The planner cannot place these rows: the block they continue is not
        // where the prefix says it is, and scrollback is append-only, so
        // emitting them would put a row in history twice. It leaves them out.
        // That is a row the terminal never sees, which is why the mismatch is a
        // refusal for the *caller* and not something to absorb here.
        let frame = partial(vec![cement(7, "new row")]);
        let state = EmissionState {
            emitted_cement: 7,
            emitted_rows: 3,
        };
        for rows in [0, 1, 2, 4, usize::MAX] {
            let partial_history = PartialHistory {
                canonical_rows: 4,
                first_id_prefix: Some(CementPrefix { id: 7, rows }),
            };
            assert!(
                !partial_prefix_matches_watermark(state, partial_history),
                "prefix of {rows} rows was accepted against a watermark of 3"
            );
            let plan = plan_scrollback_with_partial(&frame, state, Some(partial_history));
            assert!(
                plan.append.is_empty(),
                "prefix of {rows} rows emitted a row"
            );
            assert_eq!(plan.next_emission, state);
        }
    }

    #[test]
    fn the_exact_prefix_and_an_absent_one_both_match_the_watermark() {
        let state = EmissionState {
            emitted_cement: 7,
            emitted_rows: 3,
        };
        assert!(partial_prefix_matches_watermark(
            state,
            PartialHistory {
                canonical_rows: 4,
                first_id_prefix: Some(CementPrefix { id: 7, rows: 3 }),
            }
        ));
        assert!(partial_prefix_matches_watermark(
            state,
            PartialHistory {
                canonical_rows: 4,
                first_id_prefix: None,
            }
        ));
        // A prefix for a block that is not the watermark's is not used by the
        // planner, so it cannot misnumber anything.
        assert!(partial_prefix_matches_watermark(
            state,
            PartialHistory {
                canonical_rows: 4,
                first_id_prefix: Some(CementPrefix { id: 6, rows: 99 }),
            }
        ));
    }
}
