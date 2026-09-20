//! Pure frame compilation and stateful scrollback planning.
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
//! plan_scrollback      stateful watermark — which cement rows emit once
//!   │
//!   ▼
//! ScrollbackPlan{ append, live_tail }   → a backend/diff renders it
//! ```
//!
//! Frame compilation carries no state, so it is independently characterizable.
//! The watermark (append-once cement) lives in exactly one explicit place,
//! `EmissionState`, and the planner can later be swapped for an alternate-screen
//! policy without touching the compiler.

use crate::ui::command::CommandRegistry;
use crate::ui::screen::Screen;
use crate::ui::view;
use pluto_tui::frame::FrameCompiler;
use pluto_tui::geometry::{Size, inline_content_width};
use pluto_tui::render::RenderFrame;

/// Screen-aware compilation. `pluto-tui` owns the pure `compile_layout`; the
/// normalize step is app-shaped (it reads `Screen` and the command registry),
/// so it stays here rather than dragging `Screen` across the crate boundary.
pub trait ScreenCompile {
    #[cfg(test)]
    fn compile(&self, screen: &Screen, size: Size) -> RenderFrame;
    fn compile_with_registry(
        &self,
        screen: &Screen,
        registry: &CommandRegistry,
        size: Size,
    ) -> RenderFrame;
}

impl ScreenCompile for FrameCompiler {
    #[cfg(test)]
    fn compile(&self, screen: &Screen, size: Size) -> RenderFrame {
        use crate::ui::command::test_registry;

        let registry = test_registry();
        self.compile_with_registry(screen, &registry, size)
    }

    fn compile_with_registry(
        &self,
        screen: &Screen,
        registry: &CommandRegistry,
        size: Size,
    ) -> RenderFrame {
        let Some(content_width) = inline_content_width(size.width) else {
            return RenderFrame {
                viewport: size,
                ..RenderFrame::default()
            };
        };
        let frame =
            view::layout_with_registry(screen, content_width, size.height, self.theme(), registry);
        self.compile_layout(frame, size)
    }
}

#[cfg(test)]
mod tests {
    use super::ScreenCompile;
    use pluto_tui::frame::{EmissionState, FrameCompiler, plan_scrollback};

    use crate::ui::screen::Screen;
    use crate::ui::screen::test_api::ScreenTestExt;
    use crate::ui::transcript::{CementedItem, LiveContent};
    use pluto_tui::geometry::Size;
    use pluto_tui::render::Region;
    use pluto_tui::theme::Theme;

    fn compiler() -> FrameCompiler {
        FrameCompiler::new(Theme::dark())
    }

    /// A screen with two cemented items and some typed input.
    fn screen() -> Screen {
        let mut screen = Screen::new();
        screen
            .transcript_mut()
            .push_cemented_for_test(CementedItem::new(1, LiveContent::Echo("hello".to_string())));
        screen
            .transcript_mut()
            .push_cemented_for_test(CementedItem::new(2, LiveContent::Echo("world".to_string())));
        screen.set_input("hi".to_string());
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
            // Every span, not just the first: an echo row leads with its own
            // marker span, so the words live past it.
            .map(|l| {
                (
                    l.cement_id.unwrap_or(0),
                    l.spans.iter().map(|span| span.text()).collect::<String>(),
                )
            })
            .collect();
        assert_eq!(cement.len(), 3);
        assert!(cement.iter().any(|(id, t)| *id == 1 && t.contains("hello")));
        assert!(cement.iter().any(|(id, t)| *id == 2 && t.contains("world")));
        // Input content is live, carries the typed text.
        assert!(
            frame
                .lines
                .iter()
                // The composer row is several spans now — muted border, typed
                // text — so the assertion reads the whole row.
                .any(|l| { l.region == Region::InputContent && l.plain_text().contains("hi") })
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
        let plan1 = plan_scrollback(&compiler().compile(&screen(), Size::new(80, 24)), state);
        state = plan1.next_emission;
        assert_eq!(plan1.append.len(), 3, "all new cement appends once");
        assert_eq!(state.emitted_cement, 2, "watermark advances fully");
        assert!(!plan1.live_tail.is_empty(), "live tail always redrawn");

        // Same screen again: nothing new → nothing appends, but live_tail stays.
        let plan2 = plan_scrollback(&compiler().compile(&screen(), Size::new(80, 24)), state);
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
        screen
            .transcript_mut()
            .push_cemented_for_test(CementedItem::new(
                1,
                LiveContent::Markdown("answer".to_string()),
            ));

        let first = compiler().compile(&screen, Size::new(80, 24));
        let plan1 = plan_scrollback(&first, state);
        state = plan1.next_emission;
        assert_eq!(
            plan1
                .append
                .iter()
                .map(|line| line.plain_text())
                .collect::<Vec<_>>(),
            vec!["answer"]
        );

        screen
            .transcript_mut()
            .push_cemented_for_test(CementedItem::new(
                2,
                LiveContent::Echo("next prompt".to_string()),
            ));
        let second = compiler().compile(&screen, Size::new(80, 24));
        let plan2 = plan_scrollback(&second, state);
        state = plan2.next_emission;
        assert_eq!(
            plan2
                .append
                .iter()
                .map(|line| (line.cement_id, line.plain_text()))
                .collect::<Vec<_>>(),
            vec![
                (Some(1), String::new()),
                (Some(2), "❯ next prompt".to_string())
            ]
        );

        let plan3 = plan_scrollback(&second, state);
        assert!(plan3.append.is_empty());
    }

    #[test]
    fn planner_watermark_is_monotonic() {
        let mut state = EmissionState::default();
        let mut prev_id = 0u64;
        for i in 0..3u64 {
            let mut screen = Screen::new();
            screen
                .transcript_mut()
                .push_cemented_for_test(CementedItem::new(
                    i,
                    LiveContent::Echo(format!("echo{i}")),
                ));
            state = plan_scrollback(&compiler().compile(&screen, Size::new(80, 24)), state)
                .next_emission;
            assert!(
                state.emitted_cement >= prev_id,
                "watermark must never regress"
            );
            assert_eq!(state.emitted_cement, i);
            prev_id = state.emitted_cement;
        }
    }
}
