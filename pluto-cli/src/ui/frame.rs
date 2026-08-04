//! Pure frame compilation + stateful scrollback planning (UI_FRAMEWORK_PLAN.md,
//! Phase 9).
//!
//! The two concerns are split deliberately:
//!
//! ```text
//! Screen
//!   │
//!   ▼
//! FrameCompiler   pure, deterministic — the complete logical UI frame
//!   │
//!   ▼
//! RenderFrame     carries region/cement info + a relative cursor target
//!   │
//!   ▼
//! ScrollbackPlanner   stateful watermark — which cement rows emit once
//!   │
//!   ▼
//! ScrollbackPlan{ append, live_tail }   → a backend/diff renders it
//! ```
//!
//! Frame compilation carries no state, so it is independently characterizable.
//! The watermark (append-once cement) lives in exactly one explicit place,
//! `EmissionState`, and the planner can later be swapped for an alternate-screen
//! policy without touching the compiler.

use termimad::MadSkin;

use crate::theme::Theme;
use crate::ui::command::CommandRegistry;
use crate::ui::geometry::Size;
use crate::ui::model::Screen;
use crate::ui::render::{CursorTarget, Region, RenderFrame, RenderLine, ScrollbackPlan};
use crate::ui::view;

/// Turns a `Screen` + terminal `Size` into a complete, structured `RenderFrame`.
///
/// Rendering configuration (`MadSkin` for markdown, `Theme` for colors) is an
/// explicit owned dependency, never implicit/global, which keeps output
/// deterministic and testable.
pub struct FrameCompiler {
    skin: MadSkin,
    theme: Theme,
}

impl FrameCompiler {
    pub fn new(skin: MadSkin, theme: Theme) -> Self {
        Self { skin, theme }
    }

    /// Markdown styling context used by the shared normalization/layout step.
    pub fn skin(&self) -> &MadSkin {
        &self.skin
    }

    /// Current theme used by the shared normalization/layout step.
    pub fn theme(&self) -> &Theme {
        &self.theme
    }

    /// Swap the runtime theme (e.g. `UiEffect::SetTheme`) without rebuilding the
    /// markdown skin. Returns the old theme for callers that track it.
    pub fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
    }

    /// Lay out `screen` into a structured `RenderFrame`. Pure: the same inputs
    /// always yield the same frame; no watermark or cursor state is owned here.
    ///
    /// NOTE: framing currently reuses the (single) `view::layout` and carries
    /// its structured `RenderLine`s directly into the `RenderFrame`. The dual
    /// harness therefore proves new-terminal-pipeline equivalence on a shared
    /// layout, not layout independence — but the legacy `term::repaint` and the
    /// new `FrameCompiler` now consume the exact same structured lines, so
    /// there is no longer a diverging ANSI-strip in the compile step.
    #[cfg(test)]
    pub fn compile(&self, screen: &Screen, size: Size) -> RenderFrame {
        let registry = crate::ui::command::test_registry();
        self.compile_with_registry(screen, size, &registry)
    }

    pub fn compile_with_registry(
        &self,
        screen: &Screen,
        size: Size,
        registry: &CommandRegistry,
    ) -> RenderFrame {
        let Some(content_width) = crate::ui::geometry::inline_content_width(size.width) else {
            return RenderFrame {
                viewport: size,
                ..RenderFrame::default()
            };
        };
        let frame = view::layout_with_registry(
            screen,
            content_width,
            size.height,
            &self.skin,
            &self.theme,
            registry,
        );
        self.compile_layout(frame, size)
    }

    /// Convert an already-normalized layout into the new pipeline's frame.
    /// This is the production hot path: normalization performs layout once,
    /// and compilation only changes representation.
    pub fn compile_layout(&self, frame: view::Frame, size: Size) -> RenderFrame {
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
/// (`append`) vs. the redrawn live tail (`live_tail`). Stateful only in the
/// watermark; never inspects frame <-> frame diffs.
pub fn plan_scrollback(frame: &RenderFrame, state: &mut EmissionState) -> ScrollbackPlan {
    let mut plan = ScrollbackPlan::default();
    let mut current_id = None;
    let mut row_within_id = 0usize;
    let mut final_state = *state;
    for line in &frame.lines {
        match line.region {
            crate::ui::render::Region::Cement => {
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
            _ => plan.live_tail.push(line.clone()),
        }
    }
    *state = final_state;
    plan
}

/// Emission watermark representing the complete logical cement layout.
///
/// Resize replay may emit only a capped suffix, but the ordinary append path
/// must still regard every omitted older item as already reconciled.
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
    use super::{EmissionState, FrameCompiler, plan_scrollback};
    use termimad::MadSkin;

    use crate::theme::Theme;
    use crate::ui::geometry::Size;
    use crate::ui::model::{CementedItem, LiveContent, Screen};
    use crate::ui::render::Region;

    fn compiler() -> FrameCompiler {
        FrameCompiler::new(MadSkin::default(), Theme::dark())
    }

    /// A screen with two cemented items and some typed input.
    fn screen() -> Screen {
        let mut screen = Screen::new();
        screen.cemented.push(CementedItem {
            id: 1,
            content: LiveContent::Echo("hello".to_string()),
        });
        screen.cemented.push(CementedItem {
            id: 2,
            content: LiveContent::Echo("world".to_string()),
        });
        screen.input = "hi".to_string();
        screen
    }

    #[test]
    fn compiler_preserves_regions_and_cement_ids() {
        let frame = compiler().compile(&screen(), Size::new(80, 24));
        // Both cemented echoes survive with their ids, tagged Cement.
        let cement: Vec<(u64, String)> = frame
            .lines
            .iter()
            .filter(|l| l.region == Region::Cement)
            .map(|l| (l.cement_id.unwrap_or(0), l.spans[0].text().to_string()))
            .collect();
        assert_eq!(cement.len(), 3);
        assert!(cement.iter().any(|(id, t)| *id == 1 && t.contains("hello")));
        assert!(cement.iter().any(|(id, t)| *id == 2 && t.contains("world")));
        // Input content is live, carries the typed text.
        assert!(
            frame
                .lines
                .iter()
                .any(|l| { l.region == Region::InputContent && l.spans[0].text().contains("hi") })
        );
    }

    #[test]
    fn compiler_derives_relative_cursor_target() {
        let frame = compiler().compile(&screen(), Size::new(80, 24));
        let caret = frame.cursor.expect("cursor should be present on input");
        // Column = prompt prefix + typed width; strictly positive and within view.
        assert!(caret.column > 0);
        assert!((caret.column as usize) < 80);
    }

    #[test]
    fn compiler_recompiles_identically_for_the_same_input() {
        let screen = screen();
        let a = compiler().compile(&screen, Size::new(80, 24));
        let b = compiler().compile(&screen, Size::new(80, 24));
        assert_eq!(a, b, "compile must be pure");
    }

    #[test]
    fn planner_emits_each_cement_once_then_idles() {
        let mut state = EmissionState::default();
        // First frame: both items new.
        let plan1 = plan_scrollback(
            &compiler().compile(&screen(), Size::new(80, 24)),
            &mut state,
        );
        assert_eq!(plan1.append.len(), 3, "all new cement appends once");
        assert_eq!(state.emitted_cement, 2, "watermark advances fully");
        assert!(!plan1.live_tail.is_empty(), "live tail always redrawn");

        // Same screen again: nothing new → nothing appends, but live_tail stays.
        let plan2 = plan_scrollback(
            &compiler().compile(&screen(), Size::new(80, 24)),
            &mut state,
        );
        assert!(
            plan2.append.is_empty(),
            "already-emitted cement must not re-append"
        );
        assert_ne!(plan2.live_tail.len(), 0);
    }

    #[test]
    fn planner_emits_separator_added_to_the_latest_cement_id_once() {
        let mut state = EmissionState::default();
        let mut screen = Screen::new();
        screen.cemented.push(CementedItem {
            id: 1,
            content: LiveContent::Markdown("answer".to_string()),
        });

        let first = compiler().compile(&screen, Size::new(80, 24));
        let plan1 = plan_scrollback(&first, &mut state);
        assert_eq!(
            plan1
                .append
                .iter()
                .map(|line| line.plain_text())
                .collect::<Vec<_>>(),
            vec!["answer"]
        );

        screen.cemented.push(CementedItem {
            id: 2,
            content: LiveContent::Echo("next prompt".to_string()),
        });
        let second = compiler().compile(&screen, Size::new(80, 24));
        let plan2 = plan_scrollback(&second, &mut state);
        assert_eq!(
            plan2
                .append
                .iter()
                .map(|line| (line.cement_id, line.plain_text()))
                .collect::<Vec<_>>(),
            vec![
                (Some(1), String::new()),
                (Some(2), "› next prompt".to_string())
            ]
        );

        let plan3 = plan_scrollback(&second, &mut state);
        assert!(plan3.append.is_empty());
    }

    #[test]
    fn planner_watermark_is_monotonic() {
        let mut state = EmissionState::default();
        let mut prev_id = 0u64;
        for i in 0..3u64 {
            let mut screen = Screen::new();
            screen.cemented.push(CementedItem {
                id: i,
                content: LiveContent::Echo(format!("echo{i}")),
            });
            plan_scrollback(&compiler().compile(&screen, Size::new(80, 24)), &mut state);
            assert!(
                state.emitted_cement >= prev_id,
                "watermark must never regress"
            );
            assert_eq!(state.emitted_cement, i);
            prev_id = state.emitted_cement;
        }
    }
}
