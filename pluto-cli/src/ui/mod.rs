/// The mark introducing the person's prompt: in the composer, in a queued
/// steer, and on the cemented echo.
///
/// One constant rather than a literal at each site — the composer computes its
/// caret column from this mark's width, so a site that disagreed about the
/// glyph would put the caret in the wrong column rather than merely look odd.
///
/// U+276F is East Asian *Ambiguous*, so a terminal configured to render
/// ambiguous width as 2 will disagree with `unicode-width`. That was already
/// true of the U+203A it replaces; it is not a new exposure.
pub(crate) const PROMPT_MARKER: &str = "\u{276F}";

pub mod agent_picker;
pub mod bench;
pub mod command;
pub mod components;
pub mod contract;
pub mod filter_list;
pub mod frame;
mod header_tips;
pub mod modal;
pub mod model_picker;
pub mod overlay;
pub mod permissions_picker;
pub mod plan;
pub mod profile;
pub mod provider_setup;
pub mod screen;
pub mod session_picker;
pub mod state;
#[cfg(test)]
pub mod test_utils;
pub mod toolview;
pub mod view;

/// Generative sweep over the repaint pipeline.
///
/// These are the properties `regression_seeds` cannot express: each named seed
/// there guards one failure that was already found, while this searches the
/// (step sequence × width × height × layout) space that produced them. The
/// sweep was lost in "remove legacy UI pipeline" because it was written against
/// the deleted `Renderer::with_sink`; the invariants themselves were never
/// legacy, and three of them each corresponded to a bug that shipped afterwards
/// (an over-tall live block duplicating its body into scrollback, a stuck
/// watermark re-emitting the session header, and unbounded headline width).
///
/// Any failure found here gets distilled into a named `regression_seeds` test,
/// per the rule in `AGENTS.md` — the seed documents *what* it guards, this
/// documents *how* it was found.
#[cfg(test)]
mod repaint_invariants {
    use proptest::prelude::*;
    use unicode_width::UnicodeWidthStr;

    use crate::ui::screen::{ActivityDetail, Screen, UiLayout};
    use crate::ui::test_utils::{Fixture, apply, norm, step_strategy};
    use crate::ui::view;
    use pluto_tui::driver::FrameDriver;
    use pluto_tui::frame::{EmissionState, FrameCompiler, plan_scrollback};
    use pluto_tui::geometry::{Size, inline_content_width};
    use pluto_tui::render::{Region, RenderFrame};
    use pluto_tui::term::VirtualTerminal;
    use pluto_tui::theme::Theme;

    proptest! {
        #[test]
        fn repaint_preserves_scrollback_watermark_width_and_live_fidelity(
            steps in proptest::collection::vec(step_strategy(), 1..40),
            width in 10u16..120u16,
            height in 4u16..40u16,
            layout in prop_oneof![Just(UiLayout::Transcript), Just(UiLayout::Zen)],
            // The rail only exists in compact, so a sweep fixed to the default
            // (verbose) could never reach the rail invariant below.
            detail in prop_oneof![
                Just(ActivityDetail::Compact),
                Just(ActivityDetail::Verbose),
            ],
        ) {
            let size = Size::new(width, height);
            let content_width =
                inline_content_width(width).expect("width strategy starts at 10");
            let mut screen = Screen::new();
            screen.layout = layout;
            screen.activity_detail = detail;
            let compiler = FrameCompiler::new(Theme::dark());
            let mut driver = FrameDriver::new(VirtualTerminal::new(width, height));

            // Mirror of the driver's watermark. `plan_scrollback` is the
            // planner under test, so tracking our own copy asserts the
            // invariant where it lives rather than reaching into the driver.
            let mut watermark = EmissionState::default();
            let mut previous = RenderFrame::default();
            let mut previous_scrollback: Vec<String> = Vec::new();
            let mut fixture = Fixture::default();
            // Every cement row the model has ever declared. Scrollback is
            // permanent, so a row that reaches it must have been cement in the
            // frame that emitted it; live rows are redrawn, never durable.
            let mut declared_cement: std::collections::HashSet<String> =
                std::collections::HashSet::new();

            for (seq, step) in steps.iter().enumerate() {
                apply(&mut screen, step, seq, &mut fixture);
                let frame = compiler.compile_layout(
                    view::normalize(&mut screen, compiler.theme(), content_width, height),
                    size,
                );

                // (7) A call id occupies at most one rail row, across cemented
                // receipts and the live rail together. Cement is never revised,
                // so a call cemented mid-flight whose result then lands in a
                // fresh rail renders twice — once frozen at `•`, once at `✓`.
                // Three of these in one turn is what shipped.
                let mut rows_by_id: std::collections::HashMap<String, usize> =
                    std::collections::HashMap::new();
                for (id, _) in screen.rail_rows() {
                    *rows_by_id.entry(id).or_default() += 1;
                }
                if let Some((id, count)) = rows_by_id.iter().find(|&(_, count)| *count > 1) {
                    prop_assert!(
                        false,
                        "call {id:?} occupies {count} rail rows after {step:?}: {:?}",
                        screen.rail_rows()
                    );
                }

                let before = watermark;
                let _ = plan_scrollback(&frame, &mut watermark);
                // (2) The append-once watermark never rewinds. A decrease
                // means a cement block is eligible for a second emission.
                prop_assert!(
                    watermark.emitted_cement >= before.emitted_cement,
                    "watermark rewound: {} -> {}",
                    before.emitted_cement,
                    watermark.emitted_cement
                );

                // (3) The final terminal column stays free: writing it puts
                // xterm-compatible terminals into wrap-pending state, where a
                // later resize reflows volatile rows into native scrollback.
                for line in &frame.lines {
                    let rendered = line.plain_text();
                    let rendered_width = UnicodeWidthStr::width(rendered.as_str());
                    prop_assert!(
                        rendered_width < width as usize,
                        "frame line reached the wrap-pending column: \
                         width={width} line_width={rendered_width} content={rendered:?}"
                    );
                }

                for line in frame.lines.iter().filter(|l| l.region == Region::Cement) {
                    declared_cement.insert(norm(&line.plain_text()));
                }

                driver.render(&frame, &previous).expect("virtual terminal render");

                // (6) Only cement reaches scrollback. A live row that scrolls
                // into native history can never be reclaimed by the next
                // frame's rewind, so the block is repainted below its own
                // leaked rows — this is what `7c2249e` fixed, and the reason
                // an over-tall live block must route to the clipping path.
                for row in driver.backend().scrollback_lines() {
                    let row = norm(&row);
                    if row.is_empty() {
                        continue;
                    }
                    prop_assert!(
                        declared_cement.contains(&row),
                        "non-cement row leaked into scrollback after {step:?}: {row:?}"
                    );
                }

                // (1) Scrollback is append-only: rows already emitted are
                // never modified, removed, or re-ordered.
                let scrollback = driver.backend().scrollback_lines();
                prop_assert!(
                    scrollback.starts_with(previous_scrollback.as_slice()),
                    "scrollback mutated after {step:?}:\n prev={previous_scrollback:?}\n cur={scrollback:?}"
                );
                previous_scrollback = scrollback;

                for row in driver.backend().visible_lines() {
                    let row_width = UnicodeWidthStr::width(row.trim_end());
                    prop_assert!(
                        row_width <= width as usize,
                        "visible row wider than the terminal: {row:?}"
                    );
                }

                // (5) Live-region fidelity: every non-cement line is on screen,
                // in order. Only checkable when the live block fits — a block
                // taller than the viewport is legitimately clipped, which is
                // the behavior `render_explicit` exists to provide.
                if frame.lines.iter().filter(|l| l.region != Region::Cement).count()
                    <= height as usize
                {
                    let visible = driver
                        .backend()
                        .visible_lines()
                        .iter()
                        .map(|row| norm(row))
                        .collect::<Vec<_>>();
                    let mut cursor = visible.iter();
                    for line in frame.lines.iter().filter(|l| l.region != Region::Cement) {
                        let expected = norm(&line.plain_text());
                        if expected.is_empty() {
                            continue;
                        }
                        prop_assert!(
                            cursor.by_ref().any(|row| row == &expected),
                            "live line missing from the terminal after {step:?}: \
                             {expected:?} not found in order within {visible:?}"
                        );
                    }
                }

                previous = frame;
            }
        }
    }
}

#[cfg(test)]
mod regression_seeds {
    use std::cell::RefCell;
    use std::io::Write;
    use std::rc::Rc;

    use crate::ui::command::test_registry;
    use crate::ui::frame::ScreenCompile;
    use crate::ui::screen::Screen;
    use crate::ui::test_utils::norm;
    use crate::ui::view;
    use pluto_engine::agent::{AgentEvent, ApprovalCall, ToolBatchCall, ToolStatus};
    use pluto_engine::tools::ApprovalReason;
    use pluto_tui::backend::CrosstermBackend;
    use pluto_tui::driver::FrameDriver;
    use pluto_tui::frame::FrameCompiler;
    use pluto_tui::geometry::{Size, inline_content_width};
    use pluto_tui::render::{RenderFrame, RenderIntent};
    use pluto_tui::term::{TermOp, VirtualTerminal};
    use pluto_tui::theme::Theme;

    /// Found by rendering the approval prompt at widths no test had used: the
    /// heading, the action rows, and the hint line were all pushed unbounded,
    /// while the command and reason lines beside them were wrapped.
    ///
    /// The hint line is 41 columns at five actions, so **every pane narrower
    /// than 42** wrote the terminal's final column — the wrap-pending state a
    /// later resize turns into volatile rows reflowed into native scrollback,
    /// which is the failure `7c2249e` and `51b87bf` were about. The repaint
    /// sweep asserts this property, but its step strategy never opens an
    /// approval, so the palette was outside everything that checked it.
    ///
    /// Guards the widths, not the strings: the action labels will change again.
    #[test]
    fn the_approval_palette_fits_every_narrow_pane() {
        use unicode_width::UnicodeWidthStr;
        use pluto_tui::geometry::inline_content_width;

        let call = |id: &str| pluto_engine::agent::ApprovalCall {
            id: id.to_string(),
            name: "bash".to_string(),
            args: r#"{"command":"cargo test --workspace","cwd":"/tmp/a/very/long/path"}"#
                .to_string(),
            reason: pluto_engine::tools::ApprovalReason::ExplicitHostRequest,
        };

        // Both batch shapes: the heading is the one row whose width depends on
        // the call count, and the plural "Run these commands?" is two columns
        // wider than the singular. A seed built from one call renders only the
        // shorter of the two and lets an unbounded heading through.
        for calls in [vec![call("c1")], vec![call("c1"), call("c2")]] {
            let mut screen = Screen::new();
            screen.on_event(AgentEvent::ApprovalRequested {
                request_id: "seed-narrow".to_string(),
                calls,
            });

            // Every selection, because the marker moves between rows of
            // different lengths and only the selected row carries it.
            for _ in 0..crate::ui::screen::ApprovalAction::COUNT {
                for terminal_width in 20u16..=80 {
                    let content_width =
                        inline_content_width(terminal_width).expect("at least 20 wide");
                    let frame = view::layout(&screen, content_width, 24, &Theme::dark());
                    for line in &frame.lines {
                        let text = line.plain_text();
                        assert!(
                            UnicodeWidthStr::width(text.as_str()) < terminal_width as usize,
                            "terminal width {terminal_width}: {text:?} \
                             reached the wrap-pending column"
                        );
                    }
                }
                screen.move_approval(1);
            }
        }
    }

    /// Found through the approval golden when `AllowWorkspace` was added: the
    /// action rows were rendered from the enum, but the hint line beneath them
    /// spelled the selectable digits out as a literal `1/2/3/4`. Five rows were
    /// on screen and the hint still offered four, and nothing failed to
    /// compile.
    ///
    /// Guards the agreement, not the string: the digits must cover exactly the
    /// rows on offer, whatever that count becomes next.
    #[test]
    fn the_approval_hint_offers_a_digit_for_every_action_row() {
        use crate::ui::screen::ApprovalAction;

        let mut screen = Screen::new();
        screen.on_event(AgentEvent::ApprovalRequested {
            request_id: "seed".to_string(),
            calls: vec![pluto_engine::agent::ApprovalCall {
                id: "call-1".to_string(),
                name: "bash".to_string(),
                args: r#"{"command":"ls"}"#.to_string(),
                reason: pluto_engine::tools::ApprovalReason::ExplicitHostRequest,
            }],
        });

        let frame = view::layout(&screen, 80, 24, &Theme::dark());
        let rows = frame
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>();
        let hint = rows
            .iter()
            .find(|line| line.contains("choose"))
            .expect("the approval prompt shows a hint line");

        for number in 1..=ApprovalAction::COUNT {
            assert!(
                hint.contains(&number.to_string()),
                "hint {hint:?} offers no digit for action row {number}"
            );
        }
        assert!(
            !hint.contains(&(ApprovalAction::COUNT + 1).to_string()),
            "hint {hint:?} offers a digit past the last action row"
        );
        for action in ApprovalAction::ALL {
            assert!(
                rows.iter().any(|line| line.contains(action.label())),
                "no row rendered for {action:?}"
            );
        }
    }

    /// Manual repro: Escape used to replace a partial response with the
    /// cancelling spinner, then normal completion removed the spinner without
    /// leaving any evidence that the turn was interrupted.
    #[test]
    fn cancellation_preserves_streamed_body_and_marks_the_turn_interrupted() {
        let mut screen = Screen::new();
        screen.input = "explain the change".into();
        screen.submit_input();
        screen.on_reasoning_chunk("I inspected the reducer. ".into());
        screen.on_text_chunk("The partial answer remains visible.".into());

        screen.begin_cancel();
        screen.on_event(pluto_engine::agent::AgentEvent::PromptTurnCancelled);

        let frame = view::layout(&screen, 80, 24, &Theme::dark());
        let rendered = frame
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            rendered.contains("I inspected the reducer."),
            "interrupted reasoning disappeared: {rendered:?}"
        );
        assert!(
            rendered.contains("The partial answer remains visible."),
            "interrupted response disappeared: {rendered:?}"
        );
        assert!(
            rendered.contains("Interrupted"),
            "the transcript does not explain why the turn ended: {rendered:?}"
        );
        assert!(
            rendered.contains("│ ❯"),
            "cancellation did not restore the composer: {rendered:?}"
        );
        assert!(!screen.is_busy());
    }

    /// Manual repro: on a short terminal a long turn rendered the same tool
    /// call two and three times. The rail was cemented while its calls were
    /// still in flight — by Escape, or repeatedly by the live-overflow
    /// transition — and cement is never revised, so each arriving result was
    /// re-pushed into a fresh rail beneath the frozen `•` row it belonged to.
    ///
    /// The seed asserts on the rendered frame rather than on model state: what
    /// the user reported is a row appearing twice on screen.
    #[test]
    fn a_cancelled_turn_renders_each_tool_call_once() {
        let mut screen = Screen::new();
        screen.activity_detail = crate::ui::screen::ActivityDetail::Compact;
        screen.input = "read both call sites".into();
        screen.submit_input();
        screen.on_event(AgentEvent::ToolStarted {
            id: "t-1".into(),
            name: "read_file".into(),
            args: r#"{"path":"fsm.rs"}"#.into(),
        });

        screen.begin_cancel();
        screen.on_event(AgentEvent::ToolResult {
            id: "t-1".into(),
            name: "read_file".into(),
            output: "ok".into(),
            status: ToolStatus::Ok,
        });
        screen.on_event(AgentEvent::PromptTurnCancelled);

        let frame = view::layout(&screen, 80, 24, &Theme::dark());
        let occurrences = frame
            .lines
            .iter()
            .map(|line| line.plain_text())
            .filter(|line| line.contains("fsm.rs"))
            .count();
        assert_eq!(
            occurrences,
            1,
            "the call rendered {occurrences} times: {:?}",
            frame
                .lines
                .iter()
                .map(|line| line.plain_text())
                .collect::<Vec<_>>()
        );
    }

    /// A long approval palette can exceed the terminal height. Its command is
    /// multiline, so every source newline must become a logical row; otherwise
    /// the terminal advances farther than the frame believes and the collapse
    /// leaves stale rows that look like earlier activity rails.
    #[test]
    fn multiline_approval_collapse_does_not_duplicate_growing_activity_rail() {
        let size = Size::new(100, 24);
        let compiler = FrameCompiler::new(Theme::dark());
        let mut screen = Screen::new();
        screen.activity_detail = crate::ui::screen::ActivityDetail::Compact;

        let long_command = r#"for url in \
  "https://raw.githubusercontent.com/anomalyco/opencode/main/packages/opencode/src/permission/index.ts" \
  "https://raw.githubusercontent.com/anomalyco/opencode/main/packages/opencode/src/session/storage.ts" \
  "https://raw.githubusercontent.com/anomalyco/opencode/main/packages/opencode/src/session/message.ts" \
  "https://raw.githubusercontent.com/anomalyco/opencode/main/packages/opencode/src/tool/bash.ts" \
  "https://raw.githubusercontent.com/anomalyco/opencode/main/packages/opencode/src/project/state.ts" \
  ; do echo "=== $url ==="; curl -fsSL --max-time 20 "$url" 2>&1 | head -80; echo; done"#;
        screen.on_event(AgentEvent::ApprovalRequested {
            request_id: "approval".into(),
            calls: vec![ApprovalCall {
                id: "approval-call".into(),
                name: "bash".into(),
                args: serde_json::json!({"command": long_command}).to_string(),
                reason: ApprovalReason::ExplicitHostRequest,
            }],
        });

        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let mut previous = RenderFrame::default();
        fn render_next(
            screen: &mut Screen,
            compiler: &FrameCompiler,
            driver: &mut FrameDriver<VirtualTerminal>,
            previous: &mut RenderFrame,
            size: Size,
        ) {
            let content_width =
                inline_content_width(size.width).expect("fixture has content width");
            let frame = compiler.compile_layout(
                view::normalize(screen, compiler.theme(), content_width, size.height),
                size,
            );
            driver.render(&frame, previous).unwrap();
            *previous = frame;
        }

        render_next(&mut screen, &compiler, &mut driver, &mut previous, size);
        assert!(
            previous
                .lines
                .iter()
                .filter(|line| line.region != pluto_tui::render::Region::Cement)
                .count()
                > size.height as usize,
            "fixture must exercise a clipped approval frame: {:?}",
            previous.lines
        );
        assert!(screen.select_approval(crate::ui::screen::ApprovalAction::AllowSession.index()));
        assert!(screen.confirm_approval().is_some());
        render_next(&mut screen, &compiler, &mut driver, &mut previous, size);

        screen.on_event(AgentEvent::ToolBatch {
            calls: (0..3)
                .map(|index| ToolBatchCall {
                    id: format!("call-{index}"),
                    name: "bash".into(),
                })
                .collect(),
        });
        for index in 0..3 {
            screen.on_event(AgentEvent::ToolStarted {
                id: format!("call-{index}"),
                name: "bash".into(),
                args: serde_json::json!({
                    "command": format!("{long_command} # call {index}")
                })
                .to_string(),
            });
            render_next(&mut screen, &compiler, &mut driver, &mut previous, size);

            let visible = driver.backend().visible_lines();
            let expected = if index == 0 {
                "╭─ Working… · 1 tool"
            } else {
                match index {
                    1 => "╭─ Working… · 2 tools",
                    2 => "╭─ Working… · 3 tools",
                    _ => unreachable!(),
                }
            };
            assert_eq!(
                visible
                    .iter()
                    .filter(|row| row.starts_with("╭─ Working… ·"))
                    .count(),
                1,
                "activity headings accumulated after call {index}: {visible:?}"
            );
            assert!(
                visible.iter().any(|row| row.starts_with(expected)),
                "current activity heading is missing after call {index}: {visible:?}"
            );
        }
    }

    /// Budget exhaustion is terminal but not a failure. The seed guards the
    /// whole contract in one place: the transcript survives, a tool that never
    /// reported a result stops rendering as running, the approval state is
    /// cleared, and the composer comes back editable.
    #[test]
    fn budget_exhaustion_ends_the_turn_without_losing_the_transcript() {
        let mut screen = Screen::new();
        screen.input = "audit the call sites".into();
        screen.submit_input();
        screen.on_text_chunk("Found them, rewriting now.".into());
        screen.on_event(AgentEvent::ToolStarted {
            id: "never-finishes".into(),
            name: "bash".into(),
            args: r#"{"command":"cargo build"}"#.into(),
        });
        assert!(screen.is_busy());

        screen.on_event(AgentEvent::BudgetExhausted {
            kind: pluto_engine::agent::BudgetKind::ActiveTime,
            limit: 14_400,
            usage: pluto_engine::agent::BudgetUsage {
                model_requests: 120,
                active_millis: 14_400_000,
                tool_calls: 300,
                reported_input_tokens: 0,
                reported_output_tokens: 0,
            },
        });

        let frame = view::layout(&screen, 80, 24, &Theme::dark());
        let rendered = frame
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            rendered.contains("Found them, rewriting now."),
            "partial work disappeared: {rendered:?}"
        );
        assert!(
            rendered.contains("active-time limit of 4h"),
            "the notice must name the dimension and limit: {rendered:?}"
        );
        assert!(
            rendered.contains("Send a follow-up message to continue"),
            "the notice must say how to continue: {rendered:?}"
        );
        assert!(
            rendered.contains("│ ❯"),
            "exhaustion did not restore the composer: {rendered:?}"
        );
        assert!(
            !screen.is_busy(),
            "the screen is still busy after a terminal event"
        );
    }

    /// A budget *warning* is not terminal. Clearing busy state here would hand
    /// the composer back while the engine is still streaming.
    #[test]
    fn a_budget_warning_leaves_the_turn_running() {
        let mut screen = Screen::new();
        screen.input = "keep going".into();
        screen.submit_input();
        screen.on_text_chunk("Working.".into());

        screen.on_event(AgentEvent::BudgetWarning(
            pluto_engine::agent::BudgetWarning::TokenUsageUnavailable,
        ));

        assert!(
            screen.is_busy(),
            "a nonterminal warning must not end the turn"
        );
        let frame = view::layout(&screen, 80, 24, &Theme::dark());
        let rendered = frame
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            rendered.contains("did not report token usage"),
            "the warning must be visible: {rendered:?}"
        );
        assert!(
            rendered.contains("Working."),
            "the warning displaced the streamed answer: {rendered:?}"
        );
    }

    struct SharedWriter(Rc<RefCell<Vec<u8>>>);

    impl Write for SharedWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn theme_reflow_of_a_fresh_session_does_not_append_the_header_on_typing() {
        let size = Size::new(100, 24);
        let mut screen = Screen::new();
        screen.start_session("session", "tip");
        let mut compiler = FrameCompiler::new(Theme::dark());
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));

        let initial = compiler.compile_layout(
            view::normalize(
                &mut screen,
                compiler.theme(),
                inline_content_width(size.width).expect("fixture has content width"),
                size.height,
            ),
            size,
        );
        driver.render(&initial, &RenderFrame::default()).unwrap();

        compiler.set_theme(Theme::light());
        let width = inline_content_width(size.width).expect("fixture has content width");
        let mut live = view::normalize_live_with_registry(
            &mut screen,
            compiler.theme(),
            width,
            size.height,
            &test_registry(),
        );
        let (mut history, emission, _) =
            view::render_history_tail(&screen, width, compiler.theme(), Some(10_000));
        history.append(&mut live.lines);
        live.lines = history;
        let repainted = compiler.compile_layout(live, size);
        driver
            .render_reflow_with_emission(&repainted, emission)
            .unwrap();

        screen.set_input("x");
        let typed = compiler.compile_layout(
            view::normalize(&mut screen, compiler.theme(), width, size.height),
            size,
        );
        driver.render(&typed, &repainted).unwrap();

        let terminal = driver
            .backend()
            .scrollback_lines()
            .into_iter()
            .chain(driver.backend().visible_lines())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            terminal.matches("PLUTO").count(),
            1,
            "typing after a theme reflow appended the root header: {terminal:?}"
        );
    }

    #[test]
    fn inline_frame_never_sets_vt100_soft_wrap_or_enters_alternate_screen() {
        let width = 20;
        let height = 12;
        let compiler = FrameCompiler::new(Theme::dark());
        let mut screen = Screen::new();
        screen.input = "wide live input".to_string();
        let frame = compiler.compile(&screen, Size::new(width, height));
        assert!(
            frame.lines.iter().all(|line| line.display_width() < width),
            "inline frame reached the terminal's final column: {:?}",
            frame.lines
        );

        let output = Rc::new(RefCell::new(Vec::new()));
        let backend = CrosstermBackend::with_writer(SharedWriter(Rc::clone(&output)));
        let mut driver = FrameDriver::new(backend);
        driver.render(&frame, &RenderFrame::default()).unwrap();
        let bytes = output.borrow().clone();
        assert!(
            !bytes
                .windows(b"\x1b[?1049h".len())
                .any(|window| window == b"\x1b[?1049h"),
            "inline renderer entered the alternate screen: {bytes:?}"
        );

        let mut parser = vt100::Parser::new(height, width, 32);
        parser.process(&bytes);
        for row in 0..height {
            assert!(
                !parser.screen().row_wrapped(row),
                "row {row} was marked soft-wrapped; bytes={bytes:?}"
            );
        }
    }

    #[test]
    fn durable_model_change_stays_adjacent_to_the_composer() {
        let size = Size::new(80, 12);
        let mut screen = Screen::new();
        screen.set_model("before".to_string());
        screen.start_session("session", "tip");
        for index in 0..12 {
            screen.input = format!("history {index}");
            screen.submit_input();
            screen.cement_live();
        }
        let compiler = FrameCompiler::new(Theme::dark());
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let initial = compiler.compile_layout(
            view::normalize(&mut screen, compiler.theme(), size.width - 1, size.height),
            size,
        );
        driver.render(&initial, &RenderFrame::default()).unwrap();

        screen.set_model("after".to_string());
        screen.cement_session_metadata_update(false);
        let changed = compiler.compile_layout(
            view::normalize(&mut screen, compiler.theme(), size.width - 1, size.height),
            size,
        );
        driver.render(&changed, &initial).unwrap();
        let visible = driver.backend().visible_lines();
        let update = visible
            .iter()
            .position(|row| row.contains("Model changed to after"))
            .expect("model-change record should remain visible");
        let input = visible[update + 1..]
            .iter()
            .position(|row| row.starts_with('╭'))
            .map(|offset| update + 1 + offset)
            .expect("composer top border should remain visible");
        assert_eq!(
            input,
            update + 1,
            "a compact durable update must not leave a blank band: {visible:?}"
        );
    }

    #[test]
    fn palette_close_does_not_leave_a_gap_before_the_composer() {
        let size = Size::new(80, 16);
        let mut screen = Screen::new();
        screen.start_session("session", "tip");
        screen.set_input("/");
        let compiler = FrameCompiler::new(Theme::dark());
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let initial = compiler.compile_layout(
            view::normalize(&mut screen, compiler.theme(), size.width - 1, size.height),
            size,
        );
        driver.render(&initial, &RenderFrame::default()).unwrap();

        screen.clear_input_and_dismiss();
        screen.set_model("after".to_string());
        screen.cement_session_metadata_update(false);
        let changed = compiler.compile_layout(
            view::normalize(&mut screen, compiler.theme(), size.width - 1, size.height),
            size,
        );
        driver.render(&changed, &initial).unwrap();
        let visible = driver.backend().visible_lines();
        let update = visible
            .iter()
            .position(|row| row.contains("Model changed to after"))
            .expect("model-change record should remain visible");
        let input = visible[update + 1..]
            .iter()
            .position(|row| row.starts_with('╭'))
            .map(|offset| update + 1 + offset)
            .expect("composer top border should remain visible");
        assert_eq!(
            input,
            update + 1,
            "closed palette rows leaked between the update and composer: {visible:?}"
        );
    }

    /// Repeated shrink/grow while the spinner advances must rebuild canonical
    /// history and leave one bottom-aligned live footer.
    #[test]
    fn repeated_width_changes_while_thinking_leave_one_footer() {
        let initial_width = 48;
        let height = 12;
        let mut screen = Screen::new();
        screen.input = "unique cemented resize prompt".into();
        screen.submit_input();
        let compiler = FrameCompiler::new(Theme::dark());
        let mut driver = FrameDriver::new(VirtualTerminal::new(initial_width, height));
        driver.backend_mut().start_recording();
        let initial_content_width =
            inline_content_width(initial_width).expect("fixture has usable inline width");
        let initial = view::normalize(&mut screen, compiler.theme(), initial_content_width, height);
        let mut previous = compiler.compile_layout(initial, Size::new(initial_width, height));
        driver.render(&previous, &RenderFrame::default()).unwrap();
        driver.backend_mut().drain_last();

        for width in [23, 61, 19, 48] {
            screen.tick();
            driver.backend_mut().resize(width, height);
            driver.backend_mut().drain_last();

            driver.on_resize();
            driver.on_resize();
            let content_width =
                inline_content_width(width).expect("fixture has usable inline width");
            let next = view::normalize(&mut screen, compiler.theme(), content_width, height);
            let next = compiler.compile_layout(next, Size::new(width, height));
            driver.render(&next, &previous).unwrap();
            previous = next;

            let ops = driver.backend_mut().drain_last();
            assert_eq!(
                ops.iter()
                    .filter(|op| matches!(op, TermOp::ClearVisibleAndScrollback))
                    .count(),
                1,
                "settled resize did not perform exactly one purge"
            );
            assert!(
                ops.iter().any(|op| matches!(op, TermOp::MoveTo { .. })),
                "resize did not use absolute viewport positioning"
            );
            let transcript = driver
                .backend()
                .scrollback_lines()
                .into_iter()
                .chain(driver.backend().visible_lines())
                .collect::<Vec<_>>()
                .join("\n");
            let transcript = norm(&transcript);
            assert_eq!(
                transcript.matches("uniquecementedresizeprompt").count(),
                1,
                "canonical prompt was lost or duplicated: {transcript:?}"
            );
            assert!(
                previous
                    .lines
                    .iter()
                    .all(|line| line.display_width() < width),
                "frame reached the terminal wrap-pending column at width {width}"
            );

            let visible = driver.backend().visible_lines();
            let thinking_rows = visible
                .iter()
                .filter(|row| row.contains("Thinking"))
                .count();
            let input_rows: Vec<_> = visible
                .iter()
                .enumerate()
                .filter(|(_, row)| row.contains("│ ❯"))
                .collect();
            assert_eq!(thinking_rows, 1, "duplicate thinking row: {visible:?}");
            assert_eq!(input_rows.len(), 1, "duplicate input box: {visible:?}");
            assert_eq!(
                driver.backend().cursor().1 as usize,
                input_rows[0].0,
                "cursor did not return to input area: {visible:?}"
            );
            assert_eq!(
                visible.iter().filter(|row| row.starts_with('╭')).count(),
                1,
                "partial/duplicated top border: {visible:?}"
            );
            assert_eq!(
                visible.iter().filter(|row| row.starts_with('╰')).count(),
                1,
                "partial/duplicated bottom border: {visible:?}"
            );
        }
    }

    /// Reported tmux sequence: preview a reasoning stream through alternating
    /// dimensions, continue into the answer, finish, then inspect the rebuilt
    /// native transcript. The viewport-top bookkeeping after reflow is part of
    /// the assertion: losing it leaves a stale live block beside its cemented
    /// copy on the next ordinary insertion.
    #[test]
    fn rapid_resize_stream_then_finish_replays_each_logical_block_once() {
        let theme = Theme::dark();
        let compiler = FrameCompiler::new(theme);
        let registry = test_registry();
        let mut screen = Screen::new();
        screen.input = "unique prompt echo".into();
        screen.submit_input();
        screen.on_reasoning_chunk("unique reasoning ".into());
        screen.on_reasoning_chunk("transcript".into());

        let mut driver = FrameDriver::new(VirtualTerminal::new(80, 20));
        let mut previous = RenderFrame::default();
        for size in [
            Size::new(34, 10),
            Size::new(92, 24),
            Size::new(42, 12),
            Size::new(80, 20),
        ] {
            driver.backend_mut().resize(size.width, size.height);
            driver.on_resize();
            let width = inline_content_width(size.width).unwrap();
            let preview = view::layout_live_with_registry(
                &screen,
                width,
                size.height,
                compiler.theme(),
                &registry,
            );
            let preview = compiler.compile_layout(preview, size);
            driver
                .render_with_intent(
                    &preview,
                    &previous,
                    RenderIntent::ResizePreview,
                    Some(10_000),
                )
                .unwrap();
            previous = preview;
        }

        let size = Size::new(80, 20);
        let width = inline_content_width(size.width).unwrap();
        let mut live = view::normalize_live_with_registry(
            &mut screen,
            compiler.theme(),
            width,
            size.height,
            &registry,
        );
        let (mut history, emission, _) =
            view::render_history_tail(&screen, width, compiler.theme(), None);
        history.append(&mut live.lines);
        live.lines = history;
        let settled = compiler.compile_layout(live, size);
        driver
            .render_reflow_with_emission(&settled, emission)
            .unwrap();

        screen.on_text_chunk("unique final answer".into());
        screen.on_event(pluto_engine::agent::AgentEvent::PromptTurnComplete {
            response: String::new(),
        });
        let mut live = view::normalize_live_with_registry(
            &mut screen,
            compiler.theme(),
            width,
            size.height,
            &registry,
        );
        let (mut history, emission, _) =
            view::render_history_tail(&screen, width, compiler.theme(), None);
        let canonical = history
            .iter()
            .filter(|line| !line.plain_text().is_empty())
            .map(|line| norm(&line.plain_text()))
            .collect::<Vec<_>>();
        history.append(&mut live.lines);
        live.lines = history;
        let consolidated = compiler.compile_layout(live, size);
        driver
            .render_reflow_with_emission(&consolidated, emission)
            .unwrap();

        let physical = driver
            .backend()
            .scrollback_lines()
            .into_iter()
            .chain(driver.backend().visible_lines())
            .map(|line| norm(&line))
            .collect::<Vec<_>>();
        for line in canonical {
            assert_eq!(
                physical
                    .iter()
                    .filter(|candidate| **candidate == line)
                    .count(),
                1,
                "canonical line was lost or duplicated: {line:?} in {physical:?}"
            );
        }
        let visible = driver.backend().visible_lines();
        assert_eq!(
            visible.iter().filter(|line| line.contains("│ ❯")).count(),
            1,
            "duplicate composer: {visible:?}"
        );
        assert_eq!(
            visible
                .iter()
                .filter(|line| line.contains("transcript  ctx"))
                .count(),
            1,
            "duplicate status footer: {visible:?}"
        );
    }

    /// Large-cement append through the ordinary (non-purge) path: a tall
    /// streaming answer (~21 live rows) cements at `PromptTurnComplete`, the live
    /// block shrinks back to composer + status, and the new live top lands
    /// far below the old one. The append loop's scroll-region evictions must
    /// emit genuine cement only — previously the cleared old-live rows fell
    /// inside the new region and blank runs of ~the old live height leaked
    /// into native scrollback (see `driver::cement_inline_rows`).
    ///
    /// Asserts the leak's signature — blank *runs* and duplicated/non-cement
    /// rows in scrollback — rather than the absence of single blank rows:
    /// genuine cement legitimately contains blank separator lines.
    #[test]
    fn large_turn_complete_append_leaks_no_blank_rows_into_scrollback() {
        let theme = Theme::dark();
        let compiler = FrameCompiler::new(theme);
        let registry = test_registry();
        let size = Size::new(80, 40);
        let width = inline_content_width(size.width).unwrap();

        let mut screen = Screen::new();
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let mut previous = RenderFrame::default();

        let mut render = |screen: &mut Screen, previous: &RenderFrame| {
            let layout = view::normalize_with_registry(
                screen,
                compiler.theme(),
                width,
                size.height,
                &registry,
            );
            let frame = compiler.compile_layout(layout, size);
            driver.render(&frame, previous).unwrap();
            frame
        };

        // Turn 1: stream a tall answer, then cement it at turn complete. The
        // consolidated render is the discontinuity frame: large append, live
        // block shrinking from ~answer height to composer + status.
        screen.input = "unique first prompt".into();
        screen.submit_input();
        screen.on_text_chunk(
            (0..24)
                .map(|line| format!("unique answer one line {line:02}\n"))
                .collect(),
        );
        previous = render(&mut screen, &previous);
        screen.on_event(pluto_engine::agent::AgentEvent::PromptTurnComplete {
            response: String::new(),
        });
        previous = render(&mut screen, &previous);

        // Turn 2: another tall cemented turn forces further evictions, so any
        // leaked blanks sit deep inside scrollback rather than at its tail.
        screen.input = "unique second prompt".into();
        screen.submit_input();
        screen.on_text_chunk(
            (0..24)
                .map(|line| format!("unique answer two line {line:02}\n"))
                .collect(),
        );
        previous = render(&mut screen, &previous);
        screen.on_event(pluto_engine::agent::AgentEvent::PromptTurnComplete {
            response: String::new(),
        });
        let _ = render(&mut screen, &previous);

        let scrollback = driver
            .backend()
            .scrollback_lines()
            .iter()
            .map(|line| norm(line))
            .collect::<Vec<_>>();

        // The leak's signature is a *run* of blank rows (~the old live
        // height); genuine cement only contributes single blank separators.
        // Every scrollback row must be genuine, in-order cement: no blank
        // runs, no duplicates, no rows that were never cemented.
        let blank_runs = scrollback
            .windows(2)
            .filter(|pair| pair[0].is_empty() && pair[1].is_empty())
            .count();
        assert_eq!(
            blank_runs, 0,
            "blank rows leaked into scrollback: {scrollback:?}"
        );
        let mut expected: std::collections::BTreeSet<String> = ["❯uniquefirstprompt".to_string()]
            .into_iter()
            .chain((0..24).map(|line| format!("uniqueansweroneline{line:02}")))
            .collect();
        expected.insert("❯uniquesecondprompt".to_string());
        expected.extend((0..24).map(|line| format!("uniqueanswertwoline{line:02}")));
        let mut seen = std::collections::BTreeSet::new();
        for row in &scrollback {
            if row.is_empty() {
                continue;
            }
            assert!(
                expected.contains(row),
                "non-cement row in scrollback: {row:?} in {scrollback:?}"
            );
            assert!(
                seen.insert(row),
                "duplicate row in scrollback: {row:?} in {scrollback:?}"
            );
        }
        // The full transcript (scrollback + visible) must carry each genuine
        // row exactly once: no blank leaks, no premature evictions, no
        // duplicates, and no rows clobbered by a growing live block.
        let transcript = scrollback
            .iter()
            .cloned()
            .chain(
                driver
                    .backend()
                    .visible_lines()
                    .iter()
                    .map(|line| norm(line)),
            )
            .collect::<Vec<_>>();
        for (turn, prompt) in [
            ("one", "❯uniquefirstprompt"),
            ("two", "❯uniquesecondprompt"),
        ] {
            assert_eq!(
                transcript.iter().filter(|row| **row == prompt).count(),
                1,
                "prompt lost or duplicated: {prompt:?} in {transcript:?}"
            );
            for line in 0..24 {
                let expected = format!("uniqueanswer{turn}line{line:02}");
                assert_eq!(
                    transcript.iter().filter(|row| **row == expected).count(),
                    1,
                    "cement row lost or duplicated: {expected:?} in {transcript:?}"
                );
            }
        }
    }

    /// Render a stream frame-by-frame into a fixed terminal and return the
    /// driver, so a test can inspect the transcript it left behind. `step` is
    /// called before every frame with the chunk index; `steps` frames are
    /// rendered, then `PromptTurnComplete` and a final frame.
    fn stream_into_terminal(
        size: Size,
        prompt: &str,
        steps: usize,
        mut step: impl FnMut(&mut Screen, usize),
        mut after_frame: impl FnMut(usize, &FrameDriver<VirtualTerminal>),
    ) -> FrameDriver<VirtualTerminal> {
        let compiler = FrameCompiler::new(Theme::dark());
        let registry = test_registry();
        let width = inline_content_width(size.width).unwrap();
        let mut screen = Screen::new();
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        let mut previous = RenderFrame::default();

        let render = |screen: &mut Screen,
                      driver: &mut FrameDriver<VirtualTerminal>,
                      previous: &RenderFrame| {
            let layout = view::normalize_with_registry(
                screen,
                compiler.theme(),
                width,
                size.height,
                &registry,
            );
            let frame = compiler.compile_layout(layout, size);
            driver.render(&frame, previous).unwrap();
            frame
        };

        screen.input = prompt.into();
        screen.submit_input();
        for index in 0..steps {
            step(&mut screen, index);
            previous = render(&mut screen, &mut driver, &previous);
            after_frame(index, &driver);
        }
        screen.on_event(pluto_engine::agent::AgentEvent::PromptTurnComplete {
            response: String::new(),
        });
        let _ = render(&mut screen, &mut driver, &previous);
        driver
    }

    fn normalized_scrollback(driver: &FrameDriver<VirtualTerminal>) -> Vec<String> {
        driver
            .backend()
            .scrollback_lines()
            .iter()
            .map(|line| norm(line))
            .collect()
    }

    fn assert_no_duplicate_scrollback(scrollback: &[String]) {
        let mut seen = std::collections::BTreeSet::new();
        for row in scrollback {
            if row.is_empty() {
                continue;
            }
            assert!(
                seen.insert(row),
                "duplicate row in scrollback: {row:?} in {scrollback:?}"
            );
        }
    }

    /// A live block that overflows the terminal and cannot be split at a
    /// paragraph boundary (no blank lines) is never cemented mid-stream, so
    /// every frame re-emits the whole block. The relative repaint path advances
    /// with `NewLine` outside any scroll region, so each frame used to scroll
    /// the block's own head into native scrollback — unreclaimable, and
    /// repainted below itself on the next frame, duplicating the transcript
    /// (~n²/2 leaked rows). Live rows must never reach scrollback: the viewport
    /// clips them instead (`driver::render_explicit` -> `skip(clipped)`).
    #[test]
    fn overtall_unsplittable_stream_leaks_no_live_rows_into_scrollback() {
        let size = Size::new(80, 8);
        let rows = 17;
        let driver = stream_into_terminal(
            size,
            "unique tall prompt",
            rows,
            |screen, index| screen.on_text_chunk(format!("unique tall line {index:02}\n")),
            |index, driver| {
                // Only the prompt is genuine cement while the answer streams;
                // pre-fix this grew by a batch of live rows every frame.
                let leaked = normalized_scrollback(driver)
                    .into_iter()
                    .filter(|row| row.starts_with("uniquetallline"))
                    .count();
                assert_eq!(
                    leaked, 0,
                    "live rows leaked into scrollback at step {index}"
                );
            },
        );

        let scrollback = normalized_scrollback(&driver);
        assert_no_duplicate_scrollback(&scrollback);

        // After the turn completes the block cements once, so every row appears
        // exactly once across the whole transcript.
        let transcript = scrollback
            .iter()
            .cloned()
            .chain(
                driver
                    .backend()
                    .visible_lines()
                    .iter()
                    .map(|line| norm(line)),
            )
            .collect::<Vec<_>>();
        for index in 0..rows {
            let expected = format!("uniquetallline{index:02}");
            assert_eq!(
                transcript.iter().filter(|row| **row == expected).count(),
                1,
                "row lost or duplicated: {expected:?} in {transcript:?}"
            );
        }
    }

    /// The reported repro: a streaming markdown table. A table has no interior
    /// blank line, so `paragraph_boundary` never finds a safe cut and the block
    /// stays live and over-tall for the whole stream — the same path as
    /// `overtall_unsplittable_stream_leaks_no_live_rows_into_scrollback`, with
    /// the renderer's own table rows. Asserts only what does not depend on
    /// table cell layout: no row of the live table may reach scrollback while
    /// it streams. (Scrollback does legitimately gain the cemented prompt as
    /// the growing block pushes it off the top — that is genuine cement.)
    #[test]
    fn overtall_table_stream_leaks_no_live_rows_into_scrollback() {
        let size = Size::new(80, 8);
        let table: Vec<String> = std::iter::once("| file | role |".to_string())
            .chain(std::iter::once("| --- | --- |".to_string()))
            .chain((0..15).map(|index| format!("| file{index:02}.rs | role{index:02} |")))
            .collect();
        let driver = stream_into_terminal(
            size,
            "unique table prompt",
            table.len(),
            |screen, index| screen.on_text_chunk(format!("{}\n", table[index])),
            |index, driver| {
                let leaked = normalized_scrollback(driver)
                    .into_iter()
                    .filter(|row| row.contains(".rs"))
                    .count();
                assert_eq!(
                    leaked, 0,
                    "live table rows leaked into scrollback at step {index}"
                );
            },
        );

        assert_no_duplicate_scrollback(&normalized_scrollback(&driver));
    }

    /// Control for the dispatch change: a block that *is* splittable still
    /// cements incrementally through the relative path, so frames that
    /// `render_full` handles correctly were not diverted.
    #[test]
    fn overtall_splittable_stream_still_cements_incrementally() {
        let size = Size::new(80, 8);
        let rows = 17;
        let driver = stream_into_terminal(
            size,
            "unique split prompt",
            rows,
            |screen, index| screen.on_text_chunk(format!("unique split line {index:02}\n\n")),
            |_, _| {},
        );

        let scrollback = normalized_scrollback(&driver);
        assert!(
            scrollback
                .iter()
                .filter(|row| row.starts_with("uniquesplitline"))
                .count()
                > 0,
            "splittable content never cemented: {scrollback:?}"
        );
        assert_no_duplicate_scrollback(&scrollback);
    }

    fn compact_frame_lines(screen: &Screen, width: u16) -> Vec<String> {
        view::layout(screen, width, 24, &Theme::dark())
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect()
    }

    #[test]
    fn compact_long_shell_command_stays_one_rail_row() {
        let mut screen = Screen::new();
        screen.activity_detail = crate::ui::screen::ActivityDetail::Compact;
        screen.on_reasoning_chunk("Committing the fix. ".into());
        let command = "cd /Users/devajitasem/dev/worktrees/pluto-feat-ux_tool_call_reasoning_activity && git commit -m \"fix(ui): render a uniformly consistent activity rail\" | grep result | head";
        screen.on_event(AgentEvent::ToolStarted {
            id: "shell".into(),
            name: "bash".into(),
            args: serde_json::json!({ "command": command }).to_string(),
        });
        screen.on_event(AgentEvent::ToolResult {
            id: "shell".into(),
            name: "bash".into(),
            output: "committed".into(),
            status: ToolStatus::Ok,
        });

        let lines = compact_frame_lines(&screen, 80);
        assert!(
            lines
                .iter()
                .all(|line| pluto_tui::geometry::str_width(line) <= 80)
        );
        assert!(!lines.iter().any(|line| line.contains("/Users/devajitasem")));
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.starts_with("│ ✓") || line.starts_with("│ ⠋"))
                .count(),
            2
        );
    }

    #[test]
    fn compact_failed_exploration_breaks_the_fold_run() {
        let mut screen = Screen::new();
        screen.activity_detail = crate::ui::screen::ActivityDetail::Compact;
        for (index, status) in [ToolStatus::Ok, ToolStatus::Err, ToolStatus::Ok]
            .into_iter()
            .enumerate()
        {
            let id = format!("read-{index}");
            screen.on_event(AgentEvent::ToolStarted {
                id: id.clone(),
                name: "read_file".into(),
                args: format!(r#"{{"absolute_path":"src/file_{index}.rs"}}"#),
            });
            screen.on_event(AgentEvent::ToolResult {
                id,
                name: "read_file".into(),
                output: "result".into(),
                status,
            });
        }

        let lines = compact_frame_lines(&screen, 100);
        let rail_rows = lines
            .iter()
            .filter(|line| line.starts_with("│ "))
            .collect::<Vec<_>>();
        assert!(rail_rows.iter().any(|line| line.contains("✗ Read")));
        assert!(
            rail_rows
                .iter()
                .filter(|line| line.contains("Read"))
                .count()
                >= 3
        );
    }

    /// Under a worktree the workspace root can be most of an absolute path,
    /// and every path in the session shares it, so a row that keeps it spends
    /// its width on the one part that never varies.
    #[test]
    fn compact_rows_show_paths_relative_to_the_workspace() {
        let root = "/Users/dev/worktrees/pluto-feat-ux_tool_call_reasoning_activity";
        let mut screen = Screen::new();
        screen.activity_detail = crate::ui::screen::ActivityDetail::Compact;
        screen.set_workspace_root(root);
        for (id, name, path) in [
            ("list", "list_directory", root.to_string()),
            (
                "read",
                "read_file",
                format!("{root}/pluto-cli/src/ui/view.rs"),
            ),
        ] {
            screen.on_event(AgentEvent::ToolStarted {
                id: id.into(),
                name: name.into(),
                args: serde_json::json!({ "absolute_path": path }).to_string(),
            });
            screen.on_event(AgentEvent::ToolResult {
                id: id.into(),
                name: name.into(),
                output: "result".into(),
                status: ToolStatus::Ok,
            });
        }

        let lines = compact_frame_lines(&screen, 100);
        assert!(
            !lines.iter().any(|line| line.contains("worktrees")),
            "rows kept the shared prefix: {lines:#?}"
        );
        // The root itself is named rather than rendering as an empty target.
        // The workspace root itself is named rather than rendering as an
        // empty target, and a folded row reads in past tense under its ✓.
        assert!(
            lines
                .iter()
                .any(|line| line.contains("✓ Explored 2 calls · ., pluto-cli/src/ui/view.rs")),
            "rows: {lines:#?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("pluto-cli/src/ui/view.rs"))
        );
    }

    /// A promoted call used to be cemented the moment its result arrived, which
    /// put it *above* the live rail that was still counting it: the same write
    /// rendered twice, and out of order. Found by replaying a real session.
    #[test]
    fn compact_promoted_calls_render_once_and_below_their_receipt() {
        let mut screen = Screen::new();
        screen.activity_detail = crate::ui::screen::ActivityDetail::Compact;
        screen.on_reasoning_chunk("Creating the file. ".into());
        for (id, name, args, output) in [
            (
                "list",
                "list_directory",
                r#"{"absolute_path":"."}"#.to_string(),
                "entries".to_string(),
            ),
            (
                "write",
                "write_file",
                r#"{"absolute_path":"/abs/root/fibonacci.ts"}"#.to_string(),
                serde_json::json!({
                    "operation": "create",
                    "path": "fibonacci.ts",
                    "lines_added": 66,
                    "lines_removed": 0,
                    "diff": "@@ -0,0 +1 @@\n+export const fib = 1;"
                })
                .to_string(),
            ),
        ] {
            screen.on_event(AgentEvent::ToolStarted {
                id: id.into(),
                name: name.into(),
                args,
            });
            screen.on_event(AgentEvent::ToolResult {
                id: id.into(),
                name: name.into(),
                output,
                status: ToolStatus::Ok,
            });
        }
        screen.on_text_chunk("Created the file.".into());

        let lines = compact_frame_lines(&screen, 100);
        let mentions = lines
            .iter()
            .filter(|line| line.contains("fibonacci.ts"))
            .collect::<Vec<_>>();
        assert_eq!(mentions.len(), 1, "rendered twice: {lines:#?}");
        // The promoted row follows the rail it belongs to, never precedes it.
        let rail_close = lines
            .iter()
            .position(|line| line.starts_with("╰─"))
            .expect("settled rail");
        let promoted = lines
            .iter()
            .position(|line| line.contains("fibonacci.ts"))
            .expect("promoted write");
        assert!(promoted > rail_close, "promoted above its rail: {lines:#?}");
        // The workspace-relative path from the mutation report, not the
        // absolute path the model passed in its arguments.
        assert!(!lines.iter().any(|line| line.contains("/abs/root")));
    }

    /// A turn that ran tools and then closed on reasoning alone used to end in
    /// silence, leaving a settled rail of successful calls as the last thing on
    /// screen — indistinguishable from a turn still working. Recorded from
    /// session cf5eb268, where the model announced its next tool call in
    /// reasoning and then emitted nothing.
    #[test]
    fn compact_notice_closes_a_turn_that_ran_tools_without_replying() {
        let mut screen = Screen::new();
        screen.activity_detail = crate::ui::screen::ActivityDetail::Compact;
        screen.on_reasoning_chunk("Running the typescript file. ".into());
        screen.on_event(AgentEvent::ToolStarted {
            id: "sh".into(),
            name: "bash".into(),
            args: r#"{"command":"npx ts-node fibonacci.ts"}"#.into(),
        });
        screen.on_event(AgentEvent::ToolResult {
            id: "sh".into(),
            name: "bash".into(),
            output: "exit status: 0".into(),
            status: ToolStatus::Ok,
        });
        screen.on_reasoning_chunk("Let us check for a package.json. ".into());
        screen.on_notice("the model request ended without a reply".to_string());

        let lines = compact_frame_lines(&screen, 90);
        let receipt = lines
            .iter()
            .position(|line| line.starts_with("╰─"))
            .expect("the activity segment settles into a receipt");
        let notice = lines
            .iter()
            .position(|line| line == "the model request ended without a reply")
            .expect("the turn says why it ended");
        assert!(notice > receipt, "notice above its receipt: {lines:#?}");
        // The turn is over: nothing renders as still running, and the composer
        // is available for the next prompt.
        assert!(!screen.is_busy());
        assert!(screen.running.is_empty());
        assert!(lines.iter().any(|line| line.contains("❯")));
    }

    #[test]
    fn compact_mutation_breaks_exploration_without_coalescing_across_it() {
        let mut screen = Screen::new();
        screen.activity_detail = crate::ui::screen::ActivityDetail::Compact;
        let calls = [
            ("read-1", "read_file", r#"{"absolute_path":"src/one.rs"}"#),
            (
                "edit",
                "edit_file",
                r#"{"absolute_path":"pluto-cli/src/ui/components/status.rs"}"#,
            ),
            ("read-2", "read_file", r#"{"absolute_path":"src/two.rs"}"#),
        ];
        for (id, name, args) in calls {
            screen.on_event(AgentEvent::ToolStarted {
                id: id.into(),
                name: name.into(),
                args: args.into(),
            });
            screen.on_event(AgentEvent::ToolResult {
                id: id.into(),
                name: name.into(),
                output: if name == "edit_file" {
                    serde_json::json!({
                        "operation": "edit",
                        "path": "pluto-cli/src/ui/components/status.rs",
                        "lines_added": 1,
                        "lines_removed": 1,
                        "diff": "@@ -1 +1 @@\n-old\n+new"
                    })
                    .to_string()
                } else {
                    "result".into()
                },
                status: ToolStatus::Ok,
            });
        }

        let lines = compact_frame_lines(&screen, 120);
        // The mutation closes its segment, so its diff is readable while the
        // turn is still running instead of waiting for the whole turn to end.
        let receipt = lines
            .iter()
            .position(|line| line.contains("status.rs") && line.starts_with("✓"))
            .unwrap_or_else(|| panic!("the edit is not promoted out of the rail: {lines:#?}"));
        assert!(
            lines[receipt..].iter().any(|line| line.contains("+new")),
            "the promoted edit carries no diff: {lines:#?}"
        );
        // The reads either side of it stay in separate rails and are never
        // coalesced into one row that would claim an adjacency across the
        // mutation that never held.
        let one = lines
            .iter()
            .position(|line| line.contains("src/one.rs"))
            .expect("the read before the edit");
        let two = lines
            .iter()
            .position(|line| line.contains("src/two.rs"))
            .expect("the read after the edit");
        assert!(
            one < receipt && receipt < two,
            "segments out of order: {lines:#?}"
        );
        assert_eq!(
            lines.iter().filter(|line| line.starts_with("╭─ ")).count(),
            2,
            "the mutation should split the chronology into exactly two rails: {lines:#?}"
        );
    }

    /// A parallel batch is one unit. Results arrive out of dispatch order, so
    /// promoting a mutation the moment its own result lands would interleave
    /// receipts with reads that were dispatched alongside them — and re-arm the
    /// duplication, since those siblings are still in flight. The boundary is
    /// the point at which every member has resolved.
    #[test]
    fn a_batch_promotes_its_mutations_together_and_in_dispatch_order() {
        let mut screen = Screen::new();
        screen.activity_detail = crate::ui::screen::ActivityDetail::Compact;
        let edit_output = |path: &str| {
            serde_json::json!({
                "operation": "edit",
                "path": path,
                "lines_added": 1,
                "lines_removed": 1,
                "diff": "@@ -1 +1 @@\n-old\n+new"
            })
            .to_string()
        };
        let dispatch = [
            ("r-1", "read_file", r#"{"absolute_path":"src/one.rs"}"#),
            ("e-1", "edit_file", r#"{"absolute_path":"src/alpha.rs"}"#),
            ("e-2", "edit_file", r#"{"absolute_path":"src/beta.rs"}"#),
            ("r-2", "read_file", r#"{"absolute_path":"src/two.rs"}"#),
        ];
        screen.on_event(AgentEvent::ToolBatch {
            calls: dispatch
                .iter()
                .map(|(id, name, _)| pluto_engine::agent::ToolBatchCall {
                    id: (*id).into(),
                    name: (*name).into(),
                })
                .collect(),
        });
        for (id, name, args) in dispatch {
            screen.on_event(AgentEvent::ToolStarted {
                id: id.into(),
                name: name.into(),
                args: args.into(),
            });
        }
        // Resolved in reverse: arrival order must not reach the transcript.
        for (id, name, _) in dispatch.iter().rev() {
            screen.on_event(AgentEvent::ToolResult {
                id: (*id).into(),
                name: (*name).into(),
                output: if *name == "edit_file" {
                    edit_output(if *id == "e-1" {
                        "src/alpha.rs"
                    } else {
                        "src/beta.rs"
                    })
                } else {
                    "result".into()
                },
                status: ToolStatus::Ok,
            });
        }

        let lines = compact_frame_lines(&screen, 120);
        let promoted = |needle: &str| {
            lines
                .iter()
                .position(|line| line.starts_with("✓") && line.contains(needle))
                .unwrap_or_else(|| panic!("{needle} was not promoted: {lines:#?}"))
        };
        assert!(
            promoted("alpha.rs") < promoted("beta.rs"),
            "promoted in arrival order rather than dispatch order: {lines:#?}"
        );
        // One boundary, so one receipt: the batch did not fragment per result.
        assert_eq!(
            lines.iter().filter(|line| line.starts_with("╭─ ")).count(),
            1,
            "the batch fragmented into several rails: {lines:#?}"
        );
        // Nothing renders twice, and no row is stranded unresolved.
        for path in ["src/one.rs", "src/two.rs", "alpha.rs", "beta.rs"] {
            assert_eq!(
                lines.iter().filter(|line| line.contains(path)).count(),
                1,
                "{path} rendered more than once: {lines:#?}"
            );
        }
        assert!(
            !lines.iter().any(|line| line.starts_with("│ •")),
            "a call was cemented before it resolved: {lines:#?}"
        );
    }

    /// A read-only batch has nothing worth promoting, so it must not pay the
    /// cost of the split — the chronology stays one rail.
    #[test]
    fn a_read_only_batch_does_not_close_its_segment() {
        let mut screen = Screen::new();
        screen.activity_detail = crate::ui::screen::ActivityDetail::Compact;
        for index in 0..3 {
            let id = format!("r-{index}");
            screen.on_event(AgentEvent::ToolStarted {
                id: id.clone(),
                name: "read_file".into(),
                args: format!(r#"{{"absolute_path":"src/file_{index}.rs"}}"#),
            });
            screen.on_event(AgentEvent::ToolResult {
                id,
                name: "read_file".into(),
                output: "result".into(),
                status: ToolStatus::Ok,
            });
        }

        let lines = compact_frame_lines(&screen, 120);
        assert_eq!(
            lines.iter().filter(|line| line.starts_with("╭─ ")).count(),
            1,
            "reads split the rail with nothing to show for it: {lines:#?}"
        );
    }

    /// A failed mutation is promoted for its error, not its diffstat, and the
    /// failure must survive the segment split.
    #[test]
    fn a_failed_mutation_is_promoted_with_its_error() {
        let mut screen = Screen::new();
        screen.activity_detail = crate::ui::screen::ActivityDetail::Compact;
        screen.on_event(AgentEvent::ToolStarted {
            id: "e-1".into(),
            name: "edit_file".into(),
            args: r#"{"absolute_path":"src/alpha.rs"}"#.into(),
        });
        screen.on_event(AgentEvent::ToolResult {
            id: "e-1".into(),
            name: "edit_file".into(),
            output: "permission denied".into(),
            status: ToolStatus::Err,
        });
        screen.on_event(AgentEvent::PromptTurnComplete {
            response: String::new(),
        });

        let lines = compact_frame_lines(&screen, 120);
        assert!(
            lines.iter().any(|line| line.contains("permission denied")),
            "the failure lost its error: {lines:#?}"
        );
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.contains("alpha.rs"))
                .count(),
            1,
            "the failed mutation rendered more than once: {lines:#?}"
        );
    }

    #[test]
    fn compact_heading_does_not_churn_across_a_reasoning_burst() {
        let mut screen = Screen::new();
        screen.activity_detail = crate::ui::screen::ActivityDetail::Compact;
        screen.on_reasoning_chunk("Inspecting the workspace. ".into());
        let first = compact_frame_lines(&screen, 120)
            .into_iter()
            .find(|line| line.starts_with("∴"))
            .expect("reasoning heading");

        screen.on_reasoning_chunk("Now I will verify the change. ".into());
        screen.on_event(AgentEvent::ToolStarted {
            id: "read".into(),
            name: "read_file".into(),
            args: r#"{"absolute_path":"src/status.rs"}"#.into(),
        });
        screen.on_event(AgentEvent::ToolResult {
            id: "read".into(),
            name: "read_file".into(),
            output: "result".into(),
            status: ToolStatus::Ok,
        });
        let later = compact_frame_lines(&screen, 120)
            .into_iter()
            .find(|line| line.starts_with("╭─"))
            .expect("activity heading");
        assert!(first.contains("Inspecting the workspace."));
        assert!(later.contains("Inspecting the workspace."));
        assert!(!later.contains("Now I will verify"));
    }
}
