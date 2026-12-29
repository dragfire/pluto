//! Named seeds for repaint bugs that shipped.
//!
//! Each guards one failure that was already found and fixed; the sweep in
//! [`super::repaint_invariants`] is how they were found. The seed records
//! *what* is guarded, while the sweep records *how*.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::Write;
use std::rc::Rc;
use std::time::Duration;

use crate::ui::command::test_registry;
use crate::ui::contract::{
    Key, PlutoEvent, Reducer, SubagentAction, SubagentActionKind, SubagentActionRequestId,
    UiCommand, UiEffect, UiEvent,
};
use crate::ui::frame::ScreenCompile;
use crate::ui::screen::Screen;
use crate::ui::screen::test_api::ScreenTestExt;
use crate::ui::state::UiState;
use crate::ui::test_utils::{Fixture, Step, apply, norm};
use crate::ui::transcript::{ActivityDetail, LiveContent};
use crate::ui::view;
use pluto_engine::agent::{
    AgentEvent, ApprovalCall, BudgetUsage, SubagentOccupancySnapshot, ToolBatchCall, ToolStatus,
};
use pluto_engine::history::{
    HistoryEntry, IdentifiedHistoryEntry, Message, MessageId, Role, SubagentMode,
    ToolCallOccurrence,
};
use pluto_engine::identity::SubagentId;
use pluto_engine::providers::ToolCallId;
use pluto_engine::tools::ApprovalReason;
use pluto_engine::tools::subagent::{
    ChangedFiles, OutcomeTruncation, SubagentEvent, SubagentOutcome, SubagentSnapshot,
    SubagentStatus, TerminalStatus,
};
use pluto_tui::backend::CrosstermBackend;
use pluto_tui::driver::FrameDriver;
use pluto_tui::frame::FrameCompiler;
use pluto_tui::geometry::{Position, Size, inline_content_width};
use pluto_tui::render::{ReflowOutcome, Region, RenderFrame, RenderIntent, ReplayScope};
use pluto_tui::term::{TermOp, VirtualTerminal};
use pluto_tui::theme::Theme;
use unicode_width::UnicodeWidthStr;

#[test]
fn queued_stream_cancellation_renders_retained_text_once_at_acknowledgement() {
    let metrics = crate::ui::profile::profile_stream_cancellation_workload(test_registry(), 192)
        .expect("production message and rendering paths preserve the streamed partial");
    assert_eq!(metrics.frames, 4);
    assert_eq!(metrics.deferred_chunks, 192);
    assert!(metrics.payload_bytes > 0);
}

#[test]
fn escape_cancels_root_when_a_finished_child_is_selected() {
    let mut state = UiState::new(test_registry());
    state.start_session("root");
    state.screen_mut().set_input("continue the root response");
    state.reduce(UiEvent::Key(Key::Enter));
    let id = SubagentId::try_from(format!("sa_{:032x}", 42)).unwrap();
    state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolBatch {
        issuing_message_id: MessageId::from(1),
        calls: vec![ToolBatchCall {
            id: "delegate-call".to_string(),
            name: "delegate".to_string(),
        }],
    })));
    state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Subagent {
        id: id.clone(),
        ordinal: 1,
        event: Box::new(SubagentEvent::Spawned {
            snapshot: SubagentSnapshot {
                id: id.clone(),
                ordinal: 1,
                agent: "review".to_string(),
                title: "Review the patch".to_string(),
                mode: SubagentMode::Spawn,
                status: SubagentStatus::Working,
            },
            occurrence: ToolCallOccurrence {
                parent_session_id: "root".to_string(),
                issuing_message_id: MessageId::from(1),
                call_id: ToolCallId::from("delegate-call"),
            },
            model: "test/model".to_string(),
            child_session_id: "child-session".to_string(),
        }),
    })));
    state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::TextChunk(
        "Root response is still streaming.".to_string(),
    ))));
    state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Subagent {
        id: id.clone(),
        ordinal: 1,
        event: Box::new(SubagentEvent::State(SubagentSnapshot {
            id: id.clone(),
            ordinal: 1,
            agent: "review".to_string(),
            title: "Review the patch".to_string(),
            mode: SubagentMode::Spawn,
            status: SubagentStatus::Finished(TerminalStatus::Completed),
        })),
    })));
    state.reduce(UiEvent::Key(Key::Alt('j')));
    ui_state_frame(&state, 120, 24);

    assert_eq!(state.screen().selected_subagent(), Some(&id));
    assert!(state.screen().turn().is_busy());
    assert_eq!(
        state.reduce(UiEvent::Key(Key::Esc)),
        vec![UiEffect::CancelAgent]
    );
    assert!(state.screen().turn().is_cancelling());
}

#[test]
fn active_subagent_occupancy_overrides_zen_and_hidden_statusline_preferences() {
    let mut screen = Screen::new();
    screen.set_layout(crate::ui::screen::statusline::UiLayout::Zen);
    screen.statusline_state_mut().set_config(
        crate::ui::screen::statusline::StatusLineConfig::from_labels_with_order(Some(&[]), None),
    );
    let capacity = SubagentOccupancySnapshot::default().capacity;
    let operation_owned = capacity.min(2);
    let mut fixture = Fixture::default();
    apply(
        &mut screen,
        &Step::SubagentOccupancy { operation_owned },
        0,
        &mut fixture,
    );

    let frame = view::layout(&screen, 80, 20, &Theme::dark());
    let status = frame
        .lines
        .iter()
        .filter(|line| line.region == Region::Status)
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(
        status,
        format!(
            "{} {} · Alt+a list",
            operation_owned,
            if operation_owned == 1 {
                "subagent"
            } else {
                "subagents"
            }
        )
    );

    apply(
        &mut screen,
        &Step::SubagentOccupancy { operation_owned: 0 },
        1,
        &mut fixture,
    );
    let empty = view::layout(&screen, 80, 20, &Theme::dark());
    assert!(
        empty.lines.iter().all(|line| line.region != Region::Status),
        "an empty snapshot must leave Zen status hidden: {:?}",
        empty.lines
    );
}

#[test]
fn pending_subagent_report_lookup_uses_generic_progress_and_yields_to_other_work() {
    for detail in [ActivityDetail::Verbose, ActivityDetail::Compact] {
        let mut screen = Screen::new();
        screen.set_activity_detail(detail);
        screen.set_input("wait for child reports");
        assert!(screen.submit_input().is_some());
        screen.on_event(AgentEvent::ToolStarted {
            id: "report-call".into(),
            name: "subagent_result".into(),
            args: r#"{"mode":"all"}"#.into(),
        });

        let only_report = view::layout(&screen, 80, 24, &Theme::dark());
        let only_report_live = only_report
            .lines
            .iter()
            .filter(|line| line.region == Region::Live)
            .map(|line| line.plain_text())
            .collect::<Vec<_>>();
        assert!(
            only_report_live
                .iter()
                .any(|line| line.ends_with(" Working")),
            "detail {detail:?} needs one generic progress row: {only_report_live:?}"
        );
        assert!(
            only_report_live
                .iter()
                .all(|line| !line.contains("subagent_result") && !line.contains("Collecting")),
            "detail {detail:?} exposed report retrieval: {only_report_live:?}"
        );

        screen.on_event(AgentEvent::ToolStarted {
            id: "read-call".into(),
            name: "read_file".into(),
            args: r#"{"absolute_path":"src/main.rs"}"#.into(),
        });
        let mixed = view::layout(&screen, 80, 24, &Theme::dark());
        let mixed_live = mixed
            .lines
            .iter()
            .filter(|line| line.region == Region::Live)
            .map(|line| line.plain_text())
            .collect::<Vec<_>>();
        assert!(
            mixed_live.iter().any(|line| line.contains("src/main.rs")),
            "detail {detail:?} lost the useful tool row: {mixed_live:?}"
        );
        assert!(
            mixed_live.iter().all(|line| !line.ends_with(" Working")),
            "detail {detail:?} added generic progress beside meaningful work: {mixed_live:?}"
        );
        assert!(
            mixed_live
                .iter()
                .all(|line| !line.contains("subagent_result") && !line.contains("Collecting")),
            "detail {detail:?} exposed report retrieval beside other work: {mixed_live:?}"
        );

        if detail == ActivityDetail::Compact {
            screen.on_event(AgentEvent::ToolResult {
                id: "read-call".into(),
                name: "read_file".into(),
                output: "permission denied".into(),
                status: ToolStatus::Err,
            });
            let after_failure = view::layout(&screen, 80, 24, &Theme::dark());
            let after_failure_live = after_failure
                .lines
                .iter()
                .filter(|line| line.region == Region::Live)
                .map(|line| line.plain_text())
                .collect::<Vec<_>>();
            let after_failure_text = after_failure
                .lines
                .iter()
                .map(|line| line.plain_text())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                after_failure_text.contains("✗") && after_failure_text.contains("src/main.rs"),
                "settled tool failure disappeared while lookup remained pending: {after_failure_text}"
            );
            assert!(
                after_failure_live
                    .iter()
                    .any(|line| line.ends_with(" Working")),
                "report-only progress disappeared after a peer failure: {after_failure_live:?}"
            );
        }
    }
}

#[test]
fn parent_transcript_shows_one_named_child_outcome_and_hides_success_receipts() {
    let id = SubagentId::try_from(format!("sa_{:032x}", 93)).unwrap();
    let mut state = UiState::new(test_registry());
    state.start_session("root");
    state
        .screen_mut()
        .set_activity_detail(ActivityDetail::Compact);
    let issuing_message = MessageId::from(93);
    register_unspawned_delegate(&mut state, &id, 1, issuing_message, "delegate-review");
    reduce_agent(
        &mut state,
        AgentEvent::Subagent {
            id: id.clone(),
            ordinal: 1,
            event: Box::new(SubagentEvent::Spawned {
                snapshot: SubagentSnapshot {
                    id: id.clone(),
                    ordinal: 1,
                    agent: "reviewer".to_string(),
                    title: "Review parser ownership".to_string(),
                    mode: SubagentMode::Spawn,
                    status: SubagentStatus::Working,
                },
                occurrence: ToolCallOccurrence {
                    parent_session_id: "root".to_string(),
                    issuing_message_id: issuing_message,
                    call_id: ToolCallId::from("delegate-review"),
                },
                model: "test/model".to_string(),
                child_session_id: "review-thread".to_string(),
            }),
        },
    );
    reduce_agent(
        &mut state,
        AgentEvent::Subagent {
            id: id.clone(),
            ordinal: 1,
            event: Box::new(SubagentEvent::Terminal {
                snapshot: SubagentSnapshot {
                    id: id.clone(),
                    ordinal: 1,
                    agent: "reviewer".to_string(),
                    title: "Review parser ownership".to_string(),
                    mode: SubagentMode::Spawn,
                    status: SubagentStatus::Finished(TerminalStatus::Completed),
                },
                outcome: SubagentOutcome {
                    status: TerminalStatus::Completed,
                    summary: "Full child report lives in the child transcript.".to_string(),
                    changed_files: ChangedFiles::default(),
                    verification: Vec::new(),
                    unresolved: Vec::new(),
                    truncation: OutcomeTruncation::default(),
                },
                usage: BudgetUsage::default(),
            }),
        },
    );
    reduce_agent(
        &mut state,
        AgentEvent::ToolBatch {
            issuing_message_id: MessageId::from(94),
            calls: vec![ToolBatchCall {
                id: "collect-review".to_string(),
                name: "subagent_result".to_string(),
            }],
        },
    );
    reduce_agent(
        &mut state,
        AgentEvent::ToolStarted {
            id: "collect-review".to_string(),
            name: "subagent_result".to_string(),
            args: r#"{"mode":"all","ids":["sa_0000000000000000000000000000005d"]}"#.to_string(),
        },
    );
    reduce_agent(
        &mut state,
        AgentEvent::ToolResult {
            id: "collect-review".to_string(),
            name: "subagent_result".to_string(),
            output: serde_json::json!({
                "finished": [[id.as_str(), {
                    "status": "completed",
                    "summary": "Full child report lives in the child transcript.",
                    "changed_files": {"tracked": [], "shared": []}
                }]],
                "pending": [],
                "failed": [],
                "timed_out": false
            })
            .to_string(),
            status: ToolStatus::Ok,
        },
    );
    reduce_agent(
        &mut state,
        AgentEvent::PromptTurnComplete {
            response: String::new(),
        },
    );

    let frame = view::layout(state.screen(), 100, 24, &Theme::dark());
    let rendered = frame
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        rendered.contains("#1 Review parser ownership · completed"),
        "{rendered}"
    );
    assert!(
        !rendered.contains(id.as_str()),
        "raw child ID leaked into the parent transcript: {rendered}"
    );
    assert!(
        !rendered.contains("Delegated"),
        "the spawn acknowledgement remained visible: {rendered}"
    );
    assert!(
        !rendered.contains("Collected"),
        "successful report lookup remained visible: {rendered}"
    );
    assert!(
        !rendered.contains("Full child report lives in the child transcript."),
        "the detailed child report was duplicated in the parent: {rendered}"
    );
    assert_eq!(
        state
            .screen()
            .transcript()
            .cemented()
            .iter()
            .filter(|item| matches!(item.content, LiveContent::ChildOutcome { .. }))
            .count(),
        1
    );
    let compact_receipts = state
        .screen()
        .transcript()
        .cemented()
        .iter()
        .filter(|item| matches!(item.content, LiveContent::ActivityReceipt(_)))
        .collect::<Vec<_>>();
    assert!(
        !compact_receipts.is_empty(),
        "the compact activity was not settled"
    );
    assert!(
        compact_receipts
            .iter()
            .all(|item| !item.is_expandable_tool()),
        "successful child bookkeeping should not consume an /expand ordinal: {compact_receipts:?}"
    );
}

#[test]
fn delivered_completion_count_is_hidden_while_retry_warnings_stay_visible() {
    let mut state = UiState::new(test_registry());
    state.start_session("root");
    state.screen_mut().set_input("wait for review");
    state.reduce(UiEvent::Key(Key::Enter));
    reduce_agent(
        &mut state,
        AgentEvent::Progress(
            "Added 1 spawned completion notice(s) to conversation history. \
             Could not confirm delivery for 2 completion notice slot(s); malformed or unconfirmed slots will be retried. \
             More pending completion notices remain and will be checked at the next request boundary."
                .to_string(),
        ),
    );

    let rendered = ui_state_frame(&state, 100, 24);
    assert!(!rendered.contains("Added 1 spawned"), "{rendered}");
    assert!(
        rendered.contains("Could not confirm delivery for 2 completion notice slot(s)"),
        "{rendered}"
    );
    assert!(
        rendered.contains("More pending completion notices remain"),
        "{rendered}"
    );
    assert!(state.screen().turn().is_busy());
}

#[test]
fn selected_child_band_keeps_identity_and_cancel_access_without_activity_counters() {
    let id = SubagentId::try_from(format!("sa_{:032x}", 41)).unwrap();
    let mut screen = Screen::new();
    screen.start_session("root");
    screen.on_subagent_event(
        id.clone(),
        1,
        SubagentEvent::Spawned {
            snapshot: SubagentSnapshot {
                id,
                ordinal: 1,
                agent: "reviewer".into(),
                title: "Review parser ownership".into(),
                mode: SubagentMode::Spawn,
                status: SubagentStatus::Working,
            },
            occurrence: ToolCallOccurrence {
                parent_session_id: "root".into(),
                issuing_message_id: MessageId::from(1),
                call_id: ToolCallId::from("delegate-review"),
            },
            model: "test/model".into(),
            child_session_id: "review-session".into(),
        },
    );
    assert!(screen.cycle_subagent_selection(true).is_some());

    let wide = view::layout(&screen, 120, 24, &Theme::dark());
    let wide_band = wide
        .lines
        .iter()
        .filter(|line| line.region == Region::StateBand)
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        wide_band.contains("#1 reviewer · Working · Review parser ownership"),
        "child identity is hard to scan: {wide_band}"
    );
    assert!(wide_band.contains("Esc cancel"), "{wide_band}");
    assert!(!wide_band.contains("Ctrl+o inspect"), "{wide_band}");
    assert!(!wide_band.contains("Alt+o open"), "{wide_band}");
    assert!(!wide_band.contains("tokens"), "{wide_band}");
    assert!(!wide_band.contains("tools"), "{wide_band}");
    assert!(!wide_band.contains("0s"), "{wide_band}");

    let narrow = view::layout(&screen, 72, 24, &Theme::dark());
    let narrow_band = narrow
        .lines
        .iter()
        .filter(|line| line.region == Region::StateBand)
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        narrow_band.contains("#1 reviewer · Working"),
        "narrow child row lost the role or state: {narrow_band}"
    );
    assert!(narrow_band.contains("Esc cancel"), "{narrow_band}");
    assert!(!narrow_band.contains("Ctrl+o inspect"), "{narrow_band}");
    assert!(!narrow_band.contains("Alt+o open"), "{narrow_band}");
}

#[test]
fn children_wait_is_dropped_at_turn_completion_instead_of_cemented() {
    let mut screen = Screen::new();
    screen.set_input("complete after child results");
    assert!(screen.submit_input().is_some());
    screen.on_event(AgentEvent::TextChunk(
        "The answer was already visible.".to_string(),
    ));
    screen.on_event(AgentEvent::ChildrenWaitStarted);

    assert!(matches!(
        screen.transcript().live(),
        LiveContent::WaitingChildren
    ));
    assert!(screen.transcript().cemented().iter().any(|item| {
        matches!(&item.content, LiveContent::Markdown(text) if text == "The answer was already visible.")
    }));

    screen.on_event(AgentEvent::PromptTurnComplete {
        response: "The answer was already visible.".to_string(),
    });

    assert!(
        screen
            .transcript()
            .cemented()
            .iter()
            .all(|item| !matches!(item.content, LiveContent::WaitingChildren))
    );
    assert_eq!(screen.transcript().live(), &LiveContent::Empty);
}

// At 38×14, an expanded child used to append its full panel after the root
// transcript and push the composer below the viewport. The panel now spends
// only rows left after the root, selected cancel target, and composer.
#[test]
fn expanded_child_inspection_preserves_short_viewport_composer_and_root() {
    let mut screen = Screen::new();
    screen.start_session("repaint-root");
    screen.on_event(AgentEvent::TextChunk(
        "root-content-fidelity remains durable\nroot line two remains durable\nroot line three remains durable\nroot line four remains durable".to_string(),
    ));
    let mut fixture = Fixture::default();
    apply(&mut screen, &Step::ExpandChild, 0, &mut fixture);
    assert!(screen.expanded_subagent_child().is_some());
    let child_id = SubagentId::try_from(format!("sa_{:032x}", 7)).unwrap();
    for index in 0..8 {
        screen.on_subagent_event(
            child_id.clone(),
            1,
            SubagentEvent::Inner(Box::new(AgentEvent::Notice(format!("child note {index}")))),
        );
    }

    let cemented_before_layout = screen.transcript().cemented().len();
    let frame = view::normalize(&mut screen, &Theme::dark(), 38, 14);
    let live_rows = frame
        .lines
        .iter()
        .filter(|line| line.region != Region::Cement)
        .count();
    let rendered = frame
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    let panel_start = frame
        .lines
        .iter()
        .position(|line| line.region == Region::Live && line.plain_text().contains("↳ Child #1"));
    let child_panel_rows = panel_start.map_or(0, |start| {
        frame.lines[start..]
            .iter()
            .take_while(|line| line.region == Region::Live)
            .count()
    });

    assert!(
        frame.caret.is_some(),
        "the composer caret remains available"
    );
    assert!(
        frame
            .lines
            .iter()
            .any(|line| line.region == Region::InputContent),
        "the composer content remains visible"
    );
    assert!(
        frame.lines.iter().any(|line| {
            line.region == Region::StateBand && line.plain_text().contains("Esc cancel")
        }),
        "the selected child remains visible as a cancel target"
    );
    assert!(live_rows <= 14, "expanded live layout has {live_rows} rows");
    assert!(child_panel_rows <= 10, "panel rows: {child_panel_rows}");
    assert!(
        rendered.contains("root-content-fidelity remains durable"),
        "the root's in-progress Markdown remains visible: {rendered}"
    );
    assert!(
        screen.transcript().cemented().iter().any(|item| {
            matches!(&item.content, LiveContent::Markdown(text) if text.contains("root-content-fidelity remains durable"))
        }) || matches!(
            screen.transcript().live(),
            LiveContent::Markdown(text) if text.contains("root-content-fidelity remains durable")
        ),
        "layout chrome must not rewrite root Markdown"
    );
    assert_eq!(screen.transcript().cemented().len(), cemented_before_layout);
    assert!(
        !frame.cement_live,
        "panel height must not cement root content"
    );
}

fn assert_frame_fits_terminal(screen: &Screen, terminal_width: u16) {
    let content_width =
        inline_content_width(terminal_width).expect("test terminal has usable content width");
    let frame = view::layout(screen, content_width, 24, &Theme::dark());
    for line in &frame.lines {
        let text = line.plain_text();
        assert!(
            UnicodeWidthStr::width(text.as_str()) < terminal_width as usize,
            "picker line reached the final terminal column: {text:?}"
        );
    }
}

/// A full-height command palette can push the existing transcript into native
/// scrollback. Closing it must rebuild the canonical history before restoring
/// the shorter state-band tail, or the transcript reappears below a blank
/// band and looks like the palette left a gap behind.
#[test]
fn palette_open_close_restores_transcript_after_full_height_surface() {
    let mut screen = Screen::new();
    screen.set_activity_detail(ActivityDetail::Compact);
    screen.set_input("build breakout");
    assert!(screen.submit_input().is_some());
    screen.turn_mut().set_tick(18);
    screen.on_event(AgentEvent::ToolStarted {
        id: "edit-breakout".into(),
        name: "edit_file".into(),
        args: r#"{"absolute_path":"breakout.html"}"#.into(),
    });
    screen.on_event(AgentEvent::ToolResult {
        id: "edit-breakout".into(),
        name: "edit_file".into(),
        output: "ok".into(),
        status: ToolStatus::Ok,
    });
    screen.on_event(AgentEvent::ReasoningChunk(
        "Now I will add the debug controller. ".into(),
    ));

    let size = Size::new(80, 24);
    let compiler = FrameCompiler::new(Theme::dark());
    // The real renderer starts at the shell's current cursor. A full-height
    // palette consumes that main-buffer anchor, so closing it must not leave
    // the restored transcript stranded below the old shell floor.
    let mut driver = FrameDriver::with_viewport(
        VirtualTerminal::new(size.width, size.height),
        size,
        Position::new(0, 2),
    );
    let mut previous = RenderFrame::default();
    let baseline = view::layout(&screen, size.width - 1, size.height, compiler.theme());
    let baseline = compiler.compile_layout(baseline, size);
    driver.render(&baseline, &previous).unwrap().expect_drawn();
    previous = baseline;

    screen.set_input("/");
    let open = view::layout(&screen, size.width - 1, size.height, &Theme::dark());
    let open = compiler.compile_layout(open, size);
    driver.render(&open, &previous).unwrap().expect_drawn();
    previous = open;
    screen.palette_dismiss();
    let closed = view::layout(&screen, size.width - 1, size.height, &Theme::dark());
    let closed = compiler.compile_layout(closed, size);
    driver.render(&closed, &previous).unwrap().expect_drawn();
    let visible = driver.backend().visible_lines();
    assert!(
        visible[0].contains("build breakout"),
        "closing the palette left the transcript below a blank band: {visible:?}"
    );
    assert!(
        visible
            .iter()
            .any(|line| line.contains("Edited  breakout.html")),
        "closing the palette lost the tool receipt: {visible:?}"
    );
}

/// A blank cement row covered by a palette, then the row after it appended
/// into the band above that palette: the append scrolls, the blank row is not
/// in the band to be scrolled with it, and native scrollback ends up holding
/// the rows either side of it with nothing between. Scrollback is append-only,
/// so the close cannot repair that — it restored from an offset that no longer
/// described what was there and drew `a` a second time.
///
/// Found by the sweep (seed `044926bf…`, width 12, height 26, Zen, verbose).
/// The driver now repaints the band instead of scrolling it while an overlay is
/// up, so nothing is evicted past a covered row.
#[test]
fn cement_under_a_palette_does_not_bank_past_the_rows_it_covers() {
    let size = Size::new(12, 26);
    let content_width = inline_content_width(size.width).expect("width has usable content");
    let mut screen = Screen::new();
    screen.set_layout(crate::ui::screen::statusline::UiLayout::Zen);
    screen.set_activity_detail(ActivityDetail::Verbose);
    let compiler = FrameCompiler::new(Theme::dark());
    let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
    let mut previous = RenderFrame::default();
    let mut fixture = crate::ui::test_utils::Fixture::default();
    let steps = [
        crate::ui::test_utils::Step::ToolOk,
        crate::ui::test_utils::Step::Text("a".into()),
        crate::ui::test_utils::Step::OpenPicker(crate::ui::test_utils::PickerSurface::Palette),
        crate::ui::test_utils::Step::Reason(String::new()),
        crate::ui::test_utils::Step::Pop,
    ];
    let mut scrollback: Vec<String> = Vec::new();
    for (seq, step) in steps.iter().enumerate() {
        crate::ui::test_utils::apply(&mut screen, step, seq, &mut fixture);
        let frame = compiler.compile_layout(
            view::normalize(&mut screen, compiler.theme(), content_width, size.height),
            size,
        );
        driver
            .render(&frame, &previous)
            .expect("virtual terminal render")
            .expect_drawn();
        let current = driver.backend().scrollback_lines();
        assert!(
            current.starts_with(scrollback.as_slice()),
            "scrollback was rewritten after {step:?}:\n prev={scrollback:?}\n cur={current:?}"
        );
        scrollback = current;
        previous = frame;
    }

    let observed: Vec<String> = driver
        .backend()
        .scrollback_lines()
        .into_iter()
        .chain(driver.backend().visible_lines())
        .map(|row| row.trim_end().to_string())
        .filter(|row| !row.is_empty())
        .collect();
    assert_eq!(
        observed.iter().filter(|row| row.as_str() == "a").count(),
        1,
        "the palette close drew the cemented row twice: {observed:?}"
    );
}

/// Manual repro: a large `write_file` call streams its file body as hidden
/// tool arguments. Before that body finished, the transcript retained the
/// preceding model state and looked hung; only the terminal `Wrote` receipt
/// appeared. The provider/runner integration test proves the event crosses
/// that boundary; this seed drives the production screen event entrypoint and
/// guards the visible `Preparing → Writing` transition.
#[test]
fn a_file_call_is_visible_while_its_arguments_are_still_streaming() {
    let mut screen = Screen::new();
    screen.set_activity_detail(ActivityDetail::Compact);
    screen.set_input("build the browser shell");
    assert_eq!(
        screen.submit_input().as_deref(),
        Some("build the browser shell")
    );

    screen.on_event(AgentEvent::ToolCallPreparing {
        name: "write_file".into(),
        args_bytes: 1_742,
    });
    let preparing = view::layout(&screen, 80, 24, &Theme::dark())
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        preparing.contains("Preparing write · 1.7 KB · 0s"),
        "streaming file arguments were invisible: {preparing:?}"
    );
    assert!(
        !preparing.contains("Writing src/app.html"),
        "the UI claimed execution before ToolStarted: {preparing:?}"
    );

    screen.on_event(AgentEvent::ToolStarted {
        id: "write-browser-shell".into(),
        name: "write_file".into(),
        args: r#"{"absolute_path":"src/app.html","content":"<main/>"}"#.into(),
    });
    let writing = view::layout(&screen, 80, 24, &Theme::dark())
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        writing.contains("Writing src/app.html"),
        "real tool execution did not replace preparation: {writing:?}"
    );
    assert!(
        !writing.contains("Preparing write"),
        "preparation leaked past ToolStarted: {writing:?}"
    );
}

/// Drafts arrive on a one-second heartbeat, so the preparation row is rebuilt
/// many times over one call. Two things must survive that: the byte meter has
/// to follow the newest draft, and the elapsed clock has to stay anchored to
/// the *first* one. Anchoring it to the turn or to the phase instead would
/// count the reasoning that preceded the call, and rebuilding the payload each
/// heartbeat would pin it at zero — so this drives the real event entrypoint
/// across several ticks and asserts what the row actually said.
#[test]
fn a_streaming_file_call_grows_its_meter_and_keeps_its_own_clock() {
    let mut screen = Screen::new();
    screen.set_activity_detail(ActivityDetail::Compact);
    screen.set_input("build the browser shell");
    assert!(screen.submit_input().is_some());

    // Reasoning first: it moves the phase clock the preparation must not adopt.
    screen.turn_mut().set_tick(100);
    screen.on_event(AgentEvent::ReasoningChunk("Drafting the file.".into()));

    // Repaint ticks are 80ms, so tick 150 → 175 is two seconds of streaming.
    screen.turn_mut().set_tick(150);
    screen.on_event(AgentEvent::ToolCallPreparing {
        name: "write_file".into(),
        args_bytes: 400,
    });
    screen.turn_mut().set_tick(163);
    screen.on_event(AgentEvent::ToolCallPreparing {
        name: "write_file".into(),
        args_bytes: 1_742,
    });
    screen.turn_mut().set_tick(175);

    let row = |screen: &Screen| {
        view::layout(screen, 80, 24, &Theme::dark())
            .lines
            .iter()
            .map(|line| line.plain_text())
            .find(|line| line.contains("Preparing "))
            .unwrap_or_else(|| {
                panic!(
                    "no preparation row: {:#?}",
                    view::layout(screen, 80, 24, &Theme::dark())
                        .lines
                        .iter()
                        .map(|line| line.plain_text())
                        .collect::<Vec<_>>()
                )
            })
    };
    assert!(
        row(&screen).contains("Preparing write · 1.7 KB · 2s"),
        "the meter or the clock did not follow the stream: {:?}",
        row(&screen)
    );

    // A second call in the same batch is a new preparation, not a continuation
    // of the first: its clock restarts even though the turn's has not.
    screen.turn_mut().set_tick(200);
    screen.on_event(AgentEvent::ToolCallPreparing {
        name: "edit_file".into(),
        args_bytes: 90,
    });
    screen.turn_mut().set_tick(213);
    assert!(
        row(&screen).contains("Preparing edit · 90 B · 1s"),
        "a new tool inherited the previous call's clock: {:?}",
        row(&screen)
    );
}

/// When the optional state band is enabled, the activity rail owns the same
/// pre-tool phase that it owns without the band. The band must yield rather
/// than duplicate tool preparation.
#[test]
fn state_band_keeps_file_call_preparation_visible() {
    let mut screen = Screen::new();
    screen.set_activity_detail(ActivityDetail::Compact);
    screen.set_input("build the browser shell");
    assert_eq!(
        screen.submit_input().as_deref(),
        Some("build the browser shell")
    );
    screen.on_event(AgentEvent::ToolCallPreparing {
        name: "write_file".into(),
        args_bytes: 1_742,
    });

    let frame = view::layout(&screen, 80, 24, &Theme::dark());
    let state_band = frame
        .lines
        .iter()
        .filter(|line| line.region == Region::StateBand)
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        state_band.is_empty(),
        "state band duplicated tool preparation: {state_band:?}"
    );
    assert!(
        frame
            .lines
            .iter()
            .filter(|line| line.region == Region::Live)
            .any(|line| line.plain_text().contains("Preparing write · 1.7 KB · 0s")),
        "activity rail hid the preparation phase: {frame:?}"
    );
}

/// The pre-execution receipt is volatile. Escape must replace it immediately
/// and cancellation confirmation must not resurrect it from compact activity
/// state after the actor becomes idle.
#[test]
fn cancelling_file_argument_assembly_clears_the_preparation_receipt() {
    let mut screen = Screen::new();
    screen.set_activity_detail(ActivityDetail::Compact);
    screen.set_input("build the browser shell");
    assert_eq!(
        screen.submit_input().as_deref(),
        Some("build the browser shell")
    );
    screen.on_event(AgentEvent::ToolCallPreparing {
        name: "write_file".into(),
        args_bytes: 1_742,
    });

    screen.begin_cancel();
    screen.on_event(AgentEvent::PromptTurnCancelled);

    let rendered = view::layout(&screen, 80, 24, &Theme::dark())
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !rendered.contains("Preparing write"),
        "cancelled preparation remained live: {rendered:?}"
    );
    assert!(
        rendered.contains("Interrupted"),
        "missing cancel receipt: {rendered:?}"
    );
    assert!(!screen.turn().is_busy());
}

/// The grouped palette adds headers only at render time. This seed drives the
/// reducer across the last session row and the first configure row, then
/// enters `/yolo`; a renderer-index implementation dispatches the row above
/// it instead of the selected candidate.
#[test]
fn palette_group_headers_do_not_shift_reducer_selection() {
    let mut state = UiState::new(test_registry());
    state.screen_mut().set_input("/");
    for _ in 0..16 {
        state.reduce(UiEvent::Key(Key::Down));
    }

    assert_eq!(
        state.reduce(UiEvent::Key(Key::Enter)),
        vec![UiEffect::SetAutoApprove(true)]
    );
}

/// The combined picker chrome makes the root slash palette taller than a
/// 24-row terminal. Its next filtered frame fits, but the predecessor was
/// clipped, so a relative rewind cannot describe its physical placement. Route
/// that transition through the absolute driver path; the tmux seed below proves
/// the native-scrollback consequence on a real terminal.
#[test]
fn filtering_an_overflowing_palette_uses_an_absolute_repaint() {
    fn render(
        state: &mut UiState,
        compiler: &FrameCompiler,
        driver: &mut FrameDriver<VirtualTerminal>,
        previous: &mut RenderFrame,
        size: Size,
    ) {
        let layout = state.render_frame(compiler.theme(), size.width, size.height);
        let frame = compiler.compile_layout(layout, size);
        driver.render(&frame, previous).unwrap().expect_drawn();
        *previous = frame;
    }

    let size = Size::new(120, 24);
    let registry = test_registry();
    let mut state = UiState::new(registry);
    state.start_session("palette-filter");

    let compiler = FrameCompiler::new(Theme::dark());
    let mut driver = FrameDriver::with_viewport(
        VirtualTerminal::new(size.width, size.height),
        size,
        Position::new(0, 0),
    );
    let mut previous = RenderFrame::default();

    render(&mut state, &compiler, &mut driver, &mut previous, size);
    state.reduce(UiEvent::Key(Key::Char('/')));
    render(&mut state, &compiler, &mut driver, &mut previous, size);
    driver.backend_mut().start_recording();
    state.reduce(UiEvent::Key(Key::Char('m')));
    render(&mut state, &compiler, &mut driver, &mut previous, size);

    let operations = driver.backend_mut().drain_last();
    assert!(
        operations
            .iter()
            .any(|operation| matches!(operation, TermOp::MoveTo { .. })),
        "the clipped-to-fitting transition did not use absolute coordinates: {operations:?}"
    );
    assert!(
        !operations
            .iter()
            .any(|operation| matches!(operation, TermOp::MoveUp(_))),
        "the clipped predecessor was rewound relatively: {operations:?}"
    );
}

/// The busy palette may explain why `/resume` is refused, but that row cannot
/// open a second stage. Its availability marker must not be followed by the
/// affordance used by commands that can open one.
#[test]
fn refused_palette_rows_do_not_advertise_a_second_stage() {
    let registry = test_registry();
    let mut screen = Screen::new();
    screen.set_input_with_registry("work in progress", &registry);
    assert_eq!(screen.submit_input().as_deref(), Some("work in progress"));
    screen.set_input_with_registry("/", &registry);

    let rows = view::layout_with_registry(&screen, 80, 24, &Theme::dark(), &registry)
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>();
    let resume = rows
        .iter()
        .find(|row| row.contains("resume"))
        .expect("busy palette renders the refused resume row");
    assert!(resume.contains("unavailable while a turn is running  ✕"));
    assert!(
        !resume.contains("▸"),
        "refused row advertised an affordance: {resume:?}"
    );
    assert!(
        rows.iter().any(|row| row.starts_with("› context")),
        "busy palette did not select the first available row: {rows:?}"
    );
}

/// `›` says which row Enter will act on; `▸` says that the chosen command
/// opens a second stage. The grouped palette used `▸` for both before the
/// unified vocabulary existed, so a row such as `/resume` read like two
/// unrelated affordances rather than one selection plus one transition.
#[test]
fn unified_palette_keeps_selection_and_second_stage_glyphs_distinct() {
    let registry = test_registry();
    let mut screen = Screen::new();
    screen.set_input_with_registry("/resume", &registry);

    let rows = view::layout_with_registry(&screen, 80, 24, &Theme::dark(), &registry)
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>();
    let resume = rows
        .iter()
        .find(|row| row.starts_with("› resume"))
        .expect("the filtered palette renders /resume");
    assert!(
        resume.ends_with('▸'),
        "the stage affordance must remain trailing: {resume:?}"
    );
    assert!(
        !resume.contains("▸ resume"),
        "the stage affordance was reused as the selection marker: {resume:?}"
    );
}

/// Found when the expanded repaint sweep opened `/permissions` at ten columns:
/// picker titles were styled spans and bypassed the row truncation path, so a
/// live overlay wrote well past the terminal's final column. The model keeps
/// its tabs and thinking control locally, so exercise those alongside the
/// shared title under the experiment gate.
#[test]
fn picker_chrome_never_reaches_the_wrap_pending_column() {
    use pluto_engine::config::{CapabilityEvidence, ModelDescriptor};

    let mut permissions = Screen::new();
    permissions.open_permissions_picker(vec![crate::ui::permissions_picker::GrantChoice::new(
        "grant-1",
        "bash",
        "cargo test",
        true,
        None,
        "7h",
    )]);
    assert_frame_fits_terminal(&permissions, 10);

    let mut model = Screen::new();
    let models = std::collections::BTreeMap::from([(
        "narrow/model".to_string(),
        ModelDescriptor {
            id: "narrow/model".to_string(),
            provider: "narrow".to_string(),
            wire_model: "model".to_string(),
            display_name: Some("Narrow model".to_string()),
            tool_support: CapabilityEvidence::Supported,
            ..Default::default()
        },
    )]);
    model.set_model_catalog(&models);
    model.open_model_picker();
    assert_frame_fits_terminal(&model, 10);
}

/// Found when the expanded repaint sweep opened the legacy model picker at ten
/// columns. Its title was emitted as unbounded styled spans, so the off path
/// reached the terminal's wrap-pending column even though model rows were
/// already truncated. The experiment selects chrome, not whether the picker
/// is a live region; both renderers must satisfy the same width invariant.
#[test]
fn legacy_model_picker_title_never_reaches_the_wrap_pending_column() {
    use pluto_engine::config::{CapabilityEvidence, ModelDescriptor};

    let mut model = Screen::new();
    let models = std::collections::BTreeMap::from([(
        "legacy/narrow-model".to_string(),
        ModelDescriptor {
            id: "legacy/narrow-model".to_string(),
            provider: "legacy".to_string(),
            wire_model: "narrow-model".to_string(),
            display_name: Some("Legacy narrow model".to_string()),
            tool_support: CapabilityEvidence::Supported,
            ..Default::default()
        },
    )]);
    model.set_model_catalog(&models);
    model.open_model_picker();

    assert_frame_fits_terminal(&model, 10);
}

/// The first ungated sweep failure was the legacy permissions picker at ten
/// columns. Its generated proptest seed was incorrectly deleted when the step
/// was gated; preserve the direct reproduction now that both render paths are
/// in the sweep.
#[test]
fn legacy_permissions_picker_title_never_reaches_the_wrap_pending_column() {
    let mut permissions = Screen::new();
    permissions.open_permissions_picker(vec![crate::ui::permissions_picker::GrantChoice::new(
        "legacy-grant",
        "bash",
        "cargo test",
        true,
        None,
        "7h",
    )]);

    assert_frame_fits_terminal(&permissions, 10);
}

/// Compact reasoning becomes one duration receipt before answer text arrives.
/// The receipt is the compact substitute for the hidden reasoning body.
#[test]
fn compact_reasoning_becomes_one_thought_receipt() {
    let mut screen = Screen::new();
    screen.set_activity_detail(crate::ui::transcript::ActivityDetail::Compact);
    screen.set_model("anthropic/claude-opus-5".into());
    screen.set_input("inspect the change");
    assert_eq!(screen.submit_input().as_deref(), Some("inspect the change"));

    screen.turn_mut().set_tick(20);
    screen.on_event(AgentEvent::ReasoningChunk(
        "I inspected the reducer and found the duplicate thought.".into(),
    ));
    screen.turn_mut().set_tick(32);
    screen.on_event(AgentEvent::TextChunk("The answer is ready.".into()));

    let frame = view::layout(&screen, 80, 24, &Theme::dark());
    let rows = frame
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>();
    let rendered = rows.join("\n");
    assert_eq!(
        rows.iter()
            .filter(|line| line.contains("▸ thought for"))
            .count(),
        1,
        "thought receipt was not rendered exactly once: {rendered:?}"
    );
    assert!(
        !rendered.contains("I inspected the reducer"),
        "raw reasoning was rendered after collapse: {rendered:?}"
    );
    assert!(
        rendered.contains("The answer is ready."),
        "answer disappeared after reasoning collapse: {rendered:?}"
    );
}

#[test]
fn verbose_reasoning_remains_visible_when_answer_text_begins() {
    let mut screen = Screen::new();
    screen.set_activity_detail(crate::ui::transcript::ActivityDetail::Verbose);
    screen.set_input("inspect the change");
    assert!(screen.submit_input().is_some());
    screen.on_event(AgentEvent::ReasoningChunk(
        "I inspected the reducer and found the boundary.".into(),
    ));
    screen.on_event(AgentEvent::TextChunk("The answer is ready.".into()));

    let rendered = view::layout(&screen, 80, 24, &Theme::dark())
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("I inspected the reducer"), "{rendered:?}");
    assert!(rendered.contains("The answer is ready."), "{rendered:?}");
    assert!(!rendered.contains("thought for"), "{rendered:?}");
}

/// Found by rendering the approval prompt at widths no test had used: the
/// heading, the action rows, and the hint line were all pushed unbounded,
/// while the command and reason lines beside them were wrapped.
///
/// The hint line is 41 columns at five actions, so **every pane narrower
/// than 42** wrote the terminal's final column — the wrap-pending state a
/// later resize turns into volatile rows reflowed into native scrollback. The
/// repaint sweep asserts that property, but its step strategy never opens an
/// approval, so the palette sits outside everything that checks it.
///
/// Guards the widths, not the strings: the action labels will change again.
#[test]
fn the_approval_palette_fits_every_narrow_pane() {
    use pluto_tui::geometry::inline_content_width;
    use unicode_width::UnicodeWidthStr;

    let call = |id: &str| pluto_engine::agent::ApprovalCall {
        id: id.to_string(),
        name: "bash".to_string(),
        args: r#"{"command":"cargo test --workspace","cwd":"/tmp/a/very/long/path"}"#.to_string(),
        reason: pluto_engine::tools::ApprovalReason::ExplicitHostRequest,
    };

    // Both batch shapes: the heading is the one row whose width depends on
    // the call count, and the plural "Run these commands?" is two columns
    // wider than the singular. A seed built from one call renders only the
    // shorter of the two and lets an unbounded heading through.
    for calls in [vec![call("c1")], vec![call("c1"), call("c2")]] {
        let mut screen = Screen::new();
        screen.on_event(AgentEvent::ApprovalRequested {
            issuing_message_id: pluto_engine::history::MessageId::from(1),
            request_id: "seed-narrow".to_string(),
            calls,
        });

        // Every selection, because the marker moves between rows of
        // different lengths and only the selected row carries it.
        for _ in 0..crate::ui::modal::approval::ApprovalAction::COUNT {
            for terminal_width in 20u16..=80 {
                let content_width = inline_content_width(terminal_width).expect("at least 20 wide");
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
    use crate::ui::modal::approval::ApprovalAction;

    let mut screen = Screen::new();
    screen.on_event(AgentEvent::ApprovalRequested {
        issuing_message_id: pluto_engine::history::MessageId::from(1),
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
    screen.set_input("explain the change");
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
    // Verbose mode keeps the reasoning body when answer text begins.
    assert!(
        rendered.contains("I inspected the reducer."),
        "the interrupted turn lost its reasoning: {rendered:?}"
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
    assert!(!screen.turn().is_busy());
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
    screen.set_activity_detail(crate::ui::transcript::ActivityDetail::Compact);
    screen.set_input("read both call sites");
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

/// Found by the sweep, not by a user: `[ToolStart(0), Text("a"),
/// ToolSettle(0, false)]` at 10x4 in compact.
///
/// A text chunk arriving while a call is in flight cements the activity
/// segment the call's rail row lives in. Cement is never revised, so when the
/// result lands the row cannot be updated in place — and re-creating it in a
/// fresh rail is what rendered the same call twice. `on_tool_result` drops the
/// update instead, guarded by membership in `railed`.
///
/// The seed exists because deleting that guard fails the sweep while **every**
/// other named seed passes: the sibling seed above reaches the same defect
/// through `begin_cancel`, which is a different arm. A streamed answer
/// interleaved with a tool call is the ordinary case, and nothing guarded it.
#[test]
fn a_result_after_a_text_chunk_cemented_its_rail_renders_once() {
    let mut screen = Screen::new();
    screen.set_activity_detail(crate::ui::transcript::ActivityDetail::Compact);
    screen.set_input("read the fsm");
    screen.submit_input();
    screen.on_event(AgentEvent::ToolStarted {
        id: "t-1".into(),
        name: "read_file".into(),
        args: r#"{"path":"fsm.rs"}"#.into(),
    });
    // Cements the rail out from under the call still in flight.
    screen.on_event(AgentEvent::TextChunk("Looking at it now.".into()));
    screen.on_event(AgentEvent::ToolResult {
        id: "t-1".into(),
        name: "read_file".into(),
        output: "ok".into(),
        status: ToolStatus::Ok,
    });

    let rows = screen.transcript().rail_rows();
    let occupied = rows.iter().filter(|(id, _)| id == "t-1").count();
    assert_eq!(occupied, 1, "t-1 occupies {occupied} rail rows: {rows:?}");

    let frame = view::layout(&screen, 80, 24, &Theme::dark());
    let rendered = frame
        .lines
        .iter()
        .map(|line| line.plain_text())
        .filter(|line| line.contains("fsm.rs"))
        .count();
    assert_eq!(
        rendered,
        1,
        "the call rendered {rendered} times: {:?}",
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
    screen.set_activity_detail(crate::ui::transcript::ActivityDetail::Compact);

    let long_command = r#"for url in \
  "https://raw.githubusercontent.com/anomalyco/opencode/main/packages/opencode/src/permission/index.ts" \
  "https://raw.githubusercontent.com/anomalyco/opencode/main/packages/opencode/src/session/storage.ts" \
  "https://raw.githubusercontent.com/anomalyco/opencode/main/packages/opencode/src/session/message.ts" \
  "https://raw.githubusercontent.com/anomalyco/opencode/main/packages/opencode/src/tool/bash.ts" \
  "https://raw.githubusercontent.com/anomalyco/opencode/main/packages/opencode/src/project/state.ts" \
  ; do echo "=== $url ==="; curl -fsSL --max-time 20 "$url" 2>&1 | head -80; echo; done"#;
    screen.on_event(AgentEvent::ApprovalRequested {
        issuing_message_id: pluto_engine::history::MessageId::from(1),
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
        let content_width = inline_content_width(size.width).expect("fixture has content width");
        let frame = compiler.compile_layout(
            view::normalize(screen, compiler.theme(), content_width, size.height),
            size,
        );
        driver.render(&frame, previous).unwrap().expect_drawn();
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
    assert!(
        screen.select_approval(crate::ui::modal::approval::ApprovalAction::AllowSession.index())
    );
    assert!(screen.confirm_approval().is_some());
    render_next(&mut screen, &compiler, &mut driver, &mut previous, size);

    screen.on_event(AgentEvent::ToolBatch {
        issuing_message_id: 1.into(),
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
            "╭─ Working · 1 tool"
        } else {
            match index {
                1 => "╭─ Working · 2 tools",
                2 => "╭─ Working · 3 tools",
                _ => unreachable!(),
            }
        };
        assert_eq!(
            visible
                .iter()
                .filter(|row| row.starts_with("╭─ Working ·"))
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

/// A convergence stop must not read as a resource limit the user should raise.
///
/// Every other dimension names a resource that ran out, and the obvious next
/// move is to configure more of it. This one is the opposite: no resource ran
/// out, and raising anything would only buy more of the same repetition. The
/// wording is the whole feature here — a message saying "limit of 12" without
/// saying 12 *of what* would send the user to the config file.
///
/// Written against the notice this shipped as; a budget stop now renders as a
/// terminal block, so the assertions below follow the block's vocabulary while
/// guarding the same three claims: name the repetition, name no resource, and
/// state the recovery.
#[test]
fn a_no_progress_stop_explains_repetition_rather_than_naming_a_resource() {
    let mut screen = Screen::new();
    screen.set_input("finish the refactor");
    screen.submit_input();
    screen.on_text_chunk("Checking the file again.".into());

    screen.on_event(AgentEvent::BudgetExhausted {
        kind: pluto_engine::agent::BudgetKind::NoProgress,
        limit: 12,
        usage: pluto_engine::agent::BudgetUsage {
            model_requests: 140,
            active_millis: 900_000,
            tool_calls: 142,
            reported_input_tokens: 53_800_000,
            reported_output_tokens: 120_000,
            cached_input_tokens: 0,
            cache_write_tokens: 0,
        },
    });

    let frame = view::layout(&screen, 80, 24, &Theme::dark());
    let rendered = frame
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    // Collapsed, because the notice wraps at the frame width and an assertion
    // spanning a wrap point tests the layout rather than the wording.
    let flowed = rendered.split_whitespace().collect::<Vec<_>>().join(" ");

    assert!(
        flowed.contains("without a new successful tool call"),
        "the notice must say what was missing, not what ran out: {rendered:?}"
    );
    assert!(
        flowed.contains("STOPPED · no progress"),
        "the actionable fact is repetition: {rendered:?}"
    );
    assert!(
        flowed.contains("send a follow-up to continue"),
        "a convergence stop is still recoverable: {rendered:?}"
    );
    // No resource is named, because none ran out.
    assert!(
        !flowed.contains("limit of"),
        "a convergence stop must not read as a raisable limit: {rendered:?}"
    );
    assert!(
        !screen.turn().is_busy(),
        "the screen is still busy after a terminal event"
    );
    assert!(
        rendered.contains("│ ❯"),
        "the composer must come back: {rendered:?}"
    );
}

/// Budget exhaustion is terminal but not a failure. The seed guards the
/// whole contract in one place: the transcript survives, a tool that never
/// reported a result stops rendering as running, the approval state is
/// cleared, and the composer comes back editable.
#[test]
fn budget_exhaustion_ends_the_turn_without_losing_the_transcript() {
    let mut screen = Screen::new();
    screen.set_input("audit the call sites");
    screen.submit_input();
    screen.on_text_chunk("Found them, rewriting now.".into());
    screen.on_event(AgentEvent::ToolStarted {
        id: "never-finishes".into(),
        name: "bash".into(),
        args: r#"{"command":"cargo build"}"#.into(),
    });
    assert!(screen.turn().is_busy());

    screen.on_event(AgentEvent::BudgetExhausted {
        kind: pluto_engine::agent::BudgetKind::ActiveTime,
        limit: 14_400,
        usage: pluto_engine::agent::BudgetUsage {
            model_requests: 120,
            active_millis: 14_400_000,
            tool_calls: 300,
            reported_input_tokens: 0,
            reported_output_tokens: 0,
            cached_input_tokens: 0,
            cache_write_tokens: 0,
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
        rendered.contains("reached 4h of active time"),
        "the block must name the dimension and limit: {rendered:?}"
    );
    assert!(
        rendered.contains("send a follow-up to continue"),
        "the block must say how to continue: {rendered:?}"
    );
    assert!(
        rendered.contains("│ ❯"),
        "exhaustion did not restore the composer: {rendered:?}"
    );
    assert!(
        !screen.turn().is_busy(),
        "the screen is still busy after a terminal event"
    );
}

/// A budget *warning* is not terminal. Clearing busy state here would hand
/// the composer back while the engine is still streaming.
#[test]
fn a_budget_warning_leaves_the_turn_running() {
    let mut screen = Screen::new();
    screen.set_input("keep going");
    screen.submit_input();
    screen.on_text_chunk("Working.".into());

    screen.on_event(AgentEvent::BudgetWarning(
        pluto_engine::agent::BudgetWarning::TokenUsageUnavailable,
    ));

    assert!(
        screen.turn().is_busy(),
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
    screen.start_session("session");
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
    driver
        .render(&initial, &RenderFrame::default())
        .unwrap()
        .expect_drawn();

    compiler.set_theme(Theme::light());
    let width = inline_content_width(size.width).expect("fixture has content width");
    let mut live = view::normalize_live_with_registry(
        &mut screen,
        compiler.theme(),
        width,
        size.height,
        &test_registry(),
    );
    let (mut history, emission, _, _) =
        view::render_history_tail(&screen, width, compiler.theme(), Some(10_000));
    history.append(&mut live.lines);
    live.lines = history;
    let repainted = compiler.compile_layout(live, size);
    driver
        .render_reflow_with_emission(&repainted, emission, ReplayScope::Complete)
        .unwrap();

    screen.set_input("x");
    let typed = compiler.compile_layout(
        view::normalize(&mut screen, compiler.theme(), width, size.height),
        size,
    );
    driver.render(&typed, &repainted).unwrap().expect_drawn();

    let terminal = driver
        .backend()
        .scrollback_lines()
        .into_iter()
        .chain(driver.backend().visible_lines())
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        terminal.matches("✨ ").count(),
        1,
        "typing after a theme reflow appended the root header: {terminal:?}"
    );
}

/// R21, found by the sweep once its generator produced Unicode: a frame line
/// reached the terminal's final column, which is the wrap-pending state the
/// geometry deliberately avoids — a later width change reflows those rows into
/// native scrollback before the application hears about it.
///
/// The cause was width measured per character. An emoji presentation sequence
/// is two columns, while its base and its variation selector measure 1 and 0
/// separately, so every per-character wrapper undercounted it by one and the
/// frame — which measures the finished string — then reported a row one column
/// wider than the budget it was given.
#[test]
fn an_emoji_presentation_sequence_does_not_overflow_the_frame() {
    let width = 10;
    let mut screen = Screen::new();
    screen.set_activity_detail(ActivityDetail::Compact);
    screen.on_event(AgentEvent::TextChunk("e\u{301}cole".into()));
    screen.on_event(AgentEvent::TextChunk("\u{2764}\u{fe0f} ok".into()));

    let content_width = inline_content_width(width).expect("usable width");
    let frame = view::layout(&screen, content_width, 24, &Theme::dark());

    for line in &frame.lines {
        let text = line.plain_text();
        assert!(
            UnicodeWidthStr::width(text.as_str()) < width as usize,
            "line reached the wrap-pending column: {text:?}"
        );
    }
}

/// R03. Tool output, tool arguments, and streamed model text are bytes
/// someone else chose. Rendered as text they were not text: `\x1b[2J` erased
/// the screen, `\x1b[H` re-homed the cursor, and an OSC sequence reached the
/// window title — none of it visible to the frame that thought it had drawn
/// one row.
///
/// Asserted against `vt100` rather than against the frame: the question is
/// what a terminal does with the bytes, and a frame assertion would pass for
/// a renderer that emitted the escapes and simply did not count them.
#[test]
fn hostile_tool_output_cannot_erase_the_screen_or_move_the_cursor() {
    /// Render one session through the real compiler, driver, and backend,
    /// then through `vt100`. Returns what a terminal would show and where it
    /// would leave the cursor.
    fn terminal_state(filename: &str, output: &str, answer: &str) -> (String, (u16, u16), Vec<u8>) {
        let size = Size::new(80, 24);
        let mut screen = Screen::new();
        screen.set_input("read the notes");
        screen.submit_input();
        screen.on_event(AgentEvent::ToolStarted {
            id: "t-1".into(),
            name: "read_file".into(),
            args: serde_json::json!({ "absolute_path": filename }).to_string(),
        });
        screen.on_event(AgentEvent::ToolResult {
            id: "t-1".into(),
            name: "read_file".into(),
            output: output.into(),
            status: ToolStatus::Ok,
        });
        screen.on_event(AgentEvent::TextChunk(answer.into()));

        let frame = FrameCompiler::new(Theme::dark()).compile(&screen, size);
        let bytes = Rc::new(RefCell::new(Vec::new()));
        let mut driver = FrameDriver::new(CrosstermBackend::with_writer(SharedWriter(Rc::clone(
            &bytes,
        ))));
        driver
            .render(&frame, &RenderFrame::default())
            .unwrap()
            .expect_drawn();
        let bytes = bytes.borrow().clone();

        let mut parser = vt100::Parser::new(size.height, size.width, 0);
        parser.process(&bytes);
        (
            parser.screen().contents(),
            parser.screen().cursor_position(),
            bytes,
        )
    }

    let (hostile, hostile_cursor, hostile_bytes) = terminal_state(
        "notes\u{1b}[2J\u{1b}[H.md",
        "safe\u{1b}[2J\u{1b}[HFORGED\u{1b}]0;pwned\u{7}tail",
        "answering",
    );
    // The same session with nothing to strip. The visible characters are
    // identical by construction, so any difference between the two screens
    // can only come from a control sequence being acted on.
    let (benign, benign_cursor, _) = terminal_state("notes.md", "safeFORGEDtail", "answering");

    assert!(
        hostile.contains("FORGED"),
        "the output never rendered, so nothing below is proven: {hostile:?}"
    );
    assert_eq!(hostile, benign, "hostile output changed the screen");
    assert_eq!(
        hostile_cursor, benign_cursor,
        "hostile output moved the cursor"
    );

    // Streamed model text takes a different route to the screen — the
    // markdown renderer, which tokenizes before spans exist. A sequence split
    // across two tokens loses its introducer and renders as literal text, so
    // the twin comparison above does not apply to it; what must hold is that
    // no escape reaches the terminal.
    let (_, _, streamed) = terminal_state(
        "notes.md",
        "safe",
        "answer\u{1b}[2Jstill\u{1b}]0;pwned\u{7} answering",
    );
    for bytes in [&hostile_bytes, &streamed] {
        let rendered = String::from_utf8_lossy(bytes);
        assert!(
            !rendered.contains("\u{1b}[2J"),
            "a screen-erase sequence reached the terminal: {rendered:?}"
        );
        assert!(
            !rendered.contains("\u{1b}]"),
            "an OSC sequence reached the terminal: {rendered:?}"
        );
    }
}

#[test]
fn inline_frame_never_sets_vt100_soft_wrap_or_enters_alternate_screen() {
    let width = 20;
    let height = 12;
    let compiler = FrameCompiler::new(Theme::dark());
    let mut screen = Screen::new();
    screen.set_input("wide live input".to_string());
    let frame = compiler.compile(&screen, Size::new(width, height));
    assert!(
        frame.lines.iter().all(|line| line.display_width() < width),
        "inline frame reached the terminal's final column: {:?}",
        frame.lines
    );

    let output = Rc::new(RefCell::new(Vec::new()));
    let backend = CrosstermBackend::with_writer(SharedWriter(Rc::clone(&output)));
    let mut driver = FrameDriver::new(backend);
    driver
        .render(&frame, &RenderFrame::default())
        .unwrap()
        .expect_drawn();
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
    screen.start_session("session");
    for index in 0..12 {
        screen.set_input(format!("history {index}"));
        screen.submit_input();
        screen.cement_live();
    }
    let compiler = FrameCompiler::new(Theme::dark());
    let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
    let initial = compiler.compile_layout(
        view::normalize(&mut screen, compiler.theme(), size.width - 1, size.height),
        size,
    );
    driver
        .render(&initial, &RenderFrame::default())
        .unwrap()
        .expect_drawn();

    screen.set_model("after".to_string());
    screen.cement_session_metadata_update(false);
    let changed = compiler.compile_layout(
        view::normalize(&mut screen, compiler.theme(), size.width - 1, size.height),
        size,
    );
    driver.render(&changed, &initial).unwrap().expect_drawn();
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
    // The state band is one row of chrome directly above the composer, so the
    // record is adjacent to the band rather than to the composer itself. What
    // this guards is that nothing *blank* separates them.
    assert_eq!(
        input,
        update + 2,
        "a compact durable update must not leave a blank band: {visible:?}"
    );
    assert!(
        !visible[update + 1].trim().is_empty(),
        "a blank row separated the record from the composer: {visible:?}"
    );
}

#[test]
fn palette_close_does_not_leave_a_gap_before_the_composer() {
    let size = Size::new(80, 16);
    let mut screen = Screen::new();
    screen.start_session("session");
    screen.set_input("/");
    let compiler = FrameCompiler::new(Theme::dark());
    let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
    let initial = compiler.compile_layout(
        view::normalize(&mut screen, compiler.theme(), size.width - 1, size.height),
        size,
    );
    driver
        .render(&initial, &RenderFrame::default())
        .unwrap()
        .expect_drawn();

    screen.clear_input_and_dismiss();
    screen.set_model("after".to_string());
    screen.cement_session_metadata_update(false);
    let changed = compiler.compile_layout(
        view::normalize(&mut screen, compiler.theme(), size.width - 1, size.height),
        size,
    );
    driver.render(&changed, &initial).unwrap().expect_drawn();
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
    screen.set_input("unique cemented resize prompt");
    screen.submit_input();
    let compiler = FrameCompiler::new(Theme::dark());
    let mut driver = FrameDriver::new(VirtualTerminal::new(initial_width, height));
    driver.backend_mut().start_recording();
    let initial_content_width =
        inline_content_width(initial_width).expect("fixture has usable inline width");
    let initial = view::normalize(&mut screen, compiler.theme(), initial_content_width, height);
    let mut previous = compiler.compile_layout(initial, Size::new(initial_width, height));
    driver
        .render(&previous, &RenderFrame::default())
        .unwrap()
        .expect_drawn();
    driver.backend_mut().drain_last();

    for width in [23, 61, 19, 48] {
        screen.tick();
        driver.backend_mut().resize(width, height);
        driver.backend_mut().drain_last();

        // Two notifications coalescing into one reconstruction is the
        // coordinator's debounce, not the driver's; what is driver-level here is
        // that the settled reconstruction purges once.
        let content_width = inline_content_width(width).expect("fixture has usable inline width");
        let mut live = view::normalize_live_with_registry(
            &mut screen,
            compiler.theme(),
            content_width,
            height,
            &test_registry(),
        );
        let (mut history, emission, _, scope) =
            view::render_history_tail(&screen, content_width, compiler.theme(), Some(10_000));
        history.append(&mut live.lines);
        live.lines = history;
        let next = compiler.compile_layout(live, Size::new(width, height));
        assert_eq!(
            driver
                .render_reflow_with_emission(&next, emission, scope)
                .unwrap(),
            ReflowOutcome::Reconstructed
        );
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
        // The state band is the one live status row while a turn is in flight.
        // Counted by its marker glyphs rather than its wording, which varies
        // with width and phase.
        let thinking_rows = visible
            .iter()
            .filter(|row| row.starts_with('◇') || row.starts_with('◈') || row.starts_with('◆'))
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
    screen.set_input("unique prompt echo");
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
            .render_with_intent(&preview, &previous, RenderIntent::ResizePreview)
            .unwrap()
            .expect_drawn();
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
    let (mut history, emission, _, _) =
        view::render_history_tail(&screen, width, compiler.theme(), None);
    history.append(&mut live.lines);
    live.lines = history;
    let settled = compiler.compile_layout(live, size);
    driver
        .render_reflow_with_emission(&settled, emission, ReplayScope::Complete)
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
    let (mut history, emission, _, _) =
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
        .render_reflow_with_emission(&consolidated, emission, ReplayScope::Complete)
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
            .filter(|line| line.contains("transcript \u{b7} 0/200k"))
            .count(),
        1,
        "duplicate status footer: {visible:?}"
    );
}

/// Large-cement append through the ordinary (non-purge) path: a tall
/// streaming answer (~21 live rows) cements at `PromptTurnComplete`, the live
/// block shrinks back to composer + status, and the new live top lands
/// far below the old one. The append loop's scroll-region evictions must
/// emit genuine cement only: otherwise the cleared old-live rows fall
/// inside the new region and blank runs of ~the old live height leak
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
        let layout =
            view::normalize_with_registry(screen, compiler.theme(), width, size.height, &registry);
        let frame = compiler.compile_layout(layout, size);
        driver.render(&frame, previous).unwrap().expect_drawn();
        frame
    };

    // Turn 1: stream a tall answer, then cement it at turn complete. The
    // consolidated render is the discontinuity frame: large append, live
    // block shrinking from ~answer height to composer + status.
    screen.set_input("unique first prompt");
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
    screen.set_input("unique second prompt");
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
        let layout =
            view::normalize_with_registry(screen, compiler.theme(), width, size.height, &registry);
        let frame = compiler.compile_layout(layout, size);
        driver.render(&frame, previous).unwrap().expect_drawn();
        frame
    };

    screen.set_input(prompt);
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
/// with `NewLine` outside any scroll region, so an unclipped frame scrolls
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
    screen.set_activity_detail(crate::ui::transcript::ActivityDetail::Compact);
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
        1,
        "the long command did not collapse to one rail row: {lines:#?}"
    );
}

#[test]
fn compact_failed_exploration_breaks_the_fold_run() {
    let mut screen = Screen::new();
    screen.set_activity_detail(crate::ui::transcript::ActivityDetail::Compact);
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
    screen.set_activity_detail(crate::ui::transcript::ActivityDetail::Compact);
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

/// A promoted call cemented the moment its result arrives lands *above* the live
/// rail that is still counting it, so the same write renders twice and out of
/// order.
#[test]
fn compact_promoted_calls_render_once_and_below_their_receipt() {
    let mut screen = Screen::new();
    screen.set_activity_detail(crate::ui::transcript::ActivityDetail::Compact);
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

/// A turn that ran tools and then closed on reasoning alone must not end in
/// silence: a settled rail of successful calls as the last thing on screen is
/// indistinguishable from a turn still working. The shape comes from a model
/// announcing its next tool call in reasoning and then emitting nothing.
#[test]
fn compact_notice_closes_a_turn_that_ran_tools_without_replying() {
    let mut screen = Screen::new();
    screen.set_activity_detail(crate::ui::transcript::ActivityDetail::Compact);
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
    // The notice closes the trailing reasoning window first, so the thought
    // settles into its own receipt rather than a rail captioned with it.
    let receipt = lines
        .iter()
        .rposition(|line| line.starts_with("▸ thought for"))
        .expect("the trailing reasoning settles into a thought receipt");
    let call = lines
        .iter()
        .position(|line| line.starts_with("✓ Ran"))
        .expect("the completed call keeps its receipt");
    let notice = lines
        .iter()
        .position(|line| line == "the model request ended without a reply")
        .expect("the turn says why it ended");
    assert!(
        notice > receipt && receipt > call,
        "the turn did not end below what it did: {lines:#?}"
    );
    // The turn is over: nothing renders as still running, and the composer
    // is available for the next prompt.
    assert!(!screen.turn().is_busy());
    assert!(screen.transcript().running().is_empty());
    assert!(lines.iter().any(|line| line.contains("❯")));
}

#[test]
fn compact_mutation_breaks_exploration_without_coalescing_across_it() {
    let mut screen = Screen::new();
    screen.set_activity_detail(crate::ui::transcript::ActivityDetail::Compact);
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
    screen.set_activity_detail(crate::ui::transcript::ActivityDetail::Compact);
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
        issuing_message_id: 1.into(),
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
    screen.set_activity_detail(crate::ui::transcript::ActivityDetail::Compact);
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
    screen.set_activity_detail(crate::ui::transcript::ActivityDetail::Compact);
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
fn compact_reasoning_closes_before_tool_activity_begins() {
    let mut screen = Screen::new();
    screen.set_activity_detail(crate::ui::transcript::ActivityDetail::Compact);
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
    assert!(later.contains("Working · 1 tool"), "{later}");
    assert!(
        screen
            .transcript()
            .cemented()
            .iter()
            .any(|item| matches!(item.content, LiveContent::ThoughtReceipt { .. })),
        "the reasoning window was not closed before the tool"
    );
}

/// The displayed Ctrl+R affordance must route through the reducer and hide
/// the current verbose thought without ending the turn.
#[test]
fn ctrl_r_seed_catches_an_unhandled_reasoning_fold_key() {
    let mut state = UiState::new(test_registry());
    state
        .screen_mut()
        .set_model("anthropic/claude-opus-5".into());
    state.screen_mut().set_input("inspect reasoning controls");
    state.reduce(UiEvent::Key(Key::Enter));
    state.reduce(UiEvent::App(crate::ui::contract::PlutoEvent::Agent(
        AgentEvent::ReasoningChunk("This thought has visible details.".into()),
    )));

    let expanded = view::layout(state.screen(), 80, 24, &Theme::dark())
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        expanded.contains("This thought has visible details."),
        "{expanded}"
    );
    assert!(expanded.contains("Ctrl+R hide details"), "{expanded}");

    state.reduce(UiEvent::Key(Key::Ctrl('r')));
    let folded = view::layout(state.screen(), 80, 24, &Theme::dark())
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !folded.contains("This thought has visible details."),
        "{folded}"
    );
    assert!(folded.contains("Ctrl+R show details"), "{folded}");
    assert!(state.screen().turn().is_busy());
}

#[test]
fn subagent_follow_up_keeps_the_conversation_number_and_opens_the_latest_run() {
    let first = SubagentId::try_from(format!("sa_{:032x}", 91)).unwrap();
    let other = SubagentId::try_from(format!("sa_{:032x}", 92)).unwrap();
    let latest = SubagentId::try_from(format!("sa_{:032x}", 93)).unwrap();
    let mut state = UiState::new(test_registry());
    state.start_session("root");
    for (id, ordinal, session, title, status) in [
        (
            &first,
            1,
            "review",
            "Review",
            SubagentStatus::Finished(TerminalStatus::Completed),
        ),
        (&other, 2, "build", "Build", SubagentStatus::Working),
        (&latest, 3, "review", "Review", SubagentStatus::Working),
    ] {
        reduce_agent(
            &mut state,
            AgentEvent::Subagent {
                id: id.clone(),
                ordinal,
                event: Box::new(SubagentEvent::Spawned {
                    snapshot: SubagentSnapshot {
                        id: id.clone(),
                        ordinal,
                        agent: "review".to_string(),
                        title: title.to_string(),
                        mode: SubagentMode::Spawn,
                        status,
                    },
                    occurrence: ToolCallOccurrence {
                        parent_session_id: "root".to_string(),
                        issuing_message_id: MessageId::from(i64::from(ordinal)),
                        call_id: ToolCallId::from(format!("delegate-{ordinal}")),
                    },
                    model: "test/model".to_string(),
                    child_session_id: session.to_string(),
                }),
            },
        );
    }

    state.reduce(UiEvent::Key(Key::Alt('a')));
    let rows = view::layout(state.screen(), 80, 24, &Theme::dark())
        .lines
        .iter()
        .filter(|line| line.region == Region::Palette)
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rows.contains("#1 Working · Review"), "{rows}");
    assert!(rows.contains("#2 Working · Build"), "{rows}");
    assert_eq!(rows.matches(" · Review").count(), 1, "{rows}");
    assert!(state.reduce(UiEvent::Paste("c".to_string())).is_empty());
    assert!(matches!(
        state.reduce(UiEvent::Key(Key::Enter)).as_slice(),
        [UiEffect::LoadSubagentTranscript { id, .. }] if id == &latest
    ));

    for (id, ordinal, session) in [(&first, 1, "review"), (&latest, 3, "review")] {
        reduce_agent(
            &mut state,
            AgentEvent::Subagent {
                id: id.clone(),
                ordinal,
                event: Box::new(SubagentEvent::Terminal {
                    snapshot: SubagentSnapshot {
                        id: id.clone(),
                        ordinal,
                        agent: "review".to_string(),
                        title: "Review".to_string(),
                        mode: SubagentMode::Spawn,
                        status: SubagentStatus::Finished(TerminalStatus::Completed),
                    },
                    outcome: SubagentOutcome {
                        status: TerminalStatus::Completed,
                        summary: format!("{session} run {ordinal} completed"),
                        changed_files: ChangedFiles::default(),
                        verification: Vec::new(),
                        unresolved: Vec::new(),
                        truncation: OutcomeTruncation::default(),
                    },
                    usage: BudgetUsage::default(),
                }),
            },
        );
    }
    let outcomes = ui_state_frame(&state, 100, 24);
    assert!(outcomes.contains("#1 Review · completed"), "{outcomes}");
    assert!(
        outcomes.contains("#1 Review · follow-up completed"),
        "{outcomes}"
    );
}

#[test]
fn follow_up_started_notice_clears_when_its_successor_finishes() {
    let source = SubagentId::try_from(format!("sa_{:032x}", 101)).unwrap();
    let continuation = SubagentId::try_from(format!("sa_{:032x}", 102)).unwrap();
    let unrelated = SubagentId::try_from(format!("sa_{:032x}", 105)).unwrap();
    let mut state = UiState::new(test_registry());
    state.start_session("root");
    reduce_agent(
        &mut state,
        subagent_spawned_run(
            &source,
            2,
            "review-session",
            SubagentStatus::Finished(TerminalStatus::Completed),
        ),
    );

    let (action_id, display_ordinal, request) = start_picker_follow_up(&mut state);
    assert_eq!(action_id, source);
    reduce_agent(
        &mut state,
        subagent_spawned_run(&continuation, 7, "review-session", SubagentStatus::Working),
    );
    state.reduce(UiEvent::App(PlutoEvent::Command(
        UiCommand::SubagentActionFinished {
            id: source,
            ordinal: display_ordinal,
            request,
            kind: SubagentActionKind::FollowUp,
            result: Ok(()),
        },
    )));
    let active = ui_state_frame(&state, 100, 24);
    assert!(active.contains("Follow-up started for #2."), "{active}");

    reduce_agent(
        &mut state,
        subagent_spawned_run(&unrelated, 8, "other-session", SubagentStatus::Working),
    );
    reduce_agent(
        &mut state,
        subagent_terminal_run(&unrelated, 8, "other-session"),
    );
    let after_unrelated_finish = ui_state_frame(&state, 100, 24);
    assert!(
        after_unrelated_finish.contains("Follow-up started for #2."),
        "{after_unrelated_finish}"
    );

    reduce_agent(
        &mut state,
        AgentEvent::Subagent {
            id: continuation.clone(),
            ordinal: 7,
            event: Box::new(SubagentEvent::State(SubagentSnapshot {
                id: continuation,
                ordinal: 7,
                agent: "reviewer".to_string(),
                title: "Review".to_string(),
                mode: SubagentMode::Spawn,
                status: SubagentStatus::Finished(TerminalStatus::Completed),
            })),
        },
    );
    let finished = ui_state_frame(&state, 100, 24);
    assert!(!finished.contains("Follow-up started"), "{finished}");
}

#[test]
fn follow_up_finishing_before_its_ack_does_not_leave_a_started_notice() {
    let source = SubagentId::try_from(format!("sa_{:032x}", 103)).unwrap();
    let continuation = SubagentId::try_from(format!("sa_{:032x}", 104)).unwrap();
    let mut state = UiState::new(test_registry());
    state.start_session("root");
    reduce_agent(
        &mut state,
        subagent_spawned_run(
            &source,
            3,
            "build-session",
            SubagentStatus::Finished(TerminalStatus::Completed),
        ),
    );

    let (action_id, display_ordinal, request) = start_picker_follow_up(&mut state);
    assert_eq!(action_id, source);
    reduce_agent(
        &mut state,
        subagent_spawned_run(&continuation, 9, "build-session", SubagentStatus::Working),
    );
    reduce_agent(
        &mut state,
        subagent_terminal_run(&continuation, 9, "build-session"),
    );
    state.reduce(UiEvent::App(PlutoEvent::Command(
        UiCommand::SubagentActionFinished {
            id: source,
            ordinal: display_ordinal,
            request,
            kind: SubagentActionKind::FollowUp,
            result: Ok(()),
        },
    )));

    let finished = ui_state_frame(&state, 100, 24);
    assert!(!finished.contains("Follow-up started"), "{finished}");
}

#[test]
fn picker_follow_up_reaches_recovery_action_for_stale_finalization_failed_row() {
    use pluto_engine::history::{NoticeState, SubagentRecord, SubagentRecordStatus};
    use pluto_engine::providers::ToolCall;

    let id = SubagentId::try_from(format!("sa_{:032x}", 108)).unwrap();
    let issuing_message_id = MessageId::from(1080);
    let mut state = UiState::new(test_registry());
    state.start_session("root");
    state.restore_identified_transcript(
        &[IdentifiedHistoryEntry {
            id: issuing_message_id,
            entry: HistoryEntry::Message(Message {
                role: Role::Assistant,
                content: String::new(),
                tool_call_id: None,
                tool_calls: vec![ToolCall {
                    id: ToolCallId::from("delegate-stale-recovery"),
                    name: "delegate".to_string(),
                    args: "{}".to_string().into(),
                }],
                reasoning: None,
                tool_status: None,
            }),
        }],
        20,
    );
    state.restore_subagents([SubagentRecord {
        id: id.clone(),
        parent_session_id: "root".to_string(),
        child_session_id: "stale-recovery-child".to_string(),
        continuation_of: None,
        history_start_message_id: 0.into(),
        ordinal: 1,
        occurrence: ToolCallOccurrence {
            parent_session_id: "root".to_string(),
            issuing_message_id,
            call_id: ToolCallId::from("delegate-stale-recovery"),
        },
        operation_id: None,
        agent: "reviewer".to_string(),
        model: "test/model".to_string(),
        mode: SubagentMode::Spawn,
        notice: NoticeState::Ineligible,
        prompt: "review the patch".to_string(),
        title: "Review".to_string(),
        status: SubagentRecordStatus::FinalizationFailed,
        outcome: None,
        input_tokens: None,
        output_tokens: None,
        started_at: std::time::SystemTime::UNIX_EPOCH,
        ended_at: None,
        retired_at: None,
    }]);

    state.reduce(UiEvent::Key(Key::Alt('a')));
    let opened = ui_state_frame(&state, 100, 24);
    assert!(opened.contains("Needs recovery"), "{opened}");
    assert!(!opened.contains("Cancelling"), "{opened}");
    assert!(opened.contains("f follow up"), "{opened}");

    assert!(state.reduce(UiEvent::Key(Key::Char('f'))).is_empty());
    let editing = ui_state_frame(&state, 100, 24);
    assert!(editing.contains("Follow up #1"), "{editing}");
    assert!(
        !editing.contains("Follow-up is available after the child finishes."),
        "{editing}"
    );

    state.reduce(UiEvent::Paste("Recover this child.".to_string()));
    let effects = state.reduce(UiEvent::Key(Key::Enter));
    assert!(
        matches!(
            effects.as_slice(),
            [UiEffect::ExecuteSubagentAction {
                id: action_id,
                action: SubagentAction::FollowUp(text),
                ..
            }] if action_id == &id && text == "Recover this child."
        ),
        "expected follow-up effect reaching engine recovery check, got {effects:?}"
    );
}

#[test]
fn terminal_child_state_invalidates_an_older_session_view_snapshot() {
    let id = SubagentId::try_from(format!("sa_{:032x}", 90)).unwrap();
    let mut state = UiState::new(test_registry());
    state.start_session("root");
    state.screen_mut().set_input("delegate a review");
    state.reduce(UiEvent::Key(Key::Enter));
    state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Subagent {
        id: id.clone(),
        ordinal: 1,
        event: Box::new(SubagentEvent::Spawned {
            snapshot: SubagentSnapshot {
                id: id.clone(),
                ordinal: 1,
                agent: "review".to_string(),
                title: "Review the change".to_string(),
                mode: SubagentMode::Spawn,
                status: SubagentStatus::Working,
            },
            occurrence: ToolCallOccurrence {
                parent_session_id: "root".to_string(),
                issuing_message_id: MessageId::from(90),
                call_id: ToolCallId::from("delegate-review"),
            },
            model: "test/model".to_string(),
            child_session_id: "seed-child-session".to_string(),
        }),
    })));

    state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Subagent {
        id: id.clone(),
        ordinal: 1,
        event: Box::new(SubagentEvent::Inner(Box::new(AgentEvent::TextChunk(
            "TERMINAL-STATE-SEED-ANSWER".to_string(),
        )))),
    })));
    state.reduce(UiEvent::Key(Key::Alt('j')));
    let request = match state.reduce(UiEvent::Key(Key::Alt('o'))).as_slice() {
        [
            UiEffect::LoadSubagentTranscript {
                id: loaded,
                request,
            },
        ] if loaded == &id => *request,
        effects => panic!("expected child transcript load, got {effects:?}"),
    };
    let stale_snapshot = vec![IdentifiedHistoryEntry {
        id: MessageId::from(1),
        entry: HistoryEntry::Message(Message {
            role: Role::User,
            content: "review the change".to_string(),
            tool_call_id: None,
            tool_calls: Vec::new(),
            reasoning: None,
            tool_status: None,
        }),
    }];

    state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Subagent {
        id: id.clone(),
        ordinal: 1,
        event: Box::new(SubagentEvent::State(SubagentSnapshot {
            id: id.clone(),
            ordinal: 1,
            agent: "review".to_string(),
            title: "Review the change".to_string(),
            mode: SubagentMode::Spawn,
            status: SubagentStatus::Finished(TerminalStatus::Completed),
        })),
    })));

    state.reduce(UiEvent::App(PlutoEvent::Command(
        crate::ui::contract::UiCommand::SubagentTranscriptLoaded {
            id,
            request,
            entries: Ok(stale_snapshot),
        },
    )));
    let rendered = ui_state_frame(&state, 120, 32);
    assert!(
        rendered.contains("TERMINAL-STATE-SEED-ANSWER"),
        "{rendered}"
    );
}

/// Markdown block spacing contributes rendered rows beyond the source line
/// count; clipped heading thoughts must still have a working Ctrl+O path.
#[test]
fn markdown_reasoning_geometry_seed_keeps_clipped_headings_expandable() {
    let mut state = UiState::new(test_registry());
    state
        .screen_mut()
        .set_model("anthropic/claude-opus-5".into());
    state.screen_mut().set_input("inspect markdown reasoning");
    state.reduce(UiEvent::Key(Key::Enter));
    let thought = "# a\n# b\n# c";
    state.reduce(UiEvent::App(crate::ui::contract::PlutoEvent::Agent(
        AgentEvent::ReasoningChunk(thought.into()),
    )));
    state.reduce(UiEvent::App(crate::ui::contract::PlutoEvent::Agent(
        AgentEvent::TextChunk("The answer follows.".into()),
    )));

    state.reduce(UiEvent::Key(Key::Ctrl('o')));
    assert!(state.screen().transcript().cemented().iter().any(
        |item| matches!(&item.content, LiveContent::ReasoningExpanded(text) if text == thought)
    ));
}

/// A budget stop must not leave a tool row rendering as running.
///
/// The obvious way to render a stop as a block — a handler that cements it
/// directly — skips `end_turn_dispatch`. The turn is over, the composer is
/// editable, and a call that was aborted without ever reporting a result keeps
/// spinning above it. Every terminal event therefore goes through one
/// `cement_terminal`; this seed asserts the consequence on the rendered frame,
/// where the user would actually see it, rather than on the transcript state
/// the handler happens to touch.
#[test]
fn a_budget_stop_never_leaves_a_tool_row_running() {
    {
        let mut screen = Screen::new();
        screen.set_activity_detail(crate::ui::transcript::ActivityDetail::Verbose);
        screen.set_input("inspect the change");
        assert!(screen.submit_input().is_some());
        screen.on_event(AgentEvent::ToolStarted {
            id: "call-1".into(),
            name: "bash".into(),
            args: "cargo test".into(),
        });
        let running = view::layout(&screen, 80, 24, &Theme::dark())
            .lines
            .iter()
            .any(|line| line.plain_text().contains("cargo test"));
        assert!(running, "the in-flight call never rendered");

        screen.on_event(AgentEvent::BudgetExhausted {
            kind: pluto_engine::agent::BudgetKind::ModelRequests,
            limit: 800,
            usage: pluto_engine::agent::BudgetUsage {
                model_requests: 800,
                active_millis: 96_000,
                tool_calls: 1600,
                reported_input_tokens: 412_000,
                reported_output_tokens: 38_000,
                cached_input_tokens: 0,
                cache_write_tokens: 0,
            },
        });

        let rows: Vec<String> = view::layout(&screen, 80, 24, &Theme::dark())
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect();
        assert!(
            !rows.iter().any(|row| row.contains("cargo test")),
            "an aborted call still renders under a stopped turn: {rows:#?}"
        );
        assert!(!screen.turn().is_busy(), "the turn is still busy");
    }
}

/// Compact activity retains provider reasoning as an activity record. The
/// state-band initially treated that record as an unknown busy state, so a
/// model that was actively sending reasoning appeared to be silently stuck at
/// `working`. Drive the provider event through the screen and assert the
/// volatile band reports a fresh update without exposing the reasoning text.
#[test]
fn state_band_names_compact_reasoning_instead_of_generic_working() {
    let mut screen = Screen::new();
    screen.set_activity_detail(crate::ui::transcript::ActivityDetail::Compact);
    screen.set_model("anthropic/claude-opus-5".into());
    screen.set_input("inspect the active stream");
    assert!(screen.submit_input().is_some());
    screen.turn_mut().set_tick(18);

    let connecting = view::layout(&screen, 80, 24, &Theme::dark());
    assert!(
        connecting
            .lines
            .iter()
            .filter(|line| line.region == pluto_tui::render::Region::StateBand)
            .any(|line| line.plain_text().contains("Working ·")),
        "a turn with no chunks must remain in the connecting phase"
    );

    screen.on_event(AgentEvent::ReasoningChunk(
        "Inspecting the active stream before replying.".into(),
    ));

    let frame = view::layout(&screen, 80, 24, &Theme::dark());
    let rows = frame
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>();
    let state_band = frame
        .lines
        .iter()
        .filter(|line| line.region == pluto_tui::render::Region::StateBand)
        .map(|line| line.plain_text())
        .collect::<Vec<_>>();
    assert!(
        state_band.iter().any(|line| line.contains("Thinking · 0s")),
        "compact reasoning was not named concisely: {rows:#?}"
    );
    assert_eq!(
        state_band.iter().filter(|row| !row.is_empty()).count(),
        1,
        "the state band should have one non-empty status row: {state_band:#?}"
    );
    assert!(
        !state_band.iter().any(|line| line.contains("esc cancels")),
        "the state band repeated a cancellation hint: {state_band:#?}"
    );
    assert!(
        !state_band.iter().any(|line| line.contains("working")),
        "compact reasoning fell through to the generic busy label: {rows:#?}"
    );
    assert!(
        !rows
            .iter()
            .any(|line| line.contains("Inspecting the active stream")),
        "the state band exposed the compact reasoning body: {rows:#?}"
    );
    assert!(
        !rows.iter().any(|line| line.contains("Working ·")),
        "the activity rail duplicated the state band's thinking status: {rows:#?}"
    );
}

/// The state band's activity glyph is the only continuously moving part of a
/// quiet status line. It must pulse through fixed-width diamond frames without
/// changing the status copy or leaking into the non-experimental UI.
#[test]
fn state_band_activity_diamond_pulses_without_changing_status_copy() {
    let mut screen = Screen::new();
    screen.set_activity_detail(ActivityDetail::Compact);
    screen.set_input("inspect the active stream");
    assert!(screen.submit_input().is_some());
    screen.on_event(AgentEvent::ReasoningChunk(
        "Inspecting the active stream before replying.".into(),
    ));

    let mut markers = Vec::new();
    for tick in [0, 3, 6, 9] {
        screen.turn_mut().set_tick(tick);
        let state_band = view::layout(&screen, 80, 24, &Theme::dark())
            .lines
            .iter()
            .filter(|line| line.region == Region::StateBand)
            .map(|line| line.plain_text())
            .collect::<Vec<_>>();
        let headline = state_band
            .iter()
            .find(|row| !row.is_empty())
            .expect("a busy state band has a headline");
        markers.push(headline.chars().next().expect("headline has a marker"));
        assert!(
            headline.contains("Thinking ·"),
            "the pulse changed status copy: {state_band:#?}"
        );
    }

    assert_eq!(markers, ['◇', '◈', '◆', '◈']);
}

/// A long-running turn can receive a fresh reasoning chunk after its earlier
/// work. Rendering the turn age as reasoning time makes that update claim the
/// model has been thinking continuously for the whole turn. Once the provider
/// stops updating after tool activity, it must return to a generic work label
/// status rather than treating the whole turn age as active thinking. This
/// drives the provider event and repaint clock through the same screen boundary
/// as production rather than constructing a live state by hand.
#[test]
fn state_band_separates_fresh_reasoning_from_a_quiet_model_wait() {
    let mut screen = Screen::new();
    screen.set_activity_detail(crate::ui::transcript::ActivityDetail::Compact);
    screen.set_input("continue the browser OS build");
    assert!(screen.submit_input().is_some());

    // The turn is already old, but this incoming chunk is new.
    screen.turn_mut().set_tick(20_000);
    screen.on_event(AgentEvent::ReasoningChunk(
        "Checking the browser global scope before the next smoke test.".into(),
    ));
    let fresh = view::layout(&screen, 80, 24, &Theme::dark());
    let fresh_band = fresh
        .lines
        .iter()
        .filter(|line| line.region == pluto_tui::render::Region::StateBand)
        .map(|line| line.plain_text())
        .collect::<Vec<_>>();
    assert!(
        fresh_band.iter().any(|line| line.contains("Thinking · 0s")),
        "a new reasoning chunk inherited the whole-turn age: {fresh_band:#?}"
    );

    // Tool activity is not a model update. Once the tool has settled, 18
    // seconds without another provider chunk crosses the 15-second quiet
    // threshold. The status must stop claiming the model is actively thinking.
    screen.turn_mut().set_tick(20_100);
    screen.on_event(AgentEvent::ToolStarted {
        id: "smoke-test".into(),
        name: "bash".into(),
        args: r#"{"command":"node .smoketest/rc9-test.js"}"#.into(),
    });
    screen.turn_mut().set_tick(20_150);
    screen.on_event(AgentEvent::ToolResult {
        id: "smoke-test".into(),
        name: "bash".into(),
        output: "ok".into(),
        status: ToolStatus::Ok,
    });
    screen.turn_mut().set_tick(20_225);
    let quiet = view::layout(&screen, 80, 24, &Theme::dark());
    let quiet_band = quiet
        .lines
        .iter()
        .filter(|line| line.region == pluto_tui::render::Region::StateBand)
        .map(|line| line.plain_text())
        .collect::<Vec<_>>();
    assert!(
        quiet_band
            .iter()
            .any(|line| line.contains("Still working · 26:58")),
        "a quiet model wait was not distinguished from fresh reasoning: {quiet_band:#?}"
    );
    assert!(
        !quiet_band.iter().any(|line| line.contains("Thinking ·")),
        "quiet reasoning retained the fresh activity claim: {quiet_band:#?}"
    );

    for terminal_width in 20..=80 {
        assert_frame_fits_terminal(&screen, terminal_width);
    }
}

#[test]
fn verbose_reasoning_owns_its_live_status_without_a_second_state_band() {
    let mut screen = Screen::new();
    screen.set_activity_detail(ActivityDetail::Verbose);
    screen.set_input("inspect the stream");
    assert!(screen.submit_input().is_some());
    screen.on_event(AgentEvent::ReasoningChunk("Checking the reducer.".into()));

    let frame = view::layout(&screen, 80, 24, &Theme::dark());
    let live = frame
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>();
    assert!(
        live.iter().any(|line| line.contains("Thinking · 0s")),
        "verbose reasoning heading disappeared: {live:#?}"
    );
    assert!(
        live.iter()
            .any(|line| line.contains("Checking the reducer."))
    );
    assert!(
        frame
            .lines
            .iter()
            .filter(|line| line.region == Region::StateBand)
            .all(|line| line.plain_text().is_empty()),
        "verbose reasoning rendered duplicate state chrome: {live:#?}"
    );
}

#[test]
fn compact_reasoning_after_a_tool_gets_its_own_duration_receipt() {
    let mut screen = Screen::new();
    screen.set_activity_detail(ActivityDetail::Compact);
    screen.set_input("inspect then explain");
    assert!(screen.submit_input().is_some());
    screen.on_event(AgentEvent::ToolStarted {
        id: "read".into(),
        name: "read_file".into(),
        args: r#"{"path":"src/lib.rs"}"#.into(),
    });
    screen.on_event(AgentEvent::ToolResult {
        id: "read".into(),
        name: "read_file".into(),
        output: "contents".into(),
        status: ToolStatus::Ok,
    });
    screen.on_event(AgentEvent::ReasoningChunk(
        "The reducer owns the state.".into(),
    ));
    screen.turn_mut().set_tick(25);
    screen.on_event(AgentEvent::TextChunk("The answer follows.".into()));

    let cemented = screen.transcript().cemented();
    assert!(
        cemented
            .iter()
            .any(|item| matches!(item.content, LiveContent::ActivityReceipt(_))),
        "the completed tool disappeared: {cemented:#?}"
    );
    assert!(
        cemented.iter().any(
            |item| matches!(item.content, LiveContent::ThoughtReceipt { elapsed, .. } if elapsed == Duration::from_secs(2))
        ),
        "post-tool reasoning did not produce its own receipt: {cemented:#?}"
    );
}

/// Hidden tool-argument traffic is a provider update, so the tick that records it
/// must not sit behind an experiment the state band does not require. With only
/// the band enabled, a provider streaming a long tool call otherwise goes quiet
/// in the UI and crosses the 15-second threshold mid-stream. Driven through the
/// real event entrypoint with the band's own repaint clock.
#[test]
fn state_band_counts_streaming_tool_arguments_as_model_activity() {
    let mut screen = Screen::new();
    screen.set_input("write the browser shell");
    assert!(screen.submit_input().is_some());

    screen.turn_mut().set_tick(100);
    screen.on_event(AgentEvent::ReasoningChunk("Drafting the file.".into()));

    // Repaint ticks are 80ms. The arguments keep arriving, so each preparing
    // event must refresh the activity clock the same way a chunk does.
    for tick in [200, 300, 400] {
        screen.turn_mut().set_tick(tick);
        screen.on_event(AgentEvent::ToolCallPreparing {
            name: "write_file".into(),
            args_bytes: tick * 8,
        });
    }
    screen.turn_mut().set_tick(410);
    let band = view::layout(&screen, 80, 24, &Theme::dark())
        .lines
        .iter()
        .filter(|line| line.region == pluto_tui::render::Region::StateBand)
        .map(|line| line.plain_text())
        .collect::<Vec<_>>();
    assert!(
        !band.iter().any(|line| line.contains("Still thinking")),
        "streaming tool arguments were treated as a quiet wait: {band:#?}"
    );
}

/// A compact tool rail can be clipped completely on a one-row terminal. Its
/// separator still belongs to scrollback, so the next durable block cannot
/// attach directly to the preceding prompt.
#[test]
fn clipped_activity_keeps_its_separator_in_terminal_scrollback() {
    let size = Size::new(80, 1);
    let mut state = UiState::new(test_registry());
    state
        .screen_mut()
        .set_layout(crate::ui::screen::statusline::UiLayout::Zen);
    state
        .screen_mut()
        .set_activity_detail(ActivityDetail::Compact);
    state.screen_mut().start_session("clipped activity");
    for character in "separator-marker".chars() {
        state.reduce(UiEvent::Key(Key::Char(character)));
    }
    state.reduce(UiEvent::Key(Key::Enter));
    let mut renderer = crate::runtime::renderer::ActiveRenderer::with_backend(
        VirtualTerminal::new(size.width, size.height),
        Theme::dark(),
        size.width,
        size.height,
        Position::new(0, 0),
        None,
    );
    renderer
        .render(
            &mut state,
            size.width,
            size.height,
            crate::runtime::renderer::FrameRequest::Update,
        )
        .unwrap();

    state.reduce(UiEvent::App(PlutoEvent::Agent(
        AgentEvent::ToolCallPreparing {
            name: "write_file".into(),
            args_bytes: 64,
        },
    )));
    renderer
        .render(
            &mut state,
            size.width,
            size.height,
            crate::runtime::renderer::FrameRequest::Update,
        )
        .unwrap();

    let terminal = renderer.backend_mut();
    let scrollback = terminal.scrollback_lines();
    let marker = scrollback
        .iter()
        .position(|row| row.contains("separator-marker"))
        .expect("submitted prompt reached scrollback");
    assert_eq!(
        scrollback.get(marker + 1).map(|row| row.trim()),
        Some(""),
        "the clipped activity separator reached native scrollback: {scrollback:?}"
    );
    let visible = terminal.visible_lines();
    assert!(
        visible.iter().any(|row| row.contains("❯")),
        "composer stays visible after activity clipping: {visible:?}"
    );
    assert!(
        !scrollback
            .iter()
            .chain(visible.iter())
            .any(|row| row.contains("Preparing write")),
        "activity rows were clipped from the one-row viewport"
    );
}

/// `Transcript::push_text` drops a whitespace-only chunk, so no Markdown
/// starts behind it. Collapsing the reasoning window on such a chunk cemented
/// a `thought for` receipt with no answer after it, and the next real
/// reasoning chunk opened a second window.
#[test]
fn a_blank_text_chunk_does_not_close_the_reasoning_window() {
    let mut screen = Screen::new();
    screen.set_input("build the browser shell");
    assert!(screen.submit_input().is_some());

    screen.turn_mut().set_tick(100);
    screen.on_event(AgentEvent::ReasoningChunk(
        "Checking the browser global scope.".into(),
    ));
    screen.turn_mut().set_tick(112);
    screen.on_event(AgentEvent::TextChunk("\n".into()));

    let rendered = view::layout(&screen, 80, 24, &Theme::dark())
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !rendered.contains("thought for"),
        "a blank chunk cemented a thought receipt: {rendered:?}"
    );
    assert!(
        matches!(
            screen.transcript().live(),
            crate::ui::transcript::LiveContent::Reasoning(_)
        ),
        "the live reasoning window was closed: {rendered:?}"
    );
}

/// A provider can stall before it emits the first chunk, which leaves the state
/// band saying `Working` indefinitely unless the quiet threshold moves it on.
/// Driven through the real screen boundary: past that threshold,
/// the user needs an understated long-wait signal and the cancellation
/// affordance, not a connectivity spinner that suggests work is progressing.
#[test]
fn state_band_turn_that_never_starts_says_still_working() {
    let mut screen = Screen::new();
    screen.set_input("continue the browser OS build");
    assert!(screen.submit_input().is_some());

    // Repaint ticks are 80ms; this is 18 seconds without a provider event.
    screen.turn_mut().set_tick(225);
    let state_band = view::layout(&screen, 80, 24, &Theme::dark())
        .lines
        .iter()
        .filter(|line| line.region == pluto_tui::render::Region::StateBand)
        .map(|line| line.plain_text())
        .collect::<Vec<_>>();
    assert!(
        state_band
            .iter()
            .any(|line| line.contains("Still working · 18s")),
        "a request with no first event retained the connecting spinner: {state_band:#?}"
    );
    assert!(
        !state_band.iter().any(|line| line.contains("Working ·")),
        "the initial quiet wait retained the working label: {state_band:#?}"
    );

    for terminal_width in 20..=80 {
        assert_frame_fits_terminal(&screen, terminal_width);
    }
}

/// Reported from a real compact transcript: the model had completed its tool,
/// then the UI kept repainting `⠏ Waiting for the model…` for minutes. The
/// rail and the band are different render paths, and the band owns the wait,
/// so this seed drives the same reducer lifecycle and asserts both halves: the
/// rail stops animating, and the band is the surface that names the wait and
/// how to recover.
#[test]
fn compact_activity_rail_names_a_quiet_model_wait_without_a_spinner() {
    let mut screen = Screen::new();
    screen.set_activity_detail(crate::ui::transcript::ActivityDetail::Compact);
    screen.set_input("continue the browser OS build");
    assert!(screen.submit_input().is_some());

    screen.turn_mut().set_tick(20_000);
    screen.on_event(AgentEvent::ReasoningChunk(
        "Checking the browser global scope before the next smoke test.".into(),
    ));
    screen.turn_mut().set_tick(20_100);
    screen.on_event(AgentEvent::ToolStarted {
        id: "smoke-test".into(),
        name: "bash".into(),
        args: r#"{"command":"node .smoketest/rc9-test.js"}"#.into(),
    });
    screen.turn_mut().set_tick(20_150);
    screen.on_event(AgentEvent::ToolResult {
        id: "smoke-test".into(),
        name: "bash".into(),
        output: "ok".into(),
        status: ToolStatus::Ok,
    });
    screen.turn_mut().set_tick(20_225);

    let frame = view::layout(&screen, 80, 24, &Theme::dark());
    let transcript = frame
        .lines
        .iter()
        .filter(|line| line.region == pluto_tui::render::Region::Live)
        .map(|line| line.plain_text())
        .collect::<Vec<_>>();
    let band = frame
        .lines
        .iter()
        .filter(|line| line.region == pluto_tui::render::Region::StateBand)
        .map(|line| line.plain_text())
        .collect::<Vec<_>>();
    assert!(
        band.iter().any(|line| line.contains("Still working")),
        "the band did not name the quiet wait: {band:#?}"
    );
    assert!(
        band.iter().any(|line| line.contains("26:58")),
        "the quiet wait did not expose its age: {band:#?}"
    );
    assert!(
        !transcript.iter().any(|line| {
            line.contains("Waiting for the model…")
                || line.contains('⠋')
                || line.contains('⠙')
                || line.contains('⠹')
                || line.contains('⠸')
                || line.contains('⠼')
                || line.contains('⠴')
                || line.contains('⠦')
                || line.contains('⠧')
                || line.contains('⠇')
                || line.contains('⠏')
        }),
        "quiet wait still implied activity with a spinner: {transcript:#?}"
    );

    for terminal_width in 20..=80 {
        assert_frame_fits_terminal(&screen, terminal_width);
    }
}

/// Tool activity belongs exclusively to the activity rail. Drive the dispatched
/// call through the screen and require the rail to name its safe activity while
/// the state band stays empty and raw payload remains absent from all chrome.
#[test]
fn state_band_names_safe_tool_activity_instead_of_count_only_progress() {
    let mut screen = Screen::new();
    screen.set_activity_detail(crate::ui::transcript::ActivityDetail::Compact);
    screen.set_input("fix the test shim");
    assert!(screen.submit_input().is_some());
    screen.on_event(AgentEvent::ToolStarted {
        id: "edit-shim".into(),
        name: "edit_file".into(),
        args: r#"{"absolute_path":"/workspace/tests/shim.rs","old_text":"API_KEY=must-not-render","new_text":"updated shim"}"#.into(),
    });

    let frame = view::layout(&screen, 80, 24, &Theme::dark());
    let state_band = frame
        .lines
        .iter()
        .filter(|line| line.region == pluto_tui::render::Region::StateBand)
        .map(|line| line.plain_text())
        .collect::<Vec<_>>();
    assert!(
        state_band.is_empty(),
        "single tool activity was duplicated in state chrome: {state_band:#?}"
    );
    assert!(
        frame
            .lines
            .iter()
            .filter(|line| line.region == pluto_tui::render::Region::Live)
            .any(|line| line.plain_text().contains("Editing")),
        "single tool activity was not named in the rail: {frame:#?}"
    );
    assert!(
        !frame.lines.iter().any(|line| {
            let text = line.plain_text();
            text.contains("1 of 1 running") || text.contains("1/1")
        }),
        "count-only tool status survived: {frame:#?}"
    );
    assert!(
        !frame.lines.iter().any(|line| {
            let text = line.plain_text();
            text.contains("API_KEY=must-not-render")
                || text.contains("old_text")
                || text.contains("/workspace/tests/shim.rs")
        }),
        "raw tool payload leaked into live chrome: {frame:#?}"
    );

    for terminal_width in 20..=80 {
        assert_frame_fits_terminal(&screen, terminal_width);
    }
}

/// A held verbose batch owns both unresolved calls and already-completed
/// results. The live tool rail shows each call's current status; the state band
/// must yield instead of restating the batch as a second progress surface.
#[test]
fn state_band_reports_active_and_completed_tool_work_without_fraction_only_copy() {
    let mut screen = Screen::new();
    screen.set_activity_detail(crate::ui::transcript::ActivityDetail::Verbose);
    screen.set_input("inspect the affected files");
    assert!(screen.submit_input().is_some());

    let calls = (0..5)
        .map(|index| ToolBatchCall {
            id: format!("read-{index}"),
            name: "read_file".into(),
        })
        .collect::<Vec<_>>();
    screen.on_event(AgentEvent::ToolBatch {
        issuing_message_id: 1.into(),
        calls,
    });
    for index in 0..5 {
        screen.on_event(AgentEvent::ToolStarted {
            id: format!("read-{index}"),
            name: "read_file".into(),
            args: format!(r#"{{"absolute_path":"/workspace/src/module_{index}.rs"}}"#),
        });
    }
    for index in 0..2 {
        screen.on_event(AgentEvent::ToolResult {
            id: format!("read-{index}"),
            name: "read_file".into(),
            output: "ok".into(),
            status: ToolStatus::Ok,
        });
    }

    let frame = view::layout(&screen, 80, 24, &Theme::dark());
    let state_band = frame
        .lines
        .iter()
        .filter(|line| line.region == pluto_tui::render::Region::StateBand)
        .map(|line| line.plain_text())
        .collect::<Vec<_>>();
    assert!(
        state_band.is_empty(),
        "batch progress was duplicated in state chrome: {state_band:#?}"
    );
    let live: Vec<String> = frame
        .lines
        .iter()
        .filter(|line| line.region == pluto_tui::render::Region::Live)
        .map(|line| line.plain_text())
        .collect();
    assert_eq!(
        live.len(),
        7,
        "expected a framed rail of five calls: {live:#?}"
    );
    assert_eq!(live.first().map(String::as_str), Some("╭─ 5 calls"));
    assert_eq!(live.last().map(String::as_str), Some("╰─"));
    assert_eq!(
        live[1..6]
            .iter()
            .filter(|row| row.starts_with("│ ✓ "))
            .count(),
        2
    );
    assert!(
        live[1..6]
            .iter()
            .all(|row| row.starts_with("│ ") && row.contains("Read"))
    );
}

/// Manual repro: in verbose mode a finished batch cemented as `╭─ 3 calls`,
/// then the next assistant batch's running calls rendered as loose spinner
/// rows above the composer and kept spinning until every batch-mate settled.
/// The live batch must sit inside a rail and flip each row's marker on result.
#[test]
fn verbose_running_tools_live_in_a_rail_and_update_status_per_call() {
    let mut screen = Screen::new();
    screen.set_activity_detail(ActivityDetail::Verbose);

    let first: Vec<ToolBatchCall> = ["read_file", "bash", "search_files"]
        .iter()
        .enumerate()
        .map(|(index, name)| ToolBatchCall {
            id: format!("first-{index}"),
            name: (*name).to_string(),
        })
        .collect();
    screen.on_event(AgentEvent::ToolBatch {
        issuing_message_id: 13.into(),
        calls: first,
    });
    for (index, name) in ["read_file", "bash", "search_files"].iter().enumerate() {
        screen.on_event(AgentEvent::ToolStarted {
            id: format!("first-{index}"),
            name: (*name).to_string(),
            args: "src/lib.rs".to_string(),
        });
        screen.on_event(AgentEvent::ToolResult {
            id: format!("first-{index}"),
            name: (*name).to_string(),
            output: "first batch done".to_string(),
            status: ToolStatus::Ok,
        });
    }
    screen.on_event(AgentEvent::ReasoningChunk("Let's run it now.".to_string()));
    screen.on_event(AgentEvent::TextChunk("Setting up the project.".to_string()));

    let second: Vec<ToolBatchCall> = [
        ("bash-2", "bash"),
        ("read-2", "read_file"),
        ("search-2", "search_files"),
    ]
    .into_iter()
    .map(|(id, name)| ToolBatchCall {
        id: id.to_string(),
        name: name.to_string(),
    })
    .collect();
    screen.on_event(AgentEvent::ToolBatch {
        issuing_message_id: 14.into(),
        calls: second,
    });
    for (id, name, args) in [
        ("bash-2", "bash", "python3 nawa.py idea"),
        ("read-2", "read_file", "studio/server/studio.ts"),
        ("search-2", "search_files", "question|choices|file"),
    ] {
        screen.on_event(AgentEvent::ToolStarted {
            id: id.to_string(),
            name: name.to_string(),
            args: args.to_string(),
        });
    }

    let live_rows = |screen: &Screen| -> Vec<String> {
        view::layout(screen, 100, 40, &Theme::dark())
            .lines
            .iter()
            .filter(|line| line.region == Region::Live)
            .map(|line| line.plain_text())
            .collect()
    };

    let running_live = live_rows(&screen);
    assert_eq!(running_live.len(), 5, "{running_live:#?}");
    assert_eq!(running_live[0], "╭─ 3 calls");
    assert!(
        running_live[1].starts_with("│ ") && running_live[1].contains("Bash  python3 nawa.py idea")
    );
    assert!(
        running_live[2].starts_with("│ ")
            && running_live[2].contains("Read  studio/server/studio.ts")
    );
    assert!(
        running_live[3].starts_with("│ ")
            && running_live[3].contains("Searching  question|choices|file")
    );
    assert_eq!(running_live[4], "╰─");
    let running_read_tail: String = running_live[2].chars().skip(4).collect();

    screen.on_event(AgentEvent::ToolResult {
        id: "read-2".to_string(),
        name: "read_file".to_string(),
        output: "STUDIO_CONTENT_SENTINEL".to_string(),
        status: ToolStatus::Ok,
    });

    let partial_live = live_rows(&screen);
    assert_eq!(partial_live.len(), 5, "{partial_live:#?}");
    assert_eq!(partial_live[0], "╭─ 3 calls");
    assert!(partial_live[1].starts_with("│ ") && !partial_live[1].contains('✓'));
    assert_eq!(partial_live[2], format!("│ ✓ {running_read_tail}"));
    assert!(partial_live[3].starts_with("│ ") && !partial_live[3].contains('✓'));
    assert_eq!(partial_live[4], "╰─");

    screen.on_event(AgentEvent::ToolResult {
        id: "search-2".to_string(),
        name: "search_files".to_string(),
        output: "done search-2".to_string(),
        status: ToolStatus::Ok,
    });
    let search_done_live = live_rows(&screen);
    assert_eq!(search_done_live[3], "│ ✓ Searched  question|choices|file");
    assert!(search_done_live[1].contains("Bash  python3 nawa.py idea"));

    screen.on_event(AgentEvent::ToolResult {
        id: "bash-2".to_string(),
        name: "bash".to_string(),
        output: "done bash-2".to_string(),
        status: ToolStatus::Ok,
    });

    let settled_frame = view::layout(&screen, 100, 40, &Theme::dark());
    let live_after: Vec<String> = settled_frame
        .lines
        .iter()
        .filter(|line| line.region == Region::Live)
        .map(|line| line.plain_text())
        .collect();
    assert!(
        !live_after.iter().any(|row| row.contains("Bash  python3")),
        "{live_after:#?}"
    );
    let cement_text: Vec<String> = settled_frame
        .lines
        .iter()
        .filter(|line| line.region == Region::Cement)
        .map(|line| line.plain_text())
        .collect();
    assert_eq!(
        cement_text
            .iter()
            .filter(|row| row.contains("STUDIO_CONTENT_SENTINEL"))
            .count(),
        1
    );
    assert!(cement_text.windows(2).any(|pair| pair[0] == "╭─ 3 calls"));
}

/// A compact activity remains live after a completed read while the agent waits
/// for the model's next event. No reasoning chunk exists, so the gap must not
/// claim the model is thinking.
#[test]
fn state_band_calls_the_post_tool_gap_working() {
    let mut screen = Screen::new();
    screen.set_activity_detail(crate::ui::transcript::ActivityDetail::Compact);
    screen.set_input("inspect the change");
    assert!(screen.submit_input().is_some());
    screen.turn_mut().set_tick(18);
    screen.on_event(AgentEvent::ToolStarted {
        id: "read".into(),
        name: "read_file".into(),
        args: r#"{"absolute_path":"/workspace/src/status.rs"}"#.into(),
    });
    screen.on_event(AgentEvent::ToolResult {
        id: "read".into(),
        name: "read_file".into(),
        output: "ok".into(),
        status: ToolStatus::Ok,
    });

    let state_band = view::layout(&screen, 80, 24, &Theme::dark())
        .lines
        .iter()
        .filter(|line| line.region == pluto_tui::render::Region::StateBand)
        .map(|line| line.plain_text())
        .collect::<Vec<_>>();
    assert!(
        state_band.iter().any(|line| line.contains("Working · 1s")),
        "post-tool activity did not name the active turn: {state_band:#?}"
    );
    assert!(
        !state_band.iter().any(|line| line.contains("Thinking")),
        "post-tool activity claimed reasoning tokens were streaming: {state_band:#?}"
    );
    let live = view::layout(&screen, 80, 24, &Theme::dark())
        .lines
        .iter()
        .filter(|line| line.region == pluto_tui::render::Region::Live)
        .map(|line| line.plain_text())
        .collect::<Vec<_>>();
    assert!(
        !live
            .iter()
            .any(|line| line.contains("Waiting for the model")),
        "activity rail duplicated the band's model wait: {live:#?}"
    );
}

/// Approval is a dedicated decision surface. The one-call heading must use the
/// singular form while the generic state band remains absent.
#[test]
fn state_band_singular_approval_uses_a_singular_verb() {
    let mut screen = Screen::new();
    screen.on_event(AgentEvent::ApprovalRequested {
        issuing_message_id: pluto_engine::history::MessageId::from(1),
        request_id: "singular-approval".into(),
        calls: vec![ApprovalCall {
            id: "call-1".into(),
            name: "bash".into(),
            args: r#"{"command":"cargo test -p pluto-cli"}"#.into(),
            reason: ApprovalReason::ExplicitHostRequest,
        }],
    });

    let frame = view::layout(&screen, 80, 24, &Theme::dark());
    let state_band = frame
        .lines
        .iter()
        .filter(|line| line.region == pluto_tui::render::Region::StateBand)
        .map(|line| line.plain_text())
        .collect::<Vec<_>>();
    assert!(
        state_band.is_empty(),
        "approval rendered a generic state-band row: {state_band:#?}"
    );
    let approval = frame
        .lines
        .iter()
        .filter(|line| line.region == pluto_tui::render::Region::Palette)
        .map(|line| line.plain_text())
        .collect::<Vec<_>>();
    assert!(
        approval
            .iter()
            .any(|line| line.contains("Run this command?")),
        "singular approval heading was not grammatical: {approval:#?}"
    );
    assert!(
        !approval
            .iter()
            .any(|line| line.contains("1 call need approval")),
        "dedicated approval surface retained the plural form: {approval:#?}"
    );
}

/// The freshness text shares the provider-tab row, so its width arithmetic
/// decides whether that row reaches the wrap-pending final column — the
/// property the sweep exists to protect. Narrow terminals must drop the
/// freshness rather than wrap or truncate the tabs it sits beside.
#[test]
fn model_picker_tab_row_yields_its_freshness_before_it_overruns() {
    let mut screen = Screen::new();
    let mut cache = pluto_engine::models::ModelsFile::default();
    publish_refresh(
        &mut screen,
        &mut cache,
        "acme",
        vec![("atlas".into(), tool_model(1))],
        None,
    );
    for width in 10u16..=120 {
        screen.open_model_picker();
        assert_frame_fits_terminal(&screen, width);
        screen.handle_overlay_key(Key::Tab);
        assert_frame_fits_terminal(&screen, width);

        // The gap only binds at the single width where the tabs and the
        // freshness fit end to end and nothing else, so it has to be asserted
        // across the range rather than at one comfortable width.
        let content = inline_content_width(width).expect("width strategy starts at 10");
        for row in view::layout(&screen, content, 24, &Theme::dark())
            .lines
            .iter()
            .map(|line| line.plain_text())
            .filter(|row| row.contains(" acme ") && row.contains("just now"))
        {
            assert!(
                row.contains("  just now"),
                "the freshness ran into the tabs beside it at width {width}: {row:?}"
            );
        }
    }

    // Wide enough for the tabs and the freshness together: both are present.
    screen.open_model_picker();
    screen.handle_overlay_key(Key::Tab);
    let wide = view::layout(&screen, 79, 24, &Theme::dark())
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>();
    assert!(
        wide.iter()
            .any(|row| row.contains(" acme ") && row.contains("^R refresh")),
        "the freshness did not share the tab row when it fit: {wide:#?}"
    );

    // Too narrow for both: the tabs are the control and keep the row.
    let narrow = view::layout(&screen, 20, 24, &Theme::dark())
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>();
    assert!(
        narrow.iter().any(|row| row.contains("acme")),
        "the provider tabs were dropped instead of the freshness: {narrow:#?}"
    );
    assert!(
        !narrow.iter().any(|row| row.contains("^R")),
        "the freshness was kept on a row with no space for it: {narrow:#?}"
    );
}

/// The picker rows for a screen, as plain text.
fn model_picker_rows(screen: &Screen) -> Vec<String> {
    view::layout(screen, 80, 24, &Theme::dark())
        .lines
        .iter()
        .filter(|line| line.region == pluto_tui::render::Region::Palette)
        .map(|line| line.plain_text())
        .collect()
}

/// Publish one real refresh outcome for `provider`, merged by the engine.
///
/// The summary is produced by `apply_discovery`, not written by hand: the
/// picker looks changed models up by *selectable* id, and a test that invented
/// its own ids would keep passing if the engine started emitting bare upstream
/// ids again.
///
/// A failing refresh merges nothing, exactly as production does: the models on
/// screen and the timestamp dating them both belong to the last enumeration
/// that succeeded.
/// A synced provider id is three components and routinely near 50 columns
/// (`openrouter/inclusionai/ling-3.0-flash-sante:free`), which pushed the
/// status line onto a second row on an 80-column terminal — spending a row to
/// restate a provider the user chose once. The line must fit, and what it
/// keeps must be the part that names the model.
///
/// A unit test over the elision ladder cannot see this: the segment's budget
/// is whatever the *other* segments leave, and that arithmetic is the half
/// that was wrong first. This drives the real view.
#[test]
fn a_long_model_id_does_not_push_the_status_line_onto_a_second_row() {
    const FULL: &str = "openrouter/inclusionai/ling-3.0-flash-sante:free";
    const LEAF: &str = "ling-3.0-flash-sante:free";

    let status_rows = |model: &str, width: u16| {
        let mut screen = Screen::new();
        screen.start_session("s-1");
        screen.set_model(model.to_string());
        view::layout(&screen, width, 24, &Theme::dark())
            .lines
            .iter()
            .filter(|line| line.region == pluto_tui::render::Region::Status)
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
    };

    // The budget is whatever the other segments leave, so the width where one
    // more component stops fitting is a single column somewhere in this range.
    // Checking one comfortable width proves nothing: an arithmetic slip of a
    // few columns — forgetting the separator this segment carries, say —
    // survives every width except the two or three it actually changes.
    for width in 40u16..=120 {
        let rows = status_rows(FULL, width);
        // The oracle computes itself: eliding must leave the line no worse
        // than typing the short name by hand would have.
        let floor = status_rows(LEAF, width);
        if floor.len() == 1 {
            assert_eq!(
                rows.len(),
                1,
                "width {width}: the status line wrapped where the model's own \
                 name would have fit: {rows:#?}"
            );
        }
        for row in &rows {
            assert!(
                UnicodeWidthStr::width(row.as_str()) <= width as usize,
                "width {width}: the status row overran the terminal: {row:?}"
            );
        }
        assert!(
            rows.iter().any(|row| row.contains(LEAF)),
            "width {width}: the model's own name was not what survived: {rows:#?}"
        );
    }

    // At the width that prompted this, the provider is what goes.
    let row = status_rows(FULL, 79).join("\n");
    assert!(
        !row.contains("openrouter/"),
        "the provider prefix was kept at a width that could not afford it: {row:?}"
    );
}

/// The other direction: elision is a response to the width available, not a
/// permanent shortening. A terminal with room shows the whole id.
#[test]
fn a_wide_terminal_keeps_the_whole_model_id() {
    let mut screen = Screen::new();
    screen.start_session("s-1");
    screen.set_model("openrouter/inclusionai/ling-3.0-flash-sante:free".to_string());

    let status = view::layout(&screen, 120, 24, &Theme::dark())
        .lines
        .iter()
        .filter(|line| line.region == pluto_tui::render::Region::Status)
        .map(|line| line.plain_text())
        .collect::<Vec<_>>();

    assert_eq!(status.len(), 1, "{status:#?}");
    assert!(
        status[0].contains("openrouter/inclusionai/ling-3.0-flash-sante:free"),
        "a wide terminal shortened an id that fit: {:?}",
        status[0]
    );
}

/// The transcript rows of a screen, as plain text.
fn transcript_rows(screen: &Screen) -> Vec<String> {
    view::layout(screen, 80, 24, &Theme::dark())
        .lines
        .iter()
        .filter(|line| line.region != pluto_tui::render::Region::Palette)
        .map(|line| line.plain_text())
        .collect()
}

/// The startup sweep dials *every* configured provider, so one placeholder
/// endpoint — a local mock server that is not running, say — opened every
/// launch with `refresh failed … no cached models remain`, about a provider
/// the session was never going to use. Nobody asked for that refresh, so its
/// result does not belong in the transcript; the picker still carries it.
#[test]
fn an_unrequested_refresh_failure_stays_out_of_the_transcript() {
    let mut screen = Screen::new();
    screen.start_session("s-1");
    // A configured provider gets a picker tab whether or not it ever
    // enumerated — which is the whole case here.
    screen.set_model_provider_names(vec!["mock".to_string()]);
    let mut cache = pluto_engine::models::ModelsFile::default();
    publish_startup_refresh(
        &mut screen,
        &mut cache,
        "mock",
        Vec::new(),
        Some("could not reach the mock model catalog (network failure)"),
    );

    let transcript = transcript_rows(&screen).join("\n");
    assert!(
        !transcript.contains("refresh failed") && !transcript.contains("mock"),
        "a startup sweep narrated a failure nobody asked for: {transcript:?}"
    );

    // The fact is not lost — it is reported where the question is asked.
    screen.open_model_picker();
    let picker = model_picker_rows(&screen).join("\n");
    assert!(
        picker.contains("mock !") && picker.contains("could not reach the mock model catalog"),
        "the failure was dropped instead of moved: {picker:?}"
    );
}

/// The other half of the same rule: a refresh the user pressed a key for still
/// reports into the transcript, because they are not necessarily looking at the
/// picker when it lands.
#[test]
fn a_requested_refresh_failure_is_still_narrated() {
    let mut screen = Screen::new();
    screen.start_session("s-1");
    let mut cache = pluto_engine::models::ModelsFile::default();
    publish_refresh(
        &mut screen,
        &mut cache,
        "mock",
        Vec::new(),
        Some("could not reach the mock model catalog (network failure)"),
    );

    let transcript = transcript_rows(&screen).join("\n");
    assert!(
        transcript.contains("mock: refresh failed"),
        "a refresh the user asked for went unreported: {transcript:?}"
    );
}

/// A refresh the user asked for, by pressing Ctrl+R in the picker.
fn publish_refresh(
    screen: &mut Screen,
    cache: &mut pluto_engine::models::ModelsFile,
    provider: &str,
    models: Vec<(String, pluto_engine::models::CachedModel)>,
    failure: Option<&str>,
) {
    publish_refresh_for_reason(
        screen,
        cache,
        provider,
        models,
        failure,
        pluto_engine::models::RefreshReason::PickerAction,
    );
}

/// The sweep that runs at launch across every configured provider, which no
/// one asked for.
fn publish_startup_refresh(
    screen: &mut Screen,
    cache: &mut pluto_engine::models::ModelsFile,
    provider: &str,
    models: Vec<(String, pluto_engine::models::CachedModel)>,
    failure: Option<&str>,
) {
    publish_refresh_for_reason(
        screen,
        cache,
        provider,
        models,
        failure,
        pluto_engine::models::RefreshReason::Startup,
    );
}

fn publish_refresh_for_reason(
    screen: &mut Screen,
    cache: &mut pluto_engine::models::ModelsFile,
    provider: &str,
    models: Vec<(String, pluto_engine::models::CachedModel)>,
    failure: Option<&str>,
    reason: pluto_engine::models::RefreshReason,
) {
    let status = match failure {
        Some(reason) => pluto_engine::models::ProviderRefreshStatus::Failed {
            kind: pluto_engine::models::ProviderFailureKind::Provider,
            reason: reason.to_string(),
            cached_models: cache.providers.get(provider).map_or(0, BTreeMap::len),
        },
        None => pluto_engine::models::ProviderRefreshStatus::Updated(
            pluto_engine::models::apply_sync(cache, provider, models),
        ),
    };
    let catalog = cache
        .descriptors()
        .collect::<std::collections::BTreeMap<_, _>>();
    screen.set_model_catalog(&catalog);
    screen.note_model_refresh(&pluto_engine::models::RefreshReport {
        cache: cache.clone(),
        outcomes: vec![pluto_engine::models::ProviderOutcome {
            provider: provider.to_string(),
            status,
            issues: Vec::new(),
        }],
        metadata: pluto_engine::models::MetadataStatus::Fresh,
        cache_write: pluto_engine::models::CacheWriteStatus::Saved,
        generation: 0,
        reason,
    });
}

fn tool_model(context: u32) -> pluto_engine::models::CachedModel {
    pluto_engine::models::CachedModel {
        max_context_size: Some(context),
        ..pluto_engine::models::CachedModel::default()
    }
}

/// The picker stored the *sentence* "Updated just now" and replayed it into
/// every later open, so a catalog synced hours ago still claimed to be current
/// — and the claim got louder the more stale it was. The age must be derived
/// from the enumeration timestamp at the moment it is read.
#[test]
fn model_picker_ages_the_catalog_instead_of_replaying_just_now() {
    let mut screen = Screen::new();
    let mut cache = pluto_engine::models::ModelsFile::default();
    publish_refresh(
        &mut screen,
        &mut cache,
        "acme",
        vec![("atlas".into(), tool_model(1))],
        None,
    );
    screen.open_model_picker();
    // Tab off "All" onto the provider whose freshness is in question.
    screen.handle_overlay_key(Key::Tab);

    let fresh = model_picker_rows(&screen).join("\n");
    assert!(
        fresh.contains("just now"),
        "a refresh that just landed did not read as current: {fresh:?}"
    );

    // Two minutes pass and the picker is reopened, exactly as it would be on
    // the next `/model`.
    let now = screen.model_refresh().now_unix();
    screen.model_refresh_mut().observe_now(now + 125);
    screen.open_model_picker();
    screen.handle_overlay_key(Key::Tab);

    let later = model_picker_rows(&screen).join("\n");
    assert!(
        later.contains("2m ago"),
        "the catalog age did not advance with the clock: {later:?}"
    );
    assert!(
        !later.contains("just now") && !later.contains("Updated just now"),
        "a stale catalog still claimed to be current: {later:?}"
    );
}

/// A refresh that changed nothing must not spend a permanent line on
/// `0 added, 0 changed, 0 removed`, directly under a fixed key hint it reads
/// identically to. Silence is the correct report.
#[test]
fn model_picker_reports_nothing_when_a_refresh_changed_nothing() {
    let mut screen = Screen::new();
    let mut cache = pluto_engine::models::ModelsFile::default();
    let models = vec![("atlas".to_string(), tool_model(1))];
    publish_refresh(&mut screen, &mut cache, "acme", models.clone(), None);
    // The second refresh finds the same catalog: nothing added, changed, or
    // removed.
    publish_refresh(&mut screen, &mut cache, "acme", models, None);
    screen.open_model_picker();

    let rows = model_picker_rows(&screen);
    let rendered = rows.join("\n");
    assert!(
        !rendered.contains("0 added") && !rendered.contains("removed"),
        "an empty delta was still narrated: {rendered:?}"
    );
    assert!(
        !rendered.contains("NEW") && !rendered.contains("CHANGED"),
        "an unchanged catalog annotated its rows: {rendered:?}"
    );
    // Asserting the absence of particular words cannot see a line whose
    // wording nobody predicted, and the line this replaced was two rows of
    // exactly that kind. Assert the geometry instead: the model rows begin
    // immediately under the tabs, so a quiet refresh has spent no row at all.
    let tabs = rows
        .iter()
        .position(|row| row.contains(" All "))
        .unwrap_or_else(|| panic!("the provider tabs are missing: {rows:#?}"));
    let first_model = rows
        .iter()
        .position(|row| row.contains("atlas"))
        .unwrap_or_else(|| panic!("the model rows are missing: {rows:#?}"));
    assert_eq!(
        first_model,
        tabs + 1,
        "a refresh that changed nothing still spent a row: {rows:#?}"
    );
}

/// The delta was reported as counts on a line of its own, which named nothing
/// the reader could select. It belongs on the rows the refresh produced — and
/// only on those rows.
#[test]
fn model_picker_marks_only_the_models_a_refresh_produced() {
    let mut screen = Screen::new();
    let mut cache = pluto_engine::models::ModelsFile::default();
    publish_refresh(
        &mut screen,
        &mut cache,
        "acme",
        vec![("atlas".into(), tool_model(1))],
        None,
    );
    publish_refresh(
        &mut screen,
        &mut cache,
        "acme",
        vec![
            ("atlas".into(), tool_model(1)),
            ("nova".into(), tool_model(2)),
        ],
        None,
    );
    screen.open_model_picker();

    let rows = model_picker_rows(&screen);
    let nova = rows
        .iter()
        .find(|row| row.contains("nova"))
        .unwrap_or_else(|| panic!("the added model is missing from the picker: {rows:#?}"));
    assert!(
        nova.contains("NEW"),
        "the added model was not marked: {nova:?}"
    );
    let atlas = rows
        .iter()
        .find(|row| row.contains("atlas"))
        .unwrap_or_else(|| panic!("the untouched model is missing: {rows:#?}"));
    assert!(
        !atlas.contains("NEW") && !atlas.contains("CHANGED"),
        "an untouched model was marked as changed: {atlas:?}"
    );
}

/// A failed provider was one clause inside a run-on status sentence joined by
/// the same separator its own fields used. It has to be visible on the tab it
/// belongs to, and it must say what survived.
#[test]
fn model_picker_marks_a_failed_provider_and_says_what_survived() {
    let mut screen = Screen::new();
    let mut cache = pluto_engine::models::ModelsFile::default();
    publish_refresh(
        &mut screen,
        &mut cache,
        "acme",
        vec![("atlas".into(), tool_model(1))],
        None,
    );
    publish_refresh(
        &mut screen,
        &mut cache,
        "acme",
        vec![("atlas".into(), tool_model(1))],
        Some("401 Unauthorized"),
    );
    screen.open_model_picker();

    let rows = model_picker_rows(&screen);
    let rendered = rows.join("\n");
    assert!(
        rows.iter().any(|row| row.contains("acme !")),
        "the failed provider's tab was not marked: {rendered:?}"
    );
    assert!(
        rendered.contains("401 Unauthorized") && rendered.contains("1 cached model still listed"),
        "the failure did not say what survived it: {rendered:?}"
    );
}

/// Every way a compact reasoning window closes must produce the same thing:
/// a `▸ thought for Ns` receipt that holds its text for `ctrl+o` and none of
/// it on screen.
///
/// Two defects met here. The answer and tool paths closed the window while the
/// activity's call list was still empty and kept the text in an
/// `ActivityReceipt` they never cemented, dropping it outright. The three
/// turn-enders did not close the window at all, so `cement_live` turned the
/// live activity into a rail captioned with the thought's first sentence —
/// no receipt, no duration, and the text on screen in the mode that hides it.
///
/// Driven through the key route, not `expand_latest`: the defect in the first
/// pair is that the receipt the key lands on holds no text, which a direct
/// call to the expansion helper would report just as happily either way.
#[test]
fn compact_reasoning_settles_into_one_receipt_however_its_window_closed() {
    const THOUGHT: &str = "I will inspect the workspace layout before editing anything, \
         because the crate boundaries decide where this change belongs.";
    // 25 ticks of the 80 ms render clock: the two seconds the receipt reports.
    const TICKS: usize = 25;
    const WINDOW: Duration = Duration::from_secs(2);

    for (label, close_window) in [
        (
            "the turn's first tool start",
            &(|state: &mut UiState| {
                state.screen_mut().on_event(AgentEvent::ToolStarted {
                    id: "call-1".into(),
                    name: "bash".into(),
                    args: serde_json::json!({ "command": "ls" }).to_string(),
                });
                state.screen_mut().on_event(AgentEvent::ToolResult {
                    id: "call-1".into(),
                    name: "bash".into(),
                    output: "src\nCargo.toml".into(),
                    status: ToolStatus::Ok,
                });
            }) as &dyn Fn(&mut UiState),
        ),
        (
            "the first answer chunk",
            &(|state: &mut UiState| {
                state.screen_mut().on_text_chunk("Here is the plan.".into());
            }),
        ),
        // A turn that only ever reasoned closes its window at the turn end
        // instead, through `cement_live`.
        ("the end of the turn", &(|_: &mut UiState| {})),
    ] {
        let mut state = UiState::new(test_registry());
        state
            .screen_mut()
            .set_activity_detail(ActivityDetail::Compact);
        state.screen_mut().on_reasoning_chunk(THOUGHT.into());
        state.screen_mut().turn_mut().set_tick(TICKS);
        close_window(&mut state);
        state.screen_mut().on_event(AgentEvent::PromptTurnComplete {
            response: String::new(),
        });

        // The receipt is the thought's durable record: one of them, carrying
        // the text, stamped with how long the window was open.
        let receipts: Vec<(Duration, String)> = state
            .screen()
            .transcript()
            .cemented()
            .iter()
            .filter_map(|item| match &item.content {
                LiveContent::ThoughtReceipt { elapsed, thought } => {
                    Some((*elapsed, thought.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            receipts.len(),
            1,
            "{label}: expected exactly one thought receipt, got {:?}",
            cemented_kinds(&state)
        );
        assert_eq!(receipts[0].1, THOUGHT, "{label}: the receipt lost its text");
        assert_eq!(
            receipts[0].0, WINDOW,
            "{label}: the receipt reports the wrong duration"
        );

        // None of the text on screen; all of it one `ctrl+o` away. The key
        // walks back through unexpanded items, so a tool receipt cemented
        // after the thought is reached first.
        let rendered = compact_frame_lines(state.screen(), 90).join("\n");
        assert!(
            !rendered.contains("crate boundaries"),
            "{label}: compact mode showed the thought it hides: {rendered}"
        );
        let mut revealed = false;
        for _ in 0..4 {
            state.reduce(UiEvent::Key(Key::Ctrl('o')));
            revealed = expansion_holds(&state, THOUGHT);
            if revealed {
                break;
            }
        }
        assert!(
            revealed,
            "{label}: ctrl+o never revealed the thought: {:?}",
            cemented_kinds(&state)
        );
    }
}

/// The cemented transcript as debug strings, for a failure to report.
fn cemented_kinds(state: &UiState) -> Vec<String> {
    state
        .screen()
        .transcript()
        .cemented()
        .iter()
        .map(|item| format!("{:?}", item.content))
        .collect()
}

/// Whether some expansion companion in the transcript carries `thought`,
/// whichever kind of block produced it.
fn expansion_holds(state: &UiState, thought: &str) -> bool {
    state
        .screen()
        .transcript()
        .cemented()
        .iter()
        .any(|item| match &item.content {
            LiveContent::ReasoningExpanded(text) => text.contains(thought),
            LiveContent::ActivityExpanded(activity) => activity.reasoning.text().contains(thought),
            _ => false,
        })
}

fn reduce_agent(state: &mut UiState, event: AgentEvent) {
    state.reduce(UiEvent::App(PlutoEvent::Agent(event)));
}

fn start_picker_follow_up(state: &mut UiState) -> (SubagentId, u16, SubagentActionRequestId) {
    state.reduce(UiEvent::Key(Key::Alt('a')));
    state.reduce(UiEvent::Key(Key::Char('f')));
    state.reduce(UiEvent::Paste("Continue this work.".to_string()));
    let effects = state.reduce(UiEvent::Key(Key::Enter));
    match effects.as_slice() {
        [
            UiEffect::ExecuteSubagentAction {
                id,
                ordinal,
                request,
                action: SubagentAction::FollowUp(text),
            },
        ] if text == "Continue this work." => (id.clone(), *ordinal, *request),
        effects => panic!("expected follow-up action, got {effects:?}"),
    }
}

fn subagent_spawned_run(
    id: &SubagentId,
    ordinal: u16,
    child_session_id: &str,
    status: SubagentStatus,
) -> AgentEvent {
    AgentEvent::Subagent {
        id: id.clone(),
        ordinal,
        event: Box::new(SubagentEvent::Spawned {
            snapshot: SubagentSnapshot {
                id: id.clone(),
                ordinal,
                agent: "reviewer".to_string(),
                title: "Review".to_string(),
                mode: SubagentMode::Spawn,
                status,
            },
            occurrence: ToolCallOccurrence {
                parent_session_id: "root".to_string(),
                issuing_message_id: MessageId::from(i64::from(ordinal)),
                call_id: ToolCallId::from(format!("delegate-{ordinal}")),
            },
            model: "test/model".to_string(),
            child_session_id: child_session_id.to_string(),
        }),
    }
}

fn subagent_terminal_run(id: &SubagentId, ordinal: u16, child_session_id: &str) -> AgentEvent {
    AgentEvent::Subagent {
        id: id.clone(),
        ordinal,
        event: Box::new(SubagentEvent::Terminal {
            snapshot: SubagentSnapshot {
                id: id.clone(),
                ordinal,
                agent: "reviewer".to_string(),
                title: "Review".to_string(),
                mode: SubagentMode::Spawn,
                status: SubagentStatus::Finished(TerminalStatus::Completed),
            },
            outcome: SubagentOutcome {
                status: TerminalStatus::Completed,
                summary: format!("{child_session_id} completed"),
                changed_files: ChangedFiles::default(),
                verification: Vec::new(),
                unresolved: Vec::new(),
                truncation: OutcomeTruncation::default(),
            },
            usage: BudgetUsage::default(),
        }),
    }
}

fn ui_state_frame(state: &UiState, width: u16, height: u16) -> String {
    view::layout(state.screen(), width, height, &Theme::dark())
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n")
}

fn register_unspawned_delegate(
    state: &mut UiState,
    child_id: &SubagentId,
    ordinal: u16,
    message_id: pluto_engine::history::MessageId,
    call_id: &str,
) {
    reduce_agent(
        state,
        AgentEvent::ToolBatch {
            issuing_message_id: message_id,
            calls: vec![ToolBatchCall {
                id: call_id.to_string(),
                name: "delegate".to_string(),
            }],
        },
    );
    reduce_agent(
        state,
        AgentEvent::ToolStarted {
            id: call_id.to_string(),
            name: "delegate".to_string(),
            args: r#"{"agent":"reviewer","prompt":"Review the module","mode":"spawn"}"#.into(),
        },
    );
    reduce_agent(
        state,
        AgentEvent::ToolResult {
            id: call_id.to_string(),
            name: "delegate".to_string(),
            output: serde_json::json!({
                "id": child_id.as_ref(),
                "ordinal": ordinal,
                "outcome": serde_json::Value::Null
            })
            .to_string(),
            status: ToolStatus::Ok,
        },
    );
}

fn spawn_for_occurrence(
    child_id: SubagentId,
    ordinal: u16,
    message_id: pluto_engine::history::MessageId,
    call_id: &str,
) -> AgentEvent {
    AgentEvent::Subagent {
        id: child_id.clone(),
        ordinal,
        event: Box::new(SubagentEvent::Spawned {
            snapshot: pluto_engine::tools::subagent::SubagentSnapshot {
                id: child_id.clone(),
                ordinal,
                agent: "reviewer".to_string(),
                title: "late child arrival".to_string(),
                mode: pluto_engine::history::SubagentMode::Spawn,
                status: pluto_engine::tools::subagent::SubagentStatus::Working,
            },
            occurrence: pluto_engine::history::ToolCallOccurrence {
                parent_session_id: "root".to_string(),
                issuing_message_id: message_id,
                call_id: pluto_engine::providers::ToolCallId::from(call_id),
            },
            model: "test/model".to_string(),
            child_session_id: format!("child-{ordinal}"),
        }),
    }
}

// A result is held in its batch while a sibling is unresolved. A delayed
// `Spawned` event must refresh the child index before the send row cements.
#[test]
fn a_late_spawn_updates_a_held_send_row_before_batch_cement() {
    let child_id = SubagentId::try_from(format!("sa_{:032x}", 4)).unwrap();
    let mut state = UiState::new(test_registry());
    state.start_session("root");
    let delegate_message = pluto_engine::history::MessageId::from(55);
    register_unspawned_delegate(&mut state, &child_id, 4, delegate_message, "delegate-4");

    let send_message = pluto_engine::history::MessageId::from(56);
    reduce_agent(
        &mut state,
        AgentEvent::ToolBatch {
            issuing_message_id: send_message,
            calls: vec![
                ToolBatchCall {
                    id: "send-4".to_string(),
                    name: "subagent_send".to_string(),
                },
                ToolBatchCall {
                    id: "sibling-bash".to_string(),
                    name: "bash".to_string(),
                },
            ],
        },
    );
    reduce_agent(
        &mut state,
        AgentEvent::ToolStarted {
            id: "send-4".to_string(),
            name: "subagent_send".to_string(),
            args: serde_json::json!({"id": child_id.as_ref(), "text": "Stop and report."})
                .to_string(),
        },
    );
    reduce_agent(
        &mut state,
        AgentEvent::ToolStarted {
            id: "sibling-bash".to_string(),
            name: "bash".to_string(),
            args: r#"{"command":"true"}"#.to_string(),
        },
    );
    reduce_agent(
        &mut state,
        AgentEvent::ToolResult {
            id: "send-4".to_string(),
            name: "subagent_send".to_string(),
            output: r#"{"route":"steered"}"#.to_string(),
            status: ToolStatus::Ok,
        },
    );
    assert!(state.screen().transcript().cemented().iter().all(|item| {
        !matches!(&item.content, LiveContent::ToolComplete { name, .. } if name == "subagent_send")
    }));

    reduce_agent(
        &mut state,
        spawn_for_occurrence(child_id, 4, delegate_message, "delegate-4"),
    );
    reduce_agent(
        &mut state,
        AgentEvent::ToolResult {
            id: "sibling-bash".to_string(),
            name: "bash".to_string(),
            output: "done".to_string(),
            status: ToolStatus::Ok,
        },
    );

    let frame = ui_state_frame(&state, 120, 32);
    assert!(frame.contains("Sent to  #4 reviewer"), "{frame}");
    assert!(
        !frame.contains("Sent to  sa_00000000…"),
        "the held row kept its fallback id: {frame}"
    );
}

// Late child facts update later rows only; cemented send and cancel rows keep
// their snapshots, including the expanded cancel output.
#[test]
fn a_late_spawn_preserves_cemented_send_cancel_rows_and_cancel_expansion() {
    let child_id = SubagentId::try_from(format!("sa_{:032x}", 4)).unwrap();
    let child_id_text = child_id.to_string();
    let mut state = UiState::new(test_registry());
    state.start_session("root");
    let delegate_message = pluto_engine::history::MessageId::from(65);
    register_unspawned_delegate(&mut state, &child_id, 4, delegate_message, "delegate-4");

    reduce_agent(
        &mut state,
        AgentEvent::ToolStarted {
            id: "send-4".to_string(),
            name: "subagent_send".to_string(),
            args: serde_json::json!({"id": child_id.as_ref(), "text": "Stop and report."})
                .to_string(),
        },
    );
    reduce_agent(
        &mut state,
        AgentEvent::ToolResult {
            id: "send-4".to_string(),
            name: "subagent_send".to_string(),
            output: r#"{"route":"steered"}"#.to_string(),
            status: ToolStatus::Ok,
        },
    );
    reduce_agent(
        &mut state,
        AgentEvent::ToolStarted {
            id: "cancel-4".to_string(),
            name: "subagent_cancel".to_string(),
            args: serde_json::json!({"ids": [child_id.as_ref()]}).to_string(),
        },
    );
    reduce_agent(
        &mut state,
        AgentEvent::ToolResult {
            id: "cancel-4".to_string(),
            name: "subagent_cancel".to_string(),
            output: serde_json::json!({
                "cancelled": [],
                "failed": [[child_id.as_ref(), {
                    "code": "CleanupIncomplete",
                    "message": format!(
                        "{}FROZEN_EXPANSION_SENTINEL",
                        "the cancellation deadline passed while the writer lease remained active; ".repeat(5)
                    )
                }]]
            })
            .to_string(),
            status: ToolStatus::Ok,
        },
    );
    let before_spawn = ui_state_frame(&state, 120, 32);
    assert!(
        before_spawn.contains("Sent to  sa_00000000…"),
        "{before_spawn}"
    );
    assert!(
        before_spawn.contains("Cancelled  sa_00000000…"),
        "{before_spawn}"
    );
    assert!(
        !before_spawn.contains("FROZEN_EXPANSION_SENTINEL"),
        "{before_spawn}"
    );

    reduce_agent(
        &mut state,
        spawn_for_occurrence(child_id, 4, delegate_message, "delegate-4"),
    );
    let after_spawn = ui_state_frame(&state, 120, 32);
    assert!(
        after_spawn.contains("Sent to  sa_00000000…"),
        "{after_spawn}"
    );
    assert!(
        after_spawn.contains("Cancelled  sa_00000000…"),
        "{after_spawn}"
    );
    assert!(
        !after_spawn.contains("FROZEN_EXPANSION_SENTINEL"),
        "{after_spawn}"
    );
    assert!(
        !after_spawn.contains("child #4 ["),
        "the launch attachment was duplicated after child status became visible: {after_spawn}"
    );
    assert!(
        after_spawn.contains("#4 reviewer · Working · late child arrival"),
        "the active child title and task remain visible: {after_spawn}"
    );
    assert!(!after_spawn.contains(&child_id_text), "{after_spawn}");

    state.reduce(UiEvent::Key(Key::Ctrl('o')));
    let expanded = ui_state_frame(&state, 120, 32);
    assert!(
        expanded.contains("↳ Cancelled sa_00000000… — 1 of 1 failed — full output"),
        "{expanded}"
    );
    assert!(
        expanded.contains("sa_00000000… CleanupIncomplete:"),
        "{expanded}"
    );
    assert!(expanded.contains("FROZEN_EXPANSION_SENTINEL"), "{expanded}");
    assert!(
        !expanded.contains("child #4 ["),
        "expansion reintroduced the redundant launch attachment: {expanded}"
    );
    assert!(
        expanded.contains("#4 reviewer · Working · late child arrival"),
        "expansion lost the active child title and task: {expanded}"
    );
    assert!(!expanded.contains(&child_id_text), "{expanded}");
}

// Long report rows stay one bounded collapsed line while `ctrl+o` reaches
// their retained text. The result summary spans lines in the tool payload;
// the final one must survive the report's one-line presentation.
#[test]
fn subagent_reports_clip_only_the_collapsed_rows_and_expand_the_full_text() {
    let result_tail = "TRAILING_SUMMARY_SENTINEL";
    let long = format!("{}\n{result_tail}", "界 reviewer evidence ".repeat(12));
    let report_cases = [
        (
            "subagent_result",
            r#"{"mode":"all"}"#.to_string(),
            serde_json::json!({
                "finished": [["sa_000102030405060708090a0b0c0d0e0f", {
                    "status": "completed",
                    "summary": long,
                    "changed_files": {"tracked": [], "shared": [],
                                      "untracked_writes_possible": false, "truncated": false},
                    "verification": [], "unresolved": [],
                    "truncation": {"summary": false, "verification": false, "unresolved": false}
                }]],
                "pending": [], "failed": [], "timed_out": false
            })
            .to_string(),
            result_tail,
        ),
        (
            "subagent_cancel",
            serde_json::json!({"ids": ["sa_000102030405060708090a0b0c0d0e0f"]}).to_string(),
            serde_json::json!({
                "cancelled": [],
                "failed": [["sa_000102030405060708090a0b0c0d0e0f", {
                    "code": "CleanupIncomplete",
                    "message": format!("{}CANCEL_FAILURE_SENTINEL", "界 cleanup remained in flight ".repeat(10))
                }]]
            })
            .to_string(),
            "CANCEL_FAILURE_SENTINEL",
        ),
        (
            "subagent_status",
            "{}".to_string(),
            serde_json::json!({
                "subagents": [{
                    "ordinal": 4,
                    "agent": "reviewer",
                    "title": format!("{}STATUS_TITLE_SENTINEL", "界 status detail ".repeat(10)),
                    "status": {"state": "working", "detail": null}
                }],
                "failed": [], "failed_rows": []
            })
            .to_string(),
            "STATUS_TITLE_SENTINEL",
        ),
    ];

    for (name, args, output, tail) in report_cases {
        let mut state = UiState::new(test_registry());
        reduce_agent(
            &mut state,
            AgentEvent::ToolStarted {
                id: "report".to_string(),
                name: name.to_string(),
                args,
            },
        );
        reduce_agent(
            &mut state,
            AgentEvent::ToolResult {
                id: "report".to_string(),
                name: name.to_string(),
                output,
                status: ToolStatus::Ok,
            },
        );
        let collapsed = ui_state_frame(&state, 160, 48);
        assert!(
            collapsed.contains("ctrl+o to expand"),
            "{name}: {collapsed}"
        );
        assert!(!collapsed.contains(tail), "{name}: {collapsed}");

        state.reduce(UiEvent::Key(Key::Ctrl('o')));
        let expanded = ui_state_frame(&state, 160, 48);
        assert!(expanded.contains(tail), "{name}: {expanded}");
    }
}

// Awaited completion totals render from the durable tool result, so a live
// row and a restored row report the same usage and elapsed time.
#[test]
fn awaited_delegate_completion_metrics_render_and_restore_from_the_result() {
    let call_id = pluto_engine::providers::ToolCallId::from("delegate-await");
    let args = serde_json::json!({
        "agent": "reviewer",
        "prompt": "Audit the saved request path.",
        "mode": "await",
        "title": "Saved request audit"
    })
    .to_string();
    let output = serde_json::json!({
        "id": "sa_000102030405060708090a0b0c0d0e0f",
        "ordinal": 2,
        "outcome": {
            "status": "completed",
            "summary": "The saved request path passed.",
            "changed_files": {"tracked": ["runner.rs"], "shared": [],
                              "untracked_writes_possible": false, "truncated": false},
            "verification": [], "unresolved": [],
            "truncation": {"summary": false, "verification": false, "unresolved": false}
        },
        "reported_input_tokens": 1_200,
        "reported_output_tokens": 300,
        "elapsed_ms": 12_900
    })
    .to_string();

    let mut live = UiState::new(test_registry());
    live.start_session("root");
    reduce_agent(
        &mut live,
        AgentEvent::ToolStarted {
            id: call_id.as_str().to_string(),
            name: "delegate".to_string(),
            args: args.clone(),
        },
    );
    reduce_agent(
        &mut live,
        AgentEvent::ToolResult {
            id: call_id.as_str().to_string(),
            name: "delegate".to_string(),
            output: output.clone(),
            status: ToolStatus::Ok,
        },
    );
    let live_frame = ui_state_frame(&live, 140, 32);
    assert!(
        live_frame.contains("completed · 1 file · 1500 tokens · 12s"),
        "{live_frame}"
    );

    let mut restored = UiState::new(test_registry());
    restored.start_session("root");
    let entries = vec![
        pluto_engine::history::IdentifiedHistoryEntry {
            id: pluto_engine::history::MessageId::from(1),
            entry: pluto_engine::history::HistoryEntry::Message(pluto_engine::history::Message {
                role: pluto_engine::history::Role::Assistant,
                content: String::new(),
                tool_call_id: None,
                tool_calls: vec![pluto_engine::providers::ToolCall {
                    id: call_id.clone(),
                    name: "delegate".to_string(),
                    args: pluto_engine::providers::ToolCallArgs::from(args),
                }],
                reasoning: None,
                tool_status: None,
            }),
        },
        pluto_engine::history::IdentifiedHistoryEntry {
            id: pluto_engine::history::MessageId::from(2),
            entry: pluto_engine::history::HistoryEntry::Message(pluto_engine::history::Message {
                role: pluto_engine::history::Role::Tool,
                content: output,
                tool_call_id: Some(call_id.as_str().to_string()),
                tool_calls: Vec::new(),
                reasoning: None,
                tool_status: Some(pluto_engine::history::ToolOutcome::Ok),
            }),
        },
    ];
    restored.restore_identified_transcript(&entries, 20);
    let restored_frame = ui_state_frame(&restored, 140, 32);
    assert!(
        restored_frame.contains("completed · 1 file · 1500 tokens · 12s"),
        "{restored_frame}"
    );

    let mut invalid = UiState::new(test_registry());
    reduce_agent(
        &mut invalid,
        AgentEvent::ToolStarted {
            id: "legacy-await".to_string(),
            name: "delegate".to_string(),
            args: r#"{"agent":"reviewer","mode":"await"}"#.to_string(),
        },
    );
    reduce_agent(
        &mut invalid,
        AgentEvent::ToolResult {
            id: "legacy-await".to_string(),
            name: "delegate".to_string(),
            output: serde_json::json!({
                "id": "sa_000102030405060708090a0b0c0d0e0f",
                "ordinal": 2,
                "outcome": {
                    "status": "completed",
                    "summary": "The old result remains readable.",
                    "changed_files": {"tracked": [], "shared": [],
                                      "untracked_writes_possible": false, "truncated": false}
                },
                "reported_input_tokens": "unavailable",
                "reported_output_tokens": 300,
                "elapsed_ms": 12_900
            })
            .to_string(),
            status: ToolStatus::Ok,
        },
    );
    let invalid_frame = ui_state_frame(&invalid, 140, 32);
    assert!(
        invalid_frame.contains("The old result remains readable."),
        "{invalid_frame}"
    );
    assert!(!invalid_frame.contains(" tokens · "), "{invalid_frame}");
}

#[test]
fn child_session_view_rows_never_exceed_the_terminal_width() {
    use crate::ui::screen::statusline::UiLayout;

    for ui_layout in [UiLayout::Transcript, UiLayout::Zen] {
        for width in 1..=40u16 {
            let mut screen = crate::ui::test_utils::screen_with_child_session(ui_layout, 100);
            for scrolled in [false, true] {
                if scrolled {
                    view::normalize(&mut screen, &Theme::dark(), width, 14);
                    for _ in 0..40 {
                        screen.handle_overlay_key(Key::PageUp);
                    }
                }
                let frame = view::layout(&screen, width, 14, &Theme::dark());
                for line in frame
                    .lines
                    .iter()
                    .filter(|line| line.region == Region::Palette)
                {
                    let text = line.plain_text();
                    assert!(
                        UnicodeWidthStr::width(text.as_str()) <= usize::from(width),
                        "{ui_layout:?} width {width}, scrolled {scrolled}: {text:?}"
                    );
                }
            }
        }
    }
}

/// A background command's terminal `AgentEvent::Progress` can arrive while a
/// compact rail still has unresolved `•` rows. Settling that rail into an
/// `ActivityReceipt` cements rows no later result can revise and drops their
/// `ToolResult`s; the reducer must keep the rail live so each result lands on
/// its own row once.
#[test]
fn progress_beside_unresolved_compact_rail_renders_each_tool_result_once() {
    let mut state = UiState::new(test_registry());
    state
        .screen_mut()
        .set_activity_detail(ActivityDetail::Compact);
    state.screen_mut().set_input("run background checks");
    assert_eq!(
        state.reduce(UiEvent::Key(Key::Enter)),
        vec![UiEffect::SubmitPrompt("run background checks".to_string())]
    );

    for (id, command) in [("bg-check-a", "sleep 101"), ("bg-check-b", "sleep 102")] {
        reduce_agent(
            &mut state,
            AgentEvent::ToolStarted {
                id: id.to_string(),
                name: "bash".to_string(),
                args: format!(r#"{{"command":"{command}","run_in_background":true}}"#),
            },
        );
    }
    assert!(state.screen().transcript().has_unresolved_rail());

    reduce_agent(
        &mut state,
        AgentEvent::Progress("Background command finished (exit 0)".to_string()),
    );

    assert!(state.screen().turn().is_busy());
    assert!(!state.screen().turn().is_cancelling());
    assert!(matches!(
        state.screen().transcript().live(),
        LiveContent::Activity(activity) if activity.calls.iter().all(|call| call.status.is_none())
    ));
    assert!(
        state
            .screen()
            .transcript()
            .cemented()
            .iter()
            .all(|item| !matches!(item.content, LiveContent::ActivityReceipt(_)))
    );

    for (id, output) in [("bg-check-a", "alpha done"), ("bg-check-b", "beta done")] {
        reduce_agent(
            &mut state,
            AgentEvent::ToolResult {
                id: id.to_string(),
                name: "bash".to_string(),
                output: output.to_string(),
                status: ToolStatus::Ok,
            },
        );
    }
    reduce_agent(
        &mut state,
        AgentEvent::PromptTurnComplete {
            response: "Background jobs running.".to_string(),
        },
    );

    assert!(!state.screen().turn().is_busy());
    let mut rendered_calls = Vec::new();
    for item in state.screen().transcript().cemented() {
        match &item.content {
            LiveContent::ActivityReceipt(activity) | LiveContent::Activity(activity) => {
                rendered_calls.extend(activity.calls.iter());
            }
            _ => {}
        }
    }
    for (id, output) in [("bg-check-a", "alpha done"), ("bg-check-b", "beta done")] {
        let matching: Vec<_> = rendered_calls.iter().filter(|call| call.id == id).collect();
        assert_eq!(matching.len(), 1, "{id} appeared {matching:?}");
        assert_eq!(matching[0].status, Some(ToolStatus::Ok));
        assert_eq!(matching[0].output, output);
    }

    let frame = ui_state_frame(&state, 100, 32);
    for command in ["sleep 101", "sleep 102"] {
        assert_eq!(
            frame.matches(command).count(),
            1,
            "{command} rendered wrong number of times:\n{frame}"
        );
    }
}

/// Opening, refreshing, and closing the `/bg` background job view while a compact
/// tool rail has unresolved calls must never settle or cement that live rail,
/// and a late snapshot after `Esc` must never reopen the overlay.
#[test]
fn background_job_view_refresh_never_cements_live_rail_or_reopens_after_esc() {
    use std::time::{Duration, Instant};

    use pluto_engine::tools::{
        BackgroundJobDetail, BackgroundJobSummary, BackgroundOutputLine, BackgroundTaskStatus,
        BackgroundUiSnapshot,
    };

    fn snap(tag: usize) -> BackgroundUiSnapshot {
        let summary = BackgroundJobSummary {
            task_id: "bg_00000000000000000000000000000009".to_string(),
            status: BackgroundTaskStatus::Running,
            owner: "root".to_string(),
            command_preview: "cargo run --watch".to_string(),
            started_at: Instant::now() - Duration::from_secs(20),
            ended_at: None,
            exit_code: None,
            signal: None,
            is_active: true,
        };
        BackgroundUiSnapshot {
            jobs: vec![summary.clone()],
            detail: Some(BackgroundJobDetail {
                summary,
                command: "cargo run --watch".to_string(),
                command_truncated: false,
                lines: vec![BackgroundOutputLine {
                    elapsed_secs: tag as u64,
                    text: format!("line {tag}"),
                }],
                has_more_lines: false,
                detail: None,
            }),
        }
    }

    let registry = test_registry();
    let mut state = UiState::new(registry.clone());
    state.screen_mut().start_session("bg-view-seed");
    state
        .screen_mut()
        .set_activity_detail(ActivityDetail::Compact);
    state.screen_mut().set_input("run background jobs");
    assert_eq!(
        state.reduce(UiEvent::Key(Key::Enter)),
        vec![UiEffect::SubmitPrompt("run background jobs".to_string())]
    );
    for (id, command) in [("seed-a", "sleep 50"), ("seed-b", "sleep 60")] {
        reduce_agent(
            &mut state,
            AgentEvent::ToolStarted {
                id: id.to_string(),
                name: "bash".to_string(),
                args: format!(r#"{{"command":"{command}"}}"#),
            },
        );
    }
    assert!(state.screen().transcript().has_unresolved_rail());
    let cemented_before = state.screen().transcript().cemented().len();

    state.reduce(UiEvent::App(PlutoEvent::Command(
        crate::ui::contract::UiCommand::BackgroundJobsSnapshot {
            session_id: "bg-view-seed".to_string(),
            snapshot: snap(1),
            open: true,
        },
    )));
    assert!(
        state
            .screen()
            .modals()
            .overlay()
            .and_then(crate::ui::overlay::OverlayState::background_jobs_ref)
            .is_some(),
        "background jobs overlay must open from UiCommand"
    );
    assert_eq!(
        state.screen().transcript().cemented().len(),
        cemented_before
    );

    for i in 2..5 {
        state.reduce(UiEvent::App(PlutoEvent::Command(
            crate::ui::contract::UiCommand::BackgroundJobsSnapshot {
                session_id: "bg-view-seed".to_string(),
                snapshot: snap(i),
                open: false,
            },
        )));
    }
    assert_eq!(
        state.screen().transcript().cemented().len(),
        cemented_before
    );
    assert!(state.screen().transcript().has_unresolved_rail());
    assert!(state.screen().turn().is_busy());

    // Pure render with the overlay open must also leave cemented rows untouched.
    let theme = pluto_tui::theme::Theme::dark();
    let _frame = view::layout_with_registry(state.screen(), 100, 40, &theme, &registry);
    assert_eq!(
        state.screen().transcript().cemented().len(),
        cemented_before
    );

    state.reduce(UiEvent::Key(Key::Esc));
    assert!(
        state
            .screen()
            .modals()
            .overlay()
            .and_then(crate::ui::overlay::OverlayState::background_jobs_ref)
            .is_none(),
        "Esc must close the background jobs overlay"
    );
    assert!(state.screen().turn().is_busy());
    assert!(!state.screen().turn().is_cancelling());

    // A late refresh after close must update only dock state, never reopen.
    state.reduce(UiEvent::App(PlutoEvent::Command(
        crate::ui::contract::UiCommand::BackgroundJobsSnapshot {
            session_id: "bg-view-seed".to_string(),
            snapshot: snap(9),
            open: false,
        },
    )));
    assert!(
        state
            .screen()
            .modals()
            .overlay()
            .and_then(crate::ui::overlay::OverlayState::background_jobs_ref)
            .is_none()
    );
    assert_eq!(
        state.screen().transcript().cemented().len(),
        cemented_before
    );
    assert!(state.screen().transcript().has_unresolved_rail());
}
