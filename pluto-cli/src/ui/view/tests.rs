//! Golden and unit tests for the composed render frame.
//!
//! Split out of `view.rs`, which was 24 lines of facade and 2790 of tests. The
//! module path is unchanged (`ui::view::tests`), so the committed snapshot
//! names under `ui/snapshots/` are unaffected.

use super::{Frame, layout, render_history_tail};
use crate::ui::command::test_registry;
use crate::ui::components::transcript::{render_item, render_tool};
use crate::ui::contract::Key;
use crate::ui::modal::approval::ApprovalAction;
use crate::ui::provider_setup::ProviderOption;
use crate::ui::screen::Screen;
use crate::ui::screen::statusline::{StatusLineConfig, UiLayout};
use crate::ui::screen::test_api::ScreenTestExt;
use crate::ui::toolview::MAX_TOOL_BODY_LINES;
use crate::ui::transcript::{ActivityDetail, CementedItem, LiveContent, ToolGroupMember};
use crossterm::style::Color;
use pluto_engine::agent::{
    AgentEvent, ApprovalCall, BudgetKind, BudgetUsage, SubagentOccupancySnapshot, ToolBatchCall,
    ToolStatus,
};
use pluto_engine::history::ToolCallOccurrence;
use pluto_engine::history::{
    HistoryEntry, IdentifiedHistoryEntry, Message, NoticeState, Role, SubagentMode, SubagentRecord,
    SubagentRecordStatus, SubagentTerminalStatus,
};
use pluto_engine::identity::SubagentId;
use pluto_engine::providers::ToolCallId;
use pluto_engine::tools::ApprovalReason;
use pluto_tui::render::Region;
use pluto_tui::render::ReplayScope;
use pluto_tui::render::{Span, encode_line};
use pluto_tui::text::row_text;
use pluto_tui::text::{strip_ansi, wrap_text};
use pluto_tui::theme::Theme;
use unicode_width::UnicodeWidthStr;

fn lines_in(frame: &Frame, region: Region) -> Vec<String> {
    frame
        .lines
        .iter()
        .filter(|l| l.region == region)
        .map(|l| l.plain_text())
        .collect()
}

#[test]
fn provider_key_entry_renders_only_the_mask() {
    let mut screen = Screen::new();
    screen.set_provider_catalog(vec![ProviderOption::new(
        "openrouter",
        "Hundreds of models",
        true,
        false,
    )]);
    screen.open_provider_setup();
    assert!(screen.handle_overlay_key(Key::Enter).is_empty());
    for character in "sk-or-test".chars() {
        assert!(screen.handle_overlay_key(Key::Char(character)).is_empty());
    }

    let frame = layout(&screen, 80, 24, &Theme::dark());
    let text = frame
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("••••••••••"), "{text}");
    assert!(!text.contains("sk-or-test"), "{text}");
    assert!(screen.composer().text().is_empty());
}

fn tool_item(id: u64, status: ToolStatus) -> CementedItem {
    CementedItem::new(
        id,
        LiveContent::ToolComplete {
            name: "bash".to_string(),
            args: "ls".to_string(),
            output: "chunk\ncontent".to_string(),
            status,
        },
    )
}

// A cap that lands exactly on the end of the tail omits nothing, so the replay
// is the whole transcript. Reporting it bounded costs a reconstruction on every
// overlay close. The root header is replayed separately, so finding it still
// pending in the walk is not an omission.
#[test]
fn a_cap_that_omits_nothing_reports_a_complete_replay() {
    let mut screen = Screen::new();
    screen
        .transcript_mut()
        .push_cemented_for_test(CementedItem::new(
            1,
            LiveContent::SessionHeader(crate::ui::transcript::content::SessionHeaderMeta {
                tip: crate::ui::tips::Tip::for_session("oracle"),
                workspace: "/tmp".into(),
                ascii: true,
            }),
        ));
    screen
        .transcript_mut()
        .push_cemented_for_test(CementedItem::new(2, LiveContent::Echo("only".to_string())));

    let (capped, _, _, scope) = render_history_tail(&screen, 40, &Theme::dark(), Some(1));
    let (uncapped, _, _, _) = render_history_tail(&screen, 40, &Theme::dark(), None);

    assert_eq!(
        capped.iter().map(|l| l.plain_text()).collect::<Vec<_>>(),
        uncapped.iter().map(|l| l.plain_text()).collect::<Vec<_>>(),
        "the cap did not change the output"
    );
    assert_eq!(scope, ReplayScope::Complete);
}

#[test]
fn history_tail_keeps_exact_newest_rows_and_separator_ownership() {
    let mut screen = Screen::new();
    for (id, text) in [(1, "old"), (2, "middle"), (3, "new界")] {
        screen
            .transcript_mut()
            .push_cemented_for_test(CementedItem::new(id, LiveContent::Echo(text.to_string())));
    }
    let (lines, emission, formatted, _) = render_history_tail(&screen, 40, &Theme::dark(), Some(3));
    assert_eq!(
        lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>(),
        ["❯ middle", "", "❯ new界"]
    );
    assert_eq!(lines[1].cement_id, Some(2));
    assert_eq!(emission.emitted_cement, 3);
    assert_eq!(formatted, 2);
    assert!(lines.iter().all(|line| line.display_width() <= 40));
}

#[test]
fn history_tail_keeps_the_initial_header_before_a_bounded_suffix() {
    let mut screen = Screen::new();
    screen.start_session("7c57b6cb-7783-4f2e-a6f6-99d04e4afbaa");
    screen
        .transcript_mut()
        .push_cemented_for_test(CementedItem::new(
            2,
            LiveContent::Echo("old transcript".to_string()),
        ));
    screen
        .transcript_mut()
        .push_cemented_for_test(CementedItem::new(
            3,
            LiveContent::Echo("new transcript".to_string()),
        ));
    let (lines, _, _, _) = render_history_tail(&screen, 80, &Theme::dark(), Some(1));
    let text = lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("✨ "), "the session header is missing");
    assert!(text.contains("new transcript"));
    assert!(!text.contains("old transcript"));
    // Four wordmark rows plus the block separator. Pinned so a header that
    // silently loses a row still fails here.
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.cement_id == Some(1))
            .count(),
        5
    );
}

#[test]
fn initial_header_renders_in_both_layouts_while_zen_keeps_no_footer() {
    for layout_kind in [UiLayout::Transcript, UiLayout::Zen] {
        let mut screen = Screen::new();
        screen.set_layout(layout_kind);
        screen.set_model("provider/model".to_string());
        screen.start_session("session-id");
        let frame = layout(&screen, 80, 24, &Theme::dark());
        let text = frame
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("✨ "), "the session header is missing");
        let header = frame
            .lines
            .iter()
            .filter(|line| line.cement_id == Some(1))
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(header.contains("✨ "));
        assert!(!header.contains("provider/model"));

        assert_eq!(
            frame.lines.iter().any(|line| line.region == Region::Status),
            layout_kind.shows_status()
        );
    }
}

#[test]
fn golden_auto_approve_status_segment_is_visible() {
    let mut screen = Screen::new();
    screen.set_auto_approve(true);
    screen.set_model("provider/model".to_string());
    let frame = layout(&screen, 80, 24, &Theme::dark());
    let text = frame
        .lines
        .iter()
        .filter(|line| line.region == Region::Status)
        .map(|line| line.plain_text())
        .collect::<Vec<_>>();
    insta::assert_snapshot!(text.join("\n"));

    screen.set_layout(UiLayout::Zen);
    let zen = layout(&screen, 80, 24, &Theme::dark());
    let zen_status = zen
        .lines
        .iter()
        .filter(|line| line.region == Region::Status)
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(zen_status, "auto");
}

#[test]
fn durable_model_change_has_one_separator_after_the_previous_response() {
    let mut screen = Screen::new();
    screen.start_session("session-id");
    screen.on_text_chunk("Hello! How can I assist you today?".to_string());
    screen.on_event(pluto_engine::agent::AgentEvent::PromptTurnComplete {
        response: String::new(),
    });
    screen.set_model("opencode/deepseek-v4-flash-free".to_string());
    screen.cement_session_metadata_update(false);
    let lines = layout(&screen, 80, 24, &Theme::dark())
        .lines
        .into_iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>();
    let response = lines
        .iter()
        .position(|line| line.contains("Hello! How can I assist"))
        .unwrap();
    let update = lines
        .iter()
        .position(|line| line.contains("Model changed to"))
        .unwrap();
    assert_eq!(update, response + 2);
    assert!(lines[response + 1].is_empty());
}

#[test]
fn palette_spacing_keeps_the_zen_composer_attached_to_an_open_palette() {
    let mut screen = Screen::new();
    screen.start_session("session-id");
    screen.set_input("/");
    let frame = layout(&screen, 80, 24, &Theme::dark());
    let last_cement = frame
        .lines
        .iter()
        .rposition(|line| line.region == Region::Cement)
        .unwrap();
    assert_eq!(frame.lines[last_cement + 1].region, Region::Palette);
    assert!(frame.lines[last_cement + 1].plain_text().is_empty());
    assert_eq!(frame.lines[last_cement + 2].plain_text(), "─".repeat(80),);
    // Keyed on the region rather than the footer's wording: what this guards
    // is that nothing separates the palette's last row from the composer.
    let footer = frame
        .lines
        .iter()
        .rposition(|line| line.region == Region::Palette)
        .unwrap();
    assert_eq!(frame.lines[footer + 1].region, Region::InputChrome);
    assert!(frame.lines[footer + 1].plain_text().starts_with('╭'));

    screen.set_layout(UiLayout::Zen);
    let zen = layout(&screen, 80, 24, &Theme::dark());
    let footer = zen
        .lines
        .iter()
        .rposition(|line| line.region == Region::Palette)
        .unwrap();
    assert_eq!(zen.lines[footer + 1].region, Region::InputContent);
    assert!(zen.lines[footer + 1].plain_text().starts_with('❯'));

    screen.set_input("");
    let zen_without_palette = layout(&screen, 80, 24, &Theme::dark());
    let input = zen_without_palette
        .lines
        .iter()
        .rposition(|line| line.region == Region::InputContent)
        .unwrap();
    assert_eq!(
        zen_without_palette.lines[input - 1].region,
        Region::InputChrome
    );
    assert!(zen_without_palette.lines[input - 1].plain_text().is_empty());
}

#[test]
fn wraps_wide_characters_by_display_width() {
    let lines = wrap_text("界界a", 4);
    assert_eq!(lines, vec!["界界", "a"]);
    assert_eq!(UnicodeWidthStr::width(lines[0].as_str()), 4);
}

#[test]
fn newline_terminated_reasoning_keeps_single_separator() {
    // Streamed reasoning commonly ends with a newline. Wrapping that used
    // to leave a stray blank row inside the reasoning block, which stacked
    // onto the one-block separator -> two blank rows between entries.
    let mut screen = Screen::new();
    screen.set_input("q".to_string());
    screen.submit_input();
    screen.on_reasoning_chunk("thinking paragraph\n".to_string());
    screen.on_tool_started("t1".into(), "read_file".into(), "path".into());
    screen.on_tool_result("t1", "read_file".into(), "out".into(), ToolStatus::Ok);
    let frame = layout(&screen, 80, 40, &Theme::dark());
    let lines: Vec<String> = frame.lines.iter().map(|l| l.plain_text()).collect();
    let reasoning = lines.iter().position(|l| l.starts_with("∴ ")).unwrap();
    let tool = lines
        .iter()
        .position(|l| l.trim_start().starts_with('✓'))
        .unwrap();
    let between = &lines[reasoning + 1..tool];
    assert_eq!(
        between,
        &[""],
        "expected exactly one blank separator between reasoning and tool: {between:?}"
    );
}

#[test]
fn layout_live_height_counts_non_cement_lines() {
    let mut screen = Screen::new();
    screen.on_text_chunk("one two three".to_string());
    screen.set_input("x".to_string());
    let frame = layout(&screen, 40, 20, &Theme::dark());

    let non_cement: usize = frame
        .lines
        .iter()
        .filter(|l| l.region != Region::Cement)
        .count();
    assert_eq!(frame.live_height, non_cement);
    assert!(!frame.cement_live);
}

#[test]
fn cement_lines_are_tagged_with_ids() {
    let mut screen = Screen::new();
    screen
        .transcript_mut()
        .push_cemented_for_test(CementedItem::new(7, LiveContent::Echo("hi".to_string())));
    let frame = layout(&screen, 40, 20, &Theme::dark());
    assert!(frame.lines.iter().any(|l| l.cement_id == Some(7)));
}

#[test]
fn cemented_blocks_have_one_owned_separator_between_them() {
    let mut screen = Screen::new();
    let contents = [
        LiveContent::Echo("question".to_string()),
        LiveContent::Reasoning("thought".into()),
        LiveContent::Markdown("answer".to_string()),
        tool_content(ToolStatus::Ok),
        LiveContent::ToolExpanded {
            name: "bash".to_string(),
            args: "ls".to_string(),
            output: "expanded".to_string(),
        },
        LiveContent::Error("failure".to_string()),
    ];
    for (index, content) in contents.into_iter().enumerate() {
        screen
            .transcript_mut()
            .push_cemented_for_test(CementedItem::new(index as u64 + 1, content));
    }

    let frame = layout(&screen, 80, 40, &Theme::dark());
    let cement: Vec<_> = frame
        .lines
        .iter()
        .filter(|line| line.region == Region::Cement)
        .collect();
    let blank_ids: Vec<_> = cement
        .iter()
        .filter(|line| line.plain_text().is_empty())
        .map(|line| line.cement_id)
        .collect();

    assert_eq!(blank_ids, vec![Some(1), Some(2), Some(3), Some(4), Some(5)]);
    assert!(!cement.last().unwrap().plain_text().is_empty());
}

#[test]
fn wrapped_and_multiline_blocks_have_no_internal_spacers() {
    let mut screen = Screen::new();
    screen
        .transcript_mut()
        .push_cemented_for_test(CementedItem::new(
            1,
            LiveContent::Markdown("one two three four five six".to_string()),
        ));
    screen
        .transcript_mut()
        .push_cemented_for_test(CementedItem::new(2, tool_content(ToolStatus::Ok)));

    let frame = layout(&screen, 10, 40, &Theme::dark());
    let cement: Vec<_> = frame
        .lines
        .iter()
        .filter(|line| line.region == Region::Cement)
        .collect();
    let blanks: Vec<_> = cement
        .iter()
        .enumerate()
        .filter(|(_, line)| line.plain_text().is_empty())
        .collect();

    assert_eq!(blanks.len(), 1);
    assert_eq!(blanks[0].1.cement_id, Some(1));
    assert!(blanks[0].0 > 0 && blanks[0].0 + 1 < cement.len());
}

#[test]
fn live_content_has_one_cement_owned_boundary_without_input_duplicate() {
    let mut screen = Screen::new();
    screen
        .transcript_mut()
        .push_cemented_for_test(CementedItem::new(
            7,
            LiveContent::Echo("question".to_string()),
        ));
    screen
        .transcript_mut()
        .set_live_for_test(LiveContent::Markdown("answer".to_string()));

    let frame = layout(&screen, 80, 40, &Theme::dark());
    let boundary = frame
        .lines
        .windows(2)
        .find(|rows| rows[1].region == Region::Live)
        .expect("live content should follow a boundary");
    assert_eq!(boundary[0].region, Region::Cement);
    assert_eq!(boundary[0].cement_id, Some(7));
    assert!(boundary[0].plain_text().is_empty());
    assert!(
        !frame
            .lines
            .iter()
            .any(|line| line.region == Region::InputChrome && line.plain_text().is_empty())
    );
}

#[test]
fn empty_transcript_preserves_input_spacer() {
    let frame = layout(&Screen::new(), 80, 40, &Theme::dark());
    assert!(
        frame
            .lines
            .iter()
            .any(|line| line.region == Region::InputChrome && line.plain_text().is_empty())
    );
}

#[test]
fn hidden_zen_reasoning_does_not_create_a_spacer() {
    let mut screen = Screen::new();
    screen.set_layout(UiLayout::Zen);
    screen
        .transcript_mut()
        .push_cemented_for_test(CementedItem::new(
            1,
            LiveContent::Echo("question".to_string()),
        ));
    screen
        .transcript_mut()
        .push_cemented_for_test(CementedItem::new(
            2,
            LiveContent::Reasoning("hidden".into()),
        ));
    screen
        .transcript_mut()
        .push_cemented_for_test(CementedItem::new(
            3,
            LiveContent::Markdown("answer".to_string()),
        ));

    let frame = layout(&screen, 80, 40, &Theme::dark());
    let blank_ids: Vec<_> = frame
        .lines
        .iter()
        .filter(|line| line.region == Region::Cement && line.plain_text().is_empty())
        .map(|line| line.cement_id)
        .collect();
    assert_eq!(blank_ids, vec![Some(1)]);
}

#[test]
fn status_line_shows_mode_and_layout() {
    let mut screen = Screen::new();
    screen.on_usage(100, 42);
    screen.set_input("x".to_string());
    let frame = layout(&screen, 80, 20, &Theme::dark());
    let status = lines_in(&frame, Region::Status).join(" ");
    assert!(status.contains("[build]"), "status: {status}");
    assert!(status.contains("transcript"), "status: {status}");
    assert!(status.contains("100/200k"), "status: {status}");
    assert!(status.contains("\u{2193}42"), "status: {status}");
}

#[test]
fn occupied_subagents_override_hidden_segment_and_zen_layout() {
    let mut screen = Screen::new();
    screen.set_layout(UiLayout::Zen);
    screen
        .statusline_state_mut()
        .set_config(StatusLineConfig::from_labels_with_order(Some(&[]), None));
    let capacity = SubagentOccupancySnapshot::default().capacity;
    let single_owned = SubagentOccupancySnapshot {
        capacity,
        operation_owned: usize::from(capacity > 0),
    };
    assert!(screen.update_subagent_occupancy(single_owned));
    let single_status =
        lines_in(&layout(&screen, 80, 20, &Theme::dark()), Region::Status).join(" ");
    assert!(
        single_status.contains("1 subagent · Alt+a list"),
        "status: {single_status}"
    );

    let operation_owned = capacity.min(2);
    let occupancy = SubagentOccupancySnapshot {
        capacity,
        operation_owned,
    };
    assert!(screen.update_subagent_occupancy(occupancy));
    assert!(!screen.update_subagent_occupancy(occupancy));

    let status = lines_in(&layout(&screen, 80, 20, &Theme::dark()), Region::Status).join(" ");
    insta::assert_snapshot!("occupied_subagents_hidden_zen", status);
    assert_eq!(status.matches("Alt+a").count(), 1, "status: {status}");
}

#[test]
fn zero_occupancy_stays_hidden_in_zen() {
    let mut screen = Screen::new();
    screen.set_layout(UiLayout::Zen);
    screen
        .statusline_state_mut()
        .set_config(StatusLineConfig::from_labels_with_order(Some(&[]), None));
    screen.update_subagent_occupancy(SubagentOccupancySnapshot::default());

    let status = lines_in(&layout(&screen, 80, 20, &Theme::dark()), Region::Status).join(" ");
    let snapshot = if status.is_empty() {
        "<no status lines>".to_string()
    } else {
        status.clone()
    };
    insta::assert_snapshot!("zero_subagents_hidden_zen", snapshot);
    assert!(!status.contains("subagents"), "status: {status}");
    assert!(!status.contains("Alt+a"), "status: {status}");
}

#[test]
fn empty_occupancy_does_not_add_a_subagent_segment() {
    let screen = Screen::new();
    let status = lines_in(&layout(&screen, 80, 20, &Theme::dark()), Region::Status).join(" ");
    assert!(!status.contains("subagents"), "status: {status}");
    assert!(!status.contains("Alt+a"), "status: {status}");
}

#[test]
fn visible_subagent_segment_joins_the_default_status_line() {
    let mut screen = Screen::new();
    let capacity = SubagentOccupancySnapshot::default().capacity;
    screen.update_subagent_occupancy(SubagentOccupancySnapshot {
        capacity,
        operation_owned: capacity.min(2),
    });

    let status = lines_in(&layout(&screen, 100, 20, &Theme::dark()), Region::Status).join(" ");
    assert!(status.contains("[build]"), "status: {status}");
    assert!(status.contains("subagents"), "status: {status}");
    assert_eq!(status.matches("Alt+a").count(), 1, "status: {status}");
    insta::assert_snapshot!("occupied_subagents_transcript_mixed", status);
}

#[test]
fn occupied_subagents_remain_visible_while_the_state_band_yields_to_tool_activity() {
    let mut screen = Screen::new();
    screen.set_layout(UiLayout::Zen);
    screen
        .statusline_state_mut()
        .set_config(StatusLineConfig::from_labels_with_order(Some(&[]), None));
    screen.set_input("inspect the active child");
    assert!(screen.submit_input().is_some());
    screen.on_event(AgentEvent::ToolStarted {
        id: "busy-read".into(),
        name: "read_file".into(),
        args: r#"{"absolute_path":"src/main.rs"}"#.into(),
    });
    let capacity = SubagentOccupancySnapshot::default().capacity;
    screen.update_subagent_occupancy(SubagentOccupancySnapshot {
        capacity,
        operation_owned: capacity.min(2),
    });

    let frame = layout(&screen, 80, 20, &Theme::dark());
    let status = lines_in(&frame, Region::Status).join(" ");
    assert!(
        status.contains("2 subagents · Alt+a list"),
        "status: {status}"
    );
    assert!(
        frame
            .lines
            .iter()
            .all(|line| line.region != Region::StateBand),
        "running tool activity should keep the state band yielded: {:?}",
        frame.lines,
    );
    assert!(
        frame
            .lines
            .iter()
            .any(|line| line.region == Region::Live && !line.plain_text().is_empty()),
        "running tool activity rail is absent: {:?}",
        frame.lines,
    );
    let busy_frame = frame
        .lines
        .iter()
        .filter(|line| matches!(line.region, Region::Status | Region::Live))
        .map(|line| format!("{:?}: {}", line.region, line.plain_text()))
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!("occupied_subagents_while_tool_activity_is_live", busy_frame);
}

#[test]
fn statusline_draft_renders_live_and_escape_restores_it() {
    let mut screen = Screen::new();
    screen.set_input("/statusline");
    assert!(screen.palette_enter());
    screen.statusline_toggle();

    let hidden = lines_in(&layout(&screen, 80, 20, &Theme::dark()), Region::Status).join(" ");
    assert!(!hidden.contains("[build]"), "status: {hidden}");

    screen.palette_dismiss();
    let restored = lines_in(&layout(&screen, 80, 20, &Theme::dark()), Region::Status).join(" ");
    assert!(restored.contains("[build]"), "status: {restored}");
}

#[test]
fn statusline_editor_explains_the_active_subagent_override() {
    let mut screen = Screen::new();
    screen.set_input("/statusline");
    assert!(screen.palette_enter());

    let editor = layout(&screen, 100, 24, &Theme::dark())
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(editor.contains("subagents (while occupied)"), "{editor}");
}

#[test]
fn statusline_draft_order_renders_live() {
    let mut screen = Screen::new();
    screen.set_input("/statusline");
    assert!(screen.palette_enter());
    screen.statusline_reorder(1);

    let status = lines_in(&layout(&screen, 80, 20, &Theme::dark()), Region::Status).join(" ");
    assert!(status.find("transcript") < status.find("[build]"));
}

/// The status line uses one uniform `·` gap between every visible segment and
/// never opens with whitespace. Baking the gap into each segment's text couples
/// the separators to the order: reordering, or hiding the leading `agent`
/// segment, then leaves a stray leading gap and a missing one where `agent` was.
#[test]
fn status_line_uses_a_uniform_gap_between_segments() {
    let screen = Screen::new();
    let status = lines_in(&layout(&screen, 80, 20, &Theme::dark()), Region::Status).join(" ");
    assert_eq!(
        status,
        "[build] \u{b7} transcript \u{b7} 0/200k \u{b7} \u{2191}0 \u{b7} \u{2193}0"
    );
}

/// Reordering so a non-`agent` segment leads must not open the status line
/// with a gap, and `agent` moved into the middle keeps a normal gap before
/// it rather than welding it to the previous segment.
#[test]
fn statusline_reorder_keeps_segment_gaps_consistent() {
    let mut screen = Screen::new();
    screen
        .statusline_state_mut()
        .set_config(StatusLineConfig::from_labels_with_order(
            Some(&["agent", "layout", "context", "input", "output", "model"].map(String::from)),
            Some(&["layout", "agent", "context", "input", "output", "model"].map(String::from)),
        ));
    let status = lines_in(&layout(&screen, 80, 20, &Theme::dark()), Region::Status).join(" ");
    assert!(
        !status.starts_with(' '),
        "status must not open with a gap: {status:?}"
    );
    assert!(
        status.contains("transcript \u{b7} [build]"),
        "uniform gap before agent mid-line: {status:?}"
    );
}

/// Hiding the leading `agent` segment must not leave a stray leading gap.
#[test]
fn statusline_hide_agent_does_not_open_with_a_gap() {
    let mut screen = Screen::new();
    screen
        .statusline_state_mut()
        .set_config(StatusLineConfig::from_labels_with_order(
            Some(&["layout", "context", "input", "output", "model"].map(String::from)),
            None,
        ));
    let status = lines_in(&layout(&screen, 80, 20, &Theme::dark()), Region::Status).join(" ");
    assert!(
        !status.starts_with(' '),
        "status must not open with a gap: {status:?}"
    );
    assert!(
        status.starts_with("transcript \u{b7} 0/200k"),
        "status: {status:?}"
    );
}

#[test]
fn status_line_reports_the_active_model_when_set() {
    let mut screen = Screen::new();
    screen.set_model("opencode/deepseek-v4-flash-free".into());

    let with_model = lines_in(&layout(&screen, 80, 20, &Theme::dark()), Region::Status).join(" ");
    assert!(
        with_model.contains("opencode/deepseek-v4-flash-free"),
        "status: {with_model}"
    );

    screen.set_model(String::new());
    let without = lines_in(&layout(&screen, 80, 20, &Theme::dark()), Region::Status).join(" ");
    assert!(!without.contains("deepseek"), "status: {without}");
}

/// The Signal statusline is two-tone with a `status` accent: `[agent]` and
/// the approval flag in `status`, the metric values in `foreground`, and
/// every structural glyph — separators, arrows, the limit — in `muted`.
/// The transcript accent slots stay reserved for transcript content.
#[test]
fn status_line_uses_per_segment_palette() {
    let mut screen = Screen::new();
    screen.set_context_tokens(100);
    screen.tokens_mut().set_input_tokens(42);
    screen.set_output_tokens(7);
    screen.set_input("x".to_string());
    let theme = Theme::dark();
    let frame = layout(&screen, 80, 20, &theme);

    let mut colored: Vec<(String, Color)> = Vec::new();
    for line in frame.lines.iter().filter(|l| l.region == Region::Status) {
        for span in &line.spans {
            if let Span::Styled { text, style } = span {
                colored.push((text.clone(), style.foreground.unwrap_or(Color::Reset)));
            }
        }
    }
    let fg_of = |needle: &str| {
        colored
            .iter()
            .find(|(t, _)| t.as_str() == needle)
            .map(|(_, c)| *c)
    };

    // The operating mode draws the accent; the metric values draw foreground.
    assert_eq!(fg_of("[build]"), Some(theme.status));
    assert_eq!(fg_of("100"), Some(theme.foreground));
    assert_eq!(fg_of("42"), Some(theme.foreground));
    assert_eq!(fg_of("7"), Some(theme.foreground));
    // Structural glyphs and the context ceiling stay quiet.
    assert_eq!(fg_of(" \u{b7} transcript"), Some(theme.muted));
    assert_eq!(fg_of("/200k"), Some(theme.muted));
    assert_eq!(fg_of(" \u{b7} \u{2191}"), Some(theme.muted));
    assert_eq!(fg_of(" \u{b7} \u{2193}"), Some(theme.muted));
}

#[test]
fn echo_chrome_varies_by_layout() {
    let theme = Theme::dark();
    for (layout, expected) in [(UiLayout::Transcript, "❯ ping"), (UiLayout::Zen, "❯ ping")] {
        let rows = render_item(
            &LiveContent::Echo("ping".to_string()),
            40,
            0,
            &theme,
            layout,
        );
        assert_eq!(row_text(&rows[0]), expected, "layout {layout:?}");
    }
}

/// Every row of a wrapped prompt is marked, not just the first.
///
/// A marker that lives inside the wrapped text leaves continuation rows flush
/// left in body ink — identical to the reply printed right below them.
#[test]
fn a_wrapped_prompt_keeps_every_row_under_its_marker() {
    let theme = Theme::dark();
    let prompt = "pull the latest commits and review the two pending PRs for the renderer";
    let rows = render_item(
        &LiveContent::Echo(prompt.to_string()),
        30,
        0,
        &theme,
        UiLayout::Transcript,
    );
    assert!(rows.len() > 1, "prompt must wrap for this to mean anything");
    let text: Vec<String> = rows.iter().map(|row| row_text(row)).collect();
    assert!(text[0].starts_with("❯ "), "{text:?}");
    for (at, line) in text.iter().enumerate().skip(1) {
        assert!(
            line.starts_with("  ") && !line.starts_with("   "),
            "row {at} is not aligned under the marker: {text:?}"
        );
    }
    // Wrapping still respects the frame once the indent is paid for.
    assert!(
        text.iter()
            .all(|line| pluto_tui::geometry::str_width(line) <= 30),
        "{text:?}"
    );
    // And the words survive the re-wrap intact.
    let joined: String = text
        .iter()
        .map(|line| line.trim_start_matches(['❯', ' ']))
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(
        joined.split_whitespace().collect::<Vec<_>>(),
        prompt.split_whitespace().collect::<Vec<_>>()
    );
}

/// The prompt marker occupies exactly one column.
///
/// The composer derives its caret column from the width of the row it just
/// wrapped, marker included, so a marker whose real width differs from what
/// `unicode-width` reports puts the caret in the wrong place — not merely
/// looking wrong, but landing edits in the wrong spot. U+276F is East Asian
/// *Ambiguous*, so this pins the side we build against.
#[test]
fn the_prompt_marker_is_one_column() {
    assert_eq!(
        pluto_tui::geometry::str_width(crate::ui::PROMPT_MARKER),
        1,
        "{:?} is not one column",
        crate::ui::PROMPT_MARKER
    );
    // And the composer's caret agrees: `│ ` + `❯ ` is four columns before
    // the first typed character.
    let mut screen = Screen::new();
    screen.set_input("x".to_string());
    let caret = layout(&screen, 40, 40, &Theme::dark())
        .caret
        .expect("a caret");
    assert_eq!(caret.col, 5, "border + marker + one typed column");
}

/// The cemented prompt is inked with the prompt role, not the reply's.
#[test]
fn a_cemented_prompt_uses_the_prompt_role() {
    let theme = Theme::dark();
    let rows = render_item(
        &LiveContent::Echo("ping".to_string()),
        40,
        0,
        &theme,
        UiLayout::Transcript,
    );
    let inks: Vec<Option<crossterm::style::Color>> = rows[0]
        .iter()
        .map(|span| match span {
            Span::Styled { style, .. } => style.foreground,
            _ => None,
        })
        .collect();
    assert_eq!(
        inks,
        vec![Some(theme.prompt), Some(theme.prompt)],
        "marker and text, both in the prompt ink: {:?}",
        rows[0]
    );
    // The marker carries the weight; the words the person wrote do not.
    let weights: Vec<bool> = rows[0]
        .iter()
        .map(|span| matches!(span, Span::Styled { style, .. } if style.attributes.bold))
        .collect();
    assert_eq!(weights, vec![true, false], "{:?}", rows[0]);
}

/// A prompt and a reply must not share an ink, or a wrapped prompt runs
/// into the answer beneath it.
///
/// Also asserts `prompt` is distinct from `user`: they were briefly the
/// same value, and reusing `user` for the prompt would recolor the command
/// palette, every picker and the approval dialog, which all ink
/// person-controlled *options* with that role.
#[test]
fn the_prompt_role_is_distinct_from_the_roles_it_sits_between() {
    let theme_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("pluto-tui")
        .to_path_buf();
    let catalog = pluto_tui::theme::ThemeCatalog::load(&theme_root);
    for slug in pluto_tui::theme::BUNDLED_THEME_SLUGS {
        let loaded = catalog
            .resolve(pluto_tui::theme::ThemeSelection::Bundled(
                (*slug).to_string(),
            ))
            .expect("bundled theme");
        let theme = loaded.theme;
        assert_ne!(theme.prompt, theme.assistant, "{slug}: prompt vs reply");
        assert_ne!(
            theme.prompt, theme.foreground,
            "{slug}: prompt vs interactive text"
        );
    }
}

#[test]
fn zen_shows_only_a_live_completed_reasoning_headline() {
    let theme = Theme::dark();
    let waiting = render_item(
        &LiveContent::Reasoning("think".into()),
        40,
        0,
        &theme,
        UiLayout::Zen,
    );
    assert_eq!(row_text(&waiting[0]), "· Thinking…");

    let headline = render_item(
        &LiveContent::Reasoning("Inspecting state. ".into()),
        40,
        0,
        &theme,
        UiLayout::Zen,
    );
    assert_eq!(headline.len(), 1);
    assert_eq!(row_text(&headline[0]), "∴ Inspecting state.");

    let shown = render_item(
        &LiveContent::Reasoning("think".into()),
        40,
        0,
        &theme,
        UiLayout::Transcript,
    );
    assert!(!shown.is_empty());
}

#[test]
fn zen_reasoning_headline_truncates_by_display_width_without_wrapping() {
    let theme = Theme::dark();
    let rows = render_item(
        &LiveContent::Reasoning("日本語の状態を詳しく確認しています。 ".into()),
        12,
        0,
        &theme,
        UiLayout::Zen,
    );
    assert_eq!(rows.len(), 1);
    assert!(row_text(&rows[0]).ends_with('…'));
    assert!(UnicodeWidthStr::width(row_text(&rows[0]).as_str()) <= 12);
}

/// The Zen headline advances only at sentence boundaries, and the same
/// reasoning renders in full under Transcript. The live row itself belongs to
/// the state band now, so this drives the reducer for the reasoning state and
/// renders that state directly rather than reading it off the frame.
#[test]
fn zen_headline_updates_only_at_boundaries_and_transcript_shows_full_reasoning() {
    let theme = Theme::dark();
    let mut screen = Screen::new();
    screen.on_reasoning_chunk("First sentence. Second".to_string());

    let headline = |screen: &Screen| {
        render_item(screen.transcript().live(), 80, 0, &theme, UiLayout::Zen)
            .iter()
            .map(|row| row_text(row))
            .collect::<Vec<_>>()
    };
    assert_eq!(headline(&screen), vec!["∴ First sentence."]);

    screen.on_reasoning_chunk(" sentence! ".to_string());
    assert_eq!(headline(&screen), vec!["∴ Second sentence!"]);

    let transcript = render_item(
        screen.transcript().live(),
        80,
        0,
        &theme,
        UiLayout::Transcript,
    )
    .iter()
    .map(|row| row_text(row))
    .collect::<Vec<_>>()
    .join(" ");
    assert!(
        transcript.contains("First sentence. Second sentence!"),
        "{transcript:?}"
    );
}

#[test]
fn zen_headline_is_replaced_by_answer_tool_cancel_and_completion_transitions() {
    let mut screen = Screen::new();
    screen.set_layout(UiLayout::Zen);
    screen.on_reasoning_chunk("Inspecting. ".to_string());
    screen.on_text_chunk("Answer".to_string());
    let answer = lines_in(&layout(&screen, 80, 20, &Theme::dark()), Region::Live).join(" ");
    assert!(answer.contains("Answer"));
    assert!(!answer.contains("Inspecting"));

    screen.on_reasoning_chunk("Calling a tool. ".to_string());
    screen.on_tool_started("id".to_string(), "bash".to_string(), "pwd".to_string());
    let tool = lines_in(&layout(&screen, 80, 20, &Theme::dark()), Region::Live).join(" ");
    assert!(tool.contains("pwd"));
    assert!(!tool.contains("Calling a tool"));

    screen.cancel();
    assert!(
        !lines_in(&layout(&screen, 80, 20, &Theme::dark()), Region::Live)
            .join(" ")
            .contains('∴')
    );

    screen.on_reasoning_chunk("Finishing. ".to_string());
    screen.on_prompt_turn_complete();
    let completed = layout(&screen, 80, 20, &Theme::dark());
    assert!(
        !completed
            .lines
            .iter()
            .any(|line| line.plain_text().contains("Finishing"))
    );
}

/// An empty-turn notice renders as a muted remark, in both layouts: like
/// `Error` it is a turn-status signal, not content that zen suppresses.
#[test]
fn notice_renders_muted_in_both_layouts() {
    let theme = Theme::dark();
    for layout in [UiLayout::Transcript, UiLayout::Zen] {
        let rows = render_item(
            &LiveContent::Notice("no reply".to_string()),
            40,
            0,
            &theme,
            layout,
        );
        assert_eq!(row_text(&rows[0]), "no reply", "layout {layout:?}");
        match &rows[0][0] {
            Span::Styled { text, style } => {
                assert_eq!(text, "no reply");
                assert_eq!(style.foreground, Some(theme.muted));
            }
            other => panic!("expected a styled span, got {other:?}"),
        }
    }
}

/// Long reasoning occupies a fixed 3-row body window holding the newest text,
/// with a clipping cue, rail, and fold controls around it.
#[test]
fn long_reasoning_scrolls_in_a_three_row_window() {
    let theme = Theme::dark();
    let text = (1..=8)
        .map(|n| format!("line{n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let rows = render_item(
        &LiveContent::Reasoning(text.into()),
        40,
        0,
        &theme,
        UiLayout::Transcript,
    );
    let text: Vec<String> = rows.iter().map(|row| row_text(row)).collect();
    assert_eq!(
        &text[1..5],
        ["│ … earlier reasoning", "│ line6", "│ line7", "│ line8"]
    );
    assert!(text[0].starts_with("╭─ "), "{text:?}");
    assert_eq!(text[5], "╰─ Ctrl+R hide details · Esc stop");
}

/// Once thinking is done the block is cemented: the marker settles on `∴`
/// and a clipped window advertises `ctrl+o`. The expansion companion then
/// renders the thought from its beginning, in both layouts.
#[test]
fn cemented_reasoning_hints_at_expansion_and_expands_from_the_start() {
    use crate::ui::components::transcript::render_cemented_item;

    let theme = Theme::dark();
    let text = (1..=6)
        .map(|n| format!("line{n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let item = CementedItem::new(1, LiveContent::Reasoning(text.clone().into()));
    let rows: Vec<String> = render_cemented_item(&item, 40, 0, &theme, UiLayout::Transcript, None)
        .iter()
        .map(|row| row_text(row))
        .collect();
    assert_eq!(
        rows,
        vec![
            "∴ line4",
            "  line5",
            "  line6",
            "  … +3 lines · ctrl+o to expand",
        ]
    );

    for layout in [UiLayout::Transcript, UiLayout::Zen] {
        let expanded: Vec<String> = render_item(
            &LiveContent::ReasoningExpanded(text.clone()),
            40,
            0,
            &theme,
            layout,
        )
        .iter()
        .map(|row| row_text(row))
        .collect();
        assert_eq!(expanded.len(), 7, "{layout:?}: header + 6 lines");
        assert_eq!(expanded[1], "  line1", "{layout:?}: starts at the top");
        assert_eq!(expanded[6], "  line6");
    }
}

/// The live header animates while the thought streams; the settled window
/// marker stays fixed because cemented rows are written to scrollback once.
#[test]
fn reasoning_marker_animates_only_while_live() {
    use crate::ui::components::transcript::render_cemented_item;

    let theme = Theme::dark();
    let live = LiveContent::Reasoning("thinking".into());
    let markers: Vec<char> = (0..8)
        .map(|tick| {
            let rows = render_item(&live, 40, tick, &theme, UiLayout::Transcript);
            row_text(&rows[0])
                .strip_prefix("╭─ ")
                .and_then(|header| header.chars().next())
                .expect("live reasoning header marker")
        })
        .collect();
    assert!(
        markers.iter().any(|marker| marker != &markers[0]),
        "marker never moved: {markers:?}"
    );

    let item = CementedItem::new(1, live);
    let settled: Vec<String> = (0..8)
        .map(|tick| {
            let rows = render_cemented_item(&item, 40, tick, &theme, UiLayout::Transcript, None);
            row_text(&rows[0])
        })
        .collect();
    assert!(
        settled.iter().all(|row| row == "∴ thinking"),
        "cemented rows moved: {settled:?}"
    );
}

#[test]
fn ansi_stripping_removes_sgr() {
    assert_eq!(strip_ansi("\x1b[31mred\x1b[39m"), "red");
}

#[test]
fn the_agent_defaults_to_build() {
    let screen = Screen::new();
    assert_eq!(screen.selection().agent(), "build");
}

#[test]
fn tool_summary_shows_status_marker() {
    let theme = Theme::dark();
    let mk = |item: &CementedItem| {
        let output = match &item.content {
            LiveContent::ToolComplete { output, .. } => output.as_str(),
            _ => "",
        };
        render_tool(item, output, 40, &theme, UiLayout::Transcript, None)
    };
    let ok = mk(&tool_item(1, ToolStatus::Ok));
    let err = mk(&tool_item(2, ToolStatus::Err));

    let ok_first = row_text(&ok[0]);
    let err_first = row_text(&err[0]);
    assert!(ok_first.contains("✓"), "ok: {ok_first}");
    assert!(err_first.contains("✗"), "err: {err_first}");
    assert!(ok_first.contains("Bash"), "ok summary: {ok_first}");
    // Text-only: the output body lines are included, not hidden by a
    // collapsible expander.
    assert!(ok.iter().any(|row| row_text(row).contains("chunk")));
}

/// `(text, foreground, bold)` per span of a row — what the redesign is
/// actually about, and invisible to `row_text`.
fn inks(row: &[Span]) -> Vec<(String, Option<Color>, bool)> {
    row.iter()
        .map(|span| match span {
            Span::Styled { text, style } => (text.clone(), style.foreground, style.attributes.bold),
            other => (other.text().to_string(), None, false),
        })
        .collect()
}

fn completed(name: &str, args: &str, output: &str, status: ToolStatus) -> CementedItem {
    CementedItem::new(
        1,
        LiveContent::ToolComplete {
            name: name.to_string(),
            args: args.to_string(),
            output: output.to_string(),
            status,
        },
    )
}

/// The marker carries the status color, the verb takes the tool accent in
/// its own column, and the path splits: the directory recedes, the basename
/// is lit. A full-width green headline once made every success shout as
/// loudly as the one failure beside it, and drowned the verb that told the
/// calls apart.
#[test]
fn a_completed_call_colors_its_marker_and_lights_only_the_basename() {
    let theme = Theme::dark();
    let item = completed(
        "read_file",
        r#"{"absolute_path":"pluto-cli/src/ui/view.rs"}"#,
        "one line",
        ToolStatus::Ok,
    );
    let rows = render_tool(&item, "one line", 60, &theme, UiLayout::Transcript, None);
    assert_eq!(row_text(&rows[0]), "✓ Read  pluto-cli/src/ui/view.rs");
    assert_eq!(
        inks(&rows[0]),
        vec![
            ("✓ ".to_string(), Some(theme.tool_result), false),
            ("Read  ".to_string(), Some(theme.status), true),
            ("pluto-cli/src/ui/".to_string(), Some(theme.muted), false),
            ("view.rs".to_string(), Some(theme.assistant), true),
        ]
    );

    // A failure recolors the marker and nothing else.
    let failed = completed(
        "read_file",
        r#"{"absolute_path":"pluto-cli/src/ui/missing.rs"}"#,
        "Unable to resolve existing path",
        ToolStatus::Err,
    );
    let rows = render_tool(
        &failed,
        "Unable to resolve existing path",
        60,
        &theme,
        UiLayout::Transcript,
        None,
    );
    assert_eq!(inks(&rows[0])[0].1, Some(theme.error));
    assert_eq!(inks(&rows[0])[1].1, Some(theme.status));

    // A search has no directory: the pattern is lit whole and only its
    // glob scope is muted.
    let searched = completed(
        "search_files",
        r#"{"pattern":"component","glob":"**/*.rs"}"#,
        "hit",
        ToolStatus::Ok,
    );
    let rows = render_tool(&searched, "hit", 60, &theme, UiLayout::Transcript, None);
    assert_eq!(
        inks(&rows[0]),
        vec![
            ("✓ ".to_string(), Some(theme.tool_result), false),
            ("Searched  ".to_string(), Some(theme.status), true),
            ("component".to_string(), Some(theme.assistant), true),
            (" in **/*.rs".to_string(), Some(theme.muted), false),
        ]
    );
}

#[test]
fn a_long_target_uses_the_headline_row_before_hard_wrapping() {
    let theme = Theme::dark();
    let item = completed(
        "read_file",
        r#"{"absolute_path":"/Users/devajitasem/dev/pluto/pluto-cli/src/ui/components/experimental/nested/deeply/vendored/registry/theme_registry_defaults.rs"}"#,
        "",
        ToolStatus::Ok,
    );
    let rows = render_tool(&item, "", 80, &theme, UiLayout::Transcript, None);
    let first = row_text(&rows[0]);

    assert!(first.starts_with("✓ Read  …"), "{first:?}");
    assert!(rows.len() > 1, "long target did not wrap: {rows:?}");
    assert!(
        rows.iter()
            .all(|row| { UnicodeWidthStr::width(row_text(row).as_str()) <= 80 })
    );
}

/// Every headline uses the same compact gap after its verb. Aligning all
/// targets to the longest verb made short labels such as `Read` and `bash`
/// look padded and pushed long paths needlessly toward the right edge.
#[test]
fn tool_headlines_keep_a_compact_gap_after_the_label() {
    let theme = Theme::dark();
    let read = completed(
        "read_file",
        r#"{"absolute_path":"a.rs"}"#,
        "",
        ToolStatus::Ok,
    );
    let searched = completed(
        "search_files",
        r#"{"pattern":"x","glob":"**/*.rs"}"#,
        "",
        ToolStatus::Ok,
    );
    // Column (from the `✓ ` marker) where the argument starts: two spaces
    // after the label, regardless of the label's length.
    let arg_col = |text: &str| {
        let post = text.chars().skip(2);
        let verb_len = post.clone().take_while(|c| *c != ' ').count();
        let pad = post.skip(verb_len).take_while(|c| *c == ' ').count();
        verb_len + pad
    };
    let read_rows = render_tool(&read, "", 80, &theme, UiLayout::Transcript, None);
    let search_rows = render_tool(&searched, "", 80, &theme, UiLayout::Transcript, None);
    assert_eq!(arg_col(&row_text(&read_rows[0])), 6);
    assert_eq!(arg_col(&row_text(&search_rows[0])), 10);
}

/// Bash and a mutation use the same verb styling as the built-in verbs
/// while the command, or the file, remains the target worth reading.
#[test]
fn bash_and_mutations_use_verb_styling() {
    let theme = Theme::dark();

    // Bash's command remains the target, but its label is capitalized and
    // styled like `Read`/`Searched`.
    let item = completed(
        "bash",
        r#"{"command":"cargo test --workspace"}"#,
        "ok",
        ToolStatus::Ok,
    );
    let rows = render_tool(&item, "ok", 60, &theme, UiLayout::Transcript, None);
    assert_eq!(row_text(&rows[0]), "✓ Bash  cargo test --workspace");
    let inked = inks(&rows[0]);
    assert!(
        inked.contains(&("Bash  ".to_string(), Some(theme.status), true)),
        "{inked:?}"
    );
    assert!(
        inked.contains(&(
            "cargo test --workspace".to_string(),
            Some(theme.assistant),
            true
        )),
        "{inked:?}"
    );

    // A mutation reads the same way, with its line counts inked like the
    // diff rows they count.
    let report = serde_json::json!({
        "operation": "edit",
        "path": "src/main.rs",
        "lines_added": 3,
        "lines_removed": 1,
        "diff": "-alpha\n+beta\n",
        "diff_truncated": false,
    })
    .to_string();
    let item = completed(
        "edit_file",
        r#"{"absolute_path":"src/main.rs"}"#,
        &report,
        ToolStatus::Ok,
    );
    let rows = render_tool(&item, &report, 60, &theme, UiLayout::Transcript, None);
    assert_eq!(row_text(&rows[0]), "✓ Edited  src/main.rs +3 -1");
    let inked = inks(&rows[0]);
    assert!(
        inked.contains(&("Edited  ".to_string(), Some(theme.status), true)),
        "{inked:?}"
    );
    assert!(
        inked.contains(&("main.rs".to_string(), Some(theme.assistant), true)),
        "{inked:?}"
    );
    // The counts carry the diff body's own inks, so green and red mean the
    // same thing in the headline as they do in the rows below it.
    assert!(
        inked.contains(&(" +3".to_string(), Some(theme.tool_result), false)),
        "{inked:?}"
    );
    assert!(
        inked.contains(&(" -1".to_string(), Some(theme.error), false)),
        "{inked:?}"
    );
}

/// The caret follows the text on the composer's LAST row. Deriving it from
/// the whole input parked it in the bottom-right corner of the box the
/// moment the prompt wrapped or a paste brought newlines with it — the
/// clamp to the viewport turned an impossible column into the right edge,
/// while typing kept working underneath it.
#[test]
fn the_caret_follows_the_last_composer_row_when_the_prompt_wraps() {
    let theme = Theme::dark();
    let caret_of = |input: &str, ui_layout: UiLayout, width: u16| {
        let mut screen = Screen::new();
        screen.set_layout(ui_layout);
        screen.set_input(input.to_string());
        layout(&screen, width, 40, &theme).caret.expect("a caret")
    };

    // A 40-column box leaves 36 inner columns. An unbroken 60-character
    // token cannot share a row with the `❯ ` marker, so the wrap is
    // `❯ ` / 36 / 24 — and the caret follows that last 24, two columns in
    // from the border.
    let wrapped = caret_of(&"x".repeat(60), UiLayout::Transcript, 40);
    assert_eq!(
        wrapped.col,
        2 + 24,
        "caret sits after the wrapped remainder"
    );

    // A pasted multi-row prompt: the caret belongs after `gamma`, not at
    // the accumulated width of all three rows.
    let pasted = caret_of("alpha\nbeta\ngamma", UiLayout::Transcript, 40);
    assert_eq!(pasted.col, 2 + u16::try_from("gamma".len()).unwrap());

    // A trailing newline leaves an empty last row, and the caret opens it.
    let trailing = caret_of("alpha\n", UiLayout::Transcript, 40);
    assert_eq!(trailing.col, 2);

    // The single-row case is unchanged: `│ ❯ ` is four columns.
    let short = caret_of("hi", UiLayout::Transcript, 40);
    assert_eq!(short.col, 4 + 2);
    assert_eq!(caret_of("", UiLayout::Transcript, 40).col, 4);

    // Zen has no border to pay for, so the row width *is* the column.
    let zen = caret_of("alpha\nbeta", UiLayout::Zen, 40);
    assert_eq!(zen.col, u16::try_from("beta".len()).unwrap());

    // Whatever the input, the caret stays inside the viewport.
    for width in [4u16, 8, 20, 40] {
        let caret = caret_of(&"y".repeat(400), UiLayout::Transcript, width);
        assert!(caret.col < width.max(4), "{width}: {}", caret.col);
    }
}

/// The expand ordinal is a handle, not content: it is right-aligned out of
/// the reading path, and it yields entirely rather than colliding with a
/// headline or wrapping the row it labels.
#[test]
fn the_expand_ordinal_yields_before_it_collides() {
    let theme = Theme::dark();
    let output = (0..(MAX_TOOL_BODY_LINES + 2))
        .map(|n| format!("line{n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let item = completed(
        "read_file",
        r#"{"absolute_path":"src/ui/view.rs"}"#,
        &output,
        ToolStatus::Ok,
    );
    let headline = "✓ Read  src/ui/view.rs";

    let render = |width: u16| {
        let rows = render_tool(
            &item,
            &output,
            width,
            &theme,
            UiLayout::Transcript,
            Some(17),
        );
        row_text(&rows[0])
    };
    // Room for the gap: the ordinal sits at the far edge, muted and bare.
    let wide = render(40);
    let spaces = 40 - UnicodeWidthStr::width(headline) - 2;
    assert_eq!(wide, format!("{headline}{}17", " ".repeat(spaces)));
    assert_eq!(wide.chars().count(), 40);
    // Exactly the gap still fits.
    assert_eq!(
        render(u16::try_from(headline.chars().count() + 4).unwrap()),
        format!("{headline}  17")
    );
    // One column less and the ordinal is dropped rather than crowding the
    // headline or pushing it onto a second row.
    assert_eq!(
        render(u16::try_from(headline.chars().count() + 3).unwrap()),
        headline.to_string()
    );
}

/// A turn of two or more blocks is drawn as one unit: a `╭─ n calls`
/// header, a `│ ` gutter, and a `╰ ` on the last block, with no separator
/// row cutting the rail in half. A lone call renders exactly as before.
#[test]
fn a_multi_call_turn_is_drawn_inside_one_rail() {
    use pluto_engine::agent::{AgentEvent, ToolBatchCall};

    let dispatch = |screen: &mut Screen, names: &[&str]| {
        screen.on_event(AgentEvent::ToolBatch {
            issuing_message_id: 1.into(),
            calls: names
                .iter()
                .enumerate()
                .map(|(index, name)| ToolBatchCall {
                    id: format!("c{index}"),
                    name: (*name).to_string(),
                })
                .collect(),
        });
        for (index, name) in names.iter().enumerate() {
            // Each tool keyed the way it actually declares its arguments:
            // `bash` takes a command, not a path. Leaning on the shared serde
            // aliases lets one key stand in for all of them and proves nothing
            // about the per-tool rendering.
            let args = if *name == "bash" {
                format!(r#"{{"command":"cat src/f{index}.rs"}}"#)
            } else {
                format!(r#"{{"absolute_path":"src/f{index}.rs"}}"#)
            };
            screen.on_event(AgentEvent::ToolStarted {
                id: format!("c{index}"),
                name: (*name).to_string(),
                args,
            });
        }
        for (index, name) in names.iter().enumerate() {
            screen.on_event(AgentEvent::ToolResult {
                id: format!("c{index}"),
                name: (*name).to_string(),
                output: "body".to_string(),
                status: ToolStatus::Ok,
            });
        }
    };

    let mut single = Screen::new();
    dispatch(&mut single, &["read_file"]);
    let rows = lines_in(&layout(&single, 60, 40, &Theme::dark()), Region::Cement);
    assert_eq!(rows, vec!["✓ Read  src/f0.rs", "  body"]);

    // Three calls to different tools cannot collapse, so the turn cements
    // three blocks and the rail ties them together.
    let mut turn = Screen::new();
    dispatch(&mut turn, &["read_file", "list_directory", "bash"]);
    let rows = lines_in(&layout(&turn, 60, 40, &Theme::dark()), Region::Cement);
    assert_eq!(
        rows,
        vec![
            "╭─ 3 calls",
            "│ ✓ Read  src/f0.rs",
            "│   body",
            "│ ✓ Listed  src/f1.rs",
            "│   body",
            "╰ ✓ Bash  cat src/f2.rs",
            "    body",
        ]
    );
}

/// A running call's marker has to move. `on_tool_started` empties the live
/// region, so the `Thinking` spinner — the only animated thing on screen —
/// goes away exactly when the work begins; a static marker in its place
/// makes a slow `write_file` or `bash` read as a hung UI.
#[test]
fn an_in_flight_tool_row_animates_its_marker() {
    use pluto_engine::agent::AgentEvent;

    let mut screen = Screen::new();
    screen.on_event(AgentEvent::ToolStarted {
        id: "c0".to_string(),
        name: "write_file".to_string(),
        args: r#"{"absolute_path":"src/ui/view.rs"}"#.to_string(),
    });

    let marker = |screen: &Screen| {
        let rows = lines_in(&layout(screen, 60, 40, &Theme::dark()), Region::Live);
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert_eq!(rows[0], "╭─ 1 call");
        assert_eq!(rows[2], "╰─");
        let body = &rows[1];
        assert!(body.starts_with("│ "), "{rows:?}");
        assert!(body.ends_with("Wrote  src/ui/view.rs"), "{rows:?}");
        body.chars().nth(2).unwrap()
    };

    // Ticks only advance while the screen is busy, which a running call is.
    let mut seen = vec![marker(&screen)];
    for _ in 0..3 {
        screen.tick();
        seen.push(marker(&screen));
    }
    assert!(
        seen.windows(2).all(|pair| pair[0] != pair[1]),
        "the marker stalled across ticks: {seen:?}"
    );
}

/// An `edit_file` result reaches the frame as a diff, not as the JSON
/// report the engine actually returned: a path-and-line-stat summary and
/// one colored row per diff line, however many there are. A mutation has no
/// body budget — the diff *is* the result — so it never collapses.
#[test]
fn file_mutations_render_as_a_colored_diff() {
    use crate::ui::toolview::MAX_TOOL_BODY_LINES;
    use pluto_tui::render::Span;

    let hunk = |lines: usize| {
        let body: Vec<String> = (0..lines).map(|i| format!("+added{i}")).collect();
        serde_json::json!({
            "operation": "edit",
            "path": "src/main.rs",
            "final_size": 1,
            "sha256": "0".repeat(64),
            "lines_added": lines,
            "lines_removed": 1,
            "diff": format!("@@ -1,1 +1,{lines} @@\n-gone\n{}", body.join("\n")),
            "diff_truncated": false,
        })
        .to_string()
    };
    let screen_with = |output: String| {
        let mut screen = Screen::new();
        screen.transcript_mut().push_cemented_for_test(CementedItem::new(
            1,
            LiveContent::ToolComplete {
                name: "edit_file".to_string(),
                args: r#"{"absolute_path":"/w/src/main.rs","edits":[{"old_text":"gone","new_text":"present"}]}"#.to_string(),
                output,
                status: ToolStatus::Ok,
            },
        ));
        screen
    };

    // Short diff: fully rendered, no ordinal, no expand hint. The raw args
    // (which carry the replacement text) never appear.
    let frame = layout(&screen_with(hunk(2)), 60, 40, &Theme::dark());
    let rows: Vec<String> = lines_in(&frame, Region::Cement);
    assert!(rows[0].contains("✓ Edited  src/main.rs +2 -1"), "{rows:?}");
    assert!(rows.iter().any(|row| row.contains("-gone")), "{rows:?}");
    assert!(rows.iter().any(|row| row.contains("+added1")), "{rows:?}");
    assert!(!rows.iter().any(|row| row.contains("sha256")), "{rows:?}");
    assert!(!rows.iter().any(|row| row.contains("ctrl+o")), "{rows:?}");

    // Deletions, insertions and hunk headers are distinguished by color.
    let colored = |needle: &str| {
        frame
            .lines
            .iter()
            .flat_map(|line| &line.spans)
            .find_map(|span| match span {
                Span::Styled { text, style } if text.contains(needle) => style.foreground,
                _ => None,
            })
            .unwrap_or_else(|| panic!("no styled span for {needle}"))
    };
    let theme = Theme::dark();
    assert_eq!(colored("-gone"), theme.error);
    assert_eq!(colored("+added0"), theme.tool_result);
    assert_eq!(colored("@@ "), theme.tool_call);

    // A diff past the opaque three-line budget is still shown whole — that
    // budget governs tool *output*, not a mutation's diff.
    let mid = MAX_TOOL_BODY_LINES + 1;
    let frame = layout(&screen_with(hunk(mid)), 60, 40, &Theme::dark());
    let rows = lines_in(&frame, Region::Cement);
    assert!(!rows.iter().any(|row| row.contains("ctrl+o")), "{rows:?}");

    // And so is a long one: no expand hint, no expand ordinal, and every
    // insertion on screen. Not seeing the tail of an edit was the defect.
    let long = 40;
    let frame = layout(&screen_with(hunk(long)), 60, 60, &Theme::dark());
    let rows = lines_in(&frame, Region::Cement);
    // A mutation keeps its raw `name(path) +a -r` headline, and with nothing
    // held back there is no ordinal at the right margin.
    assert_eq!(
        rows[0].trim_end(),
        format!("✓ Edited  src/main.rs +{long} -1"),
        "{rows:?}"
    );
    assert!(!rows.iter().any(|row| row.contains("ctrl+o")), "{rows:?}");
    for i in 0..long {
        assert!(
            rows.iter().any(|row| row.ends_with(&format!("+added{i}"))),
            "insertion {i} missing: {rows:?}"
        );
    }
}

/// A canonical screen rendered across layouts/widths for golden tests: one
/// echo, one markdown answer, one completed tool (ok), reasoning, and typed
/// input containing a wide character.
fn canonical_screen() -> Screen {
    let mut screen = Screen::new();
    screen
        .transcript_mut()
        .push_cemented_for_test(CementedItem::new(
            1,
            LiveContent::Echo("summarize".to_string()),
        ));
    screen
        .transcript_mut()
        .push_cemented_for_test(CementedItem::new(
            2,
            LiveContent::Markdown("**bold** and `code` table".to_string()),
        ));
    screen
        .transcript_mut()
        .push_cemented_for_test(CementedItem::new(
            3,
            LiveContent::Reasoning("reasoning text".into()),
        ));
    screen
        .transcript_mut()
        .push_cemented_for_test(CementedItem::new(4, tool_content(ToolStatus::Ok)));
    screen.set_input("界cmd".to_string());
    screen
}

fn tool_content(status: ToolStatus) -> LiveContent {
    LiveContent::ToolComplete {
        name: "bash".to_string(),
        args: "ls".to_string(),
        output: "file1\nfile2".to_string(),
        status,
    }
}

#[test]
fn golden_region_tags_per_layout_and_width() {
    for ui_layout in [UiLayout::Transcript, UiLayout::Zen] {
        for width in [20u16, 40u16, 80u16] {
            let mut screen = canonical_screen();
            screen.set_layout(ui_layout);
            let frame = layout(&screen, width, 40, &Theme::dark());

            // Regions must appear in order: cement, then a block of
            // live/input (chrome and content interleave around the box),
            // then status.
            let regions: Vec<Region> = frame.lines.iter().map(|l| l.region).collect();
            let order_ok = regions
                .windows(2)
                .all(|w| region_rank(w[0]) <= region_rank(w[1]));
            assert!(order_ok, "{ui_layout:?} {width}: {regions:?}");
            // The caret must point at an InputContent line.
            if let Some(caret) = frame.caret {
                let idx = frame
                    .lines
                    .iter()
                    .rposition(|l| l.region == Region::InputContent)
                    .unwrap();
                let (rows_up, _) = (caret.rows_up as usize, caret.col);
                assert!(
                    idx < frame.lines.len(),
                    "{ui_layout:?} {width}: caret row {rows_up} out of range"
                );
            }
        }
    }
}

fn region_rank(region: Region) -> u8 {
    match region {
        Region::Cement => 0,
        Region::Live => 1,
        Region::Palette => 2,
        Region::StateBand => 3,
        // Input chrome + content interleave within the box: both rank 4.
        Region::InputChrome | Region::InputContent => 4,
        Region::Status => 5,
    }
}

#[test]
fn golden_renders_ok_and_err_tools() {
    for status in [ToolStatus::Ok, ToolStatus::Err] {
        let mut screen = canonical_screen();
        screen.transcript_mut().pop_cemented_for_test();
        screen
            .transcript_mut()
            .push_cemented_for_test(CementedItem::new(4, tool_content(status)));
        let frame = layout(&screen, 40, 40, &Theme::dark());
        let text: Vec<String> = frame
            .lines
            .iter()
            .filter(|l| l.region == Region::Cement)
            .map(|l| l.plain_text())
            .collect();
        let joined = text.join("\n");
        match status {
            ToolStatus::Ok => assert!(joined.contains("✓"), "{joined}"),
            ToolStatus::Err => assert!(joined.contains("✗"), "{joined}"),
            ToolStatus::Cancelled => assert!(joined.contains("⊘"), "{joined}"),
        }
        assert!(joined.contains("Bash"), "{joined}");
        assert!(joined.contains("file1"), "{joined}");
    }
}

/// Each subagent tool's cemented row, at a width a real transcript uses.
///
/// Goldens rather than assertions alone because the defect these replaced was
/// purely a matter of what reached the row: a `delegate` call rendered its
/// whole prompt as its target. A snapshot is what makes a field arriving back
/// in one of these rows visible in review.
#[test]
fn golden_renders_subagent_tool_rows() {
    let awaited = serde_json::json!({
        "id": "sa_000102030405060708090a0b0c0d0e0f",
        "ordinal": 2,
        "outcome": {
            "status": "completed",
            "summary": "finalization retry cap is correct; two tests do not restore state",
            "changed_files": {
                "tracked": ["supervisor.rs", "runner.rs", "sqlite.rs"],
                "shared": [],
                "untracked_writes_possible": false,
                "truncated": false
            },
            "verification": [],
            "unresolved": [],
            "truncation": {"summary": false, "verification": false, "unresolved": false}
        }
    })
    .to_string();
    let brief = "Review the finalization retry cap in supervisor.rs and confirm the two-phase \
                 enum releases its slot on Marked, AlreadyTerminal and Missing alike.";
    let rows = [
        (
            "delegate-spawn",
            "delegate",
            serde_json::json!({
                "agent": "reviewer", "prompt": brief,
                "mode": "spawn", "title": "supervisor review"
            })
            .to_string(),
            r#"{"id":"sa_000102030405060708090a0b0c0d0e0f","ordinal":2,"outcome":null}"#
                .to_string(),
        ),
        (
            "delegate-await",
            "delegate",
            serde_json::json!({
                "agent": "reviewer", "prompt": brief, "title": "supervisor review"
            })
            .to_string(),
            awaited,
        ),
        (
            "subagent-status",
            "subagent_status",
            r#"{"mode":"all"}"#.to_string(),
            serde_json::json!({
                "subagents": [
                    {"id": "sa_a", "ordinal": 1, "agent": "reviewer", "title": "a",
                     "mode": "spawn", "status": {"state": "working"}},
                    {"id": "sa_b", "ordinal": 2, "agent": "reviewer", "title": "b",
                     "mode": "spawn", "status": {"state": "finished", "detail": "failed"}}
                ],
                "failed": [], "failed_rows": [], "next_cursor": null
            })
            .to_string(),
        ),
        (
            // A page whose every row was unreadable. Its total has to count
            // those slots: omitting them read `Collected 0 of 0 outcomes`,
            // which says the call asked for nothing and got nothing.
            "subagent-result-unreadable",
            "subagent_result",
            r#"{"mode":"all"}"#.to_string(),
            serde_json::json!({
                "finished": [], "pending": [], "failed": [],
                "failed_rows": [
                    {"ordinal": 5,
                     "failure": {"code": "InvalidRow", "message": "stored id not canonical"}},
                    {"ordinal": 6,
                     "failure": {"code": "InvalidRow", "message": "stored id not canonical"}}
                ],
                "timed_out": false
            })
            .to_string(),
        ),
        (
            "subagent-result-mixed",
            "subagent_result",
            r#"{"mode":"ready","limit":4}"#.to_string(),
            serde_json::json!({
                "finished": [["sa_000102030405060708090a0b0c0d0e0f", {
                    "status": "completed",
                    "summary": "retry cap is correct; two tests do not restore state",
                    "changed_files": {
                        "tracked": ["supervisor.rs", "runner.rs"], "shared": [],
                        "untracked_writes_possible": false, "truncated": false
                    },
                    "verification": [], "unresolved": [],
                    "truncation": {
                        "summary": false, "verification": false, "unresolved": false
                    }
                }]],
                "pending": ["sa_0f0e0d0c0b0a09080706050403020100"],
                "failed": [["sa_0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a",
                            {"code": "HostGone", "message": "supervisor shut down"}]],
                "failed_rows": [{"ordinal": 7,
                                 "failure": {"code": "InvalidRow", "message": "bad slot"}}],
                "timed_out": true
            })
            .to_string(),
        ),
        (
            "subagent-send",
            "subagent_send",
            serde_json::json!({
                "id": "sa_000102030405060708090a0b0c0d0e0f",
                "text": "stop editing the parser and report what you have"
            })
            .to_string(),
            r#"{"route":"steered"}"#.to_string(),
        ),
        (
            "subagent-cancel",
            "subagent_cancel",
            r#"{"ids":["sa_000102030405060708090a0b0c0d0e0f"]}"#.to_string(),
            r#"{"cancelled":[["sa_000102030405060708090a0b0c0d0e0f","cancelled"]],"failed":[]}"#
                .to_string(),
        ),
        (
            // A long failure reason is clipped with an expansion hint; the
            // reducer regression covers the expanded form.
            "subagent-cancel-long-reason",
            "subagent_cancel",
            r#"{"ids":["sa_000102030405060708090a0b0c0d0e0f"]}"#.to_string(),
            serde_json::json!({
                "cancelled": [],
                "failed": [["sa_000102030405060708090a0b0c0d0e0f", {
                    "code": "CleanupIncomplete",
                    "message": "a mutation was still in flight when the deadline passed, \
                                the writer lease was never released, and the child's \
                                last checkpoint predates it"
                }]]
            })
            .to_string(),
        ),
    ];
    // The same rows again with child facts frozen on, so review sees both
    // forms: what a row says once the ordinal and agent are joined, and what
    // it falls back to for a child whose records are not available.
    let joined = [
        (
            "subagent-send-joined",
            "subagent_send",
            serde_json::json!({
                "id": "sa_000102030405060708090a0b0c0d0e0f",
                "text": "stop editing the parser and report what you have"
            })
            .to_string(),
            r#"{"route":"steered"}"#.to_string(),
        ),
        (
            "subagent-cancel-joined",
            "subagent_cancel",
            r#"{"ids":["sa_000102030405060708090a0b0c0d0e0f",
                       "sa_0f0e0d0c0b0a09080706050403020100"]}"#
                .to_string(),
            serde_json::json!({
                "cancelled": [["sa_000102030405060708090a0b0c0d0e0f", "already_finished"]],
                "failed": [["sa_0f0e0d0c0b0a09080706050403020100",
                            {"code": "CleanupIncomplete", "message": "still running"}]]
            })
            .to_string(),
        ),
        (
            "subagent-result-joined",
            "subagent_result",
            r#"{"mode":"all"}"#.to_string(),
            serde_json::json!({
                "finished": [["sa_000102030405060708090a0b0c0d0e0f", {
                    "status": "completed",
                    "summary": "retry cap is correct; two tests do not restore state",
                    "changed_files": {
                        "tracked": ["supervisor.rs"], "shared": [],
                        "untracked_writes_possible": false, "truncated": false
                    },
                    "verification": [], "unresolved": [],
                    "truncation": {
                        "summary": false, "verification": false, "unresolved": false
                    }
                }]],
                "pending": ["sa_0f0e0d0c0b0a09080706050403020100"],
                // No facts for this one: the fallback has to stay readable
                // beside the join, on the same row.
                "failed": [["sa_0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a",
                            {"code": "HostGone", "message": "supervisor shut down"}]],
                "timed_out": false
            })
            .to_string(),
        ),
    ];
    let mut facts = crate::ui::toolview::subagent::ChildIndex::default();
    for (id, ordinal, agent) in [
        ("sa_000102030405060708090a0b0c0d0e0f", 2, "reviewer"),
        ("sa_0f0e0d0c0b0a09080706050403020100", 3, "tester"),
    ] {
        facts.note(
            id,
            crate::ui::toolview::subagent::ChildFacts {
                ordinal,
                agent: agent.to_owned(),
            },
        );
    }
    let cases = rows
        .into_iter()
        .map(|row| (row, crate::ui::toolview::subagent::ChildIndex::default()))
        .chain(joined.into_iter().map(|row| (row, facts.clone())));
    for ((name, tool, args, output), children) in cases {
        let mut screen = canonical_screen();
        screen.transcript_mut().pop_cemented_for_test();
        let mut item = CementedItem::new(
            4,
            LiveContent::ToolComplete {
                name: tool.to_string(),
                args: args.clone(),
                output,
                status: ToolStatus::Ok,
            },
        );
        item.children = children;
        screen.transcript_mut().push_cemented_for_test(item);
        let frame = layout(&screen, 80, 40, &Theme::dark());
        let text: Vec<String> = frame
            .lines
            .iter()
            .filter(|line| line.region == Region::Cement)
            .map(|line| line.plain_text())
            .collect();
        let joined = text.join("\n");
        // The guard the snapshot cannot state: no fragment of an unbounded
        // argument reaches the row, whatever the row ends up looking like.
        assert!(!joined.contains("Review the"), "{name}: {joined}");
        assert!(!joined.contains("stop editing"), "{name}: {joined}");
        insta::assert_snapshot!(name, joined);
    }
}

/// A >`MAX_TOOL_BODY_LINES` `ToolComplete` renders truncated with a `#n`
/// ordinal + expand hint; a
/// `ToolExpanded` item renders the full block in BOTH layouts.
#[test]
fn golden_truncated_and_expanded_tools() {
    // `MAX_TOOL_BODY_LINES + 3` source lines: 10 visible, 3 hidden.
    let long_output = (0..(MAX_TOOL_BODY_LINES + 3))
        .map(|i| format!("line{i}"))
        .collect::<Vec<_>>()
        .join("\n");

    let truncated_item = CementedItem::new(
        1,
        LiveContent::ToolComplete {
            name: "bash".to_string(),
            args: "cargo clippy".to_string(),
            output: long_output.clone(),
            status: ToolStatus::Ok,
        },
    );
    let expanded_item = CementedItem::new(
        2,
        LiveContent::ToolExpanded {
            name: "bash".to_string(),
            args: "cargo clippy".to_string(),
            output: long_output.clone(),
        },
    );

    // Rendered separately so `contains`/`!contains` assertions stay scoped
    // to one block (the expanded body would re-introduce the hidden lines).
    for ui_layout in [UiLayout::Transcript, UiLayout::Zen] {
        let mut truncated_screen = Screen::new();
        truncated_screen
            .transcript_mut()
            .push_cemented_for_test(truncated_item.clone());
        truncated_screen.set_layout(ui_layout);
        let frame = layout(&truncated_screen, 40, 40, &Theme::dark());
        let joined = frame
            .lines
            .iter()
            .map(|l| l.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        // Summary carries the 1-based ordinal, right-aligned, in both
        // layouts.
        assert!(
            joined
                .lines()
                .any(|row| row.starts_with("✓ Bash") && row.ends_with(" 1")),
            "{ui_layout:?}:\n{joined}"
        );
        match ui_layout {
            UiLayout::Transcript => {
                // First MAX lines visible, hidden ones not, hint present.
                assert!(joined.contains("line0"), "{ui_layout:?}:\n{joined}");
                assert!(
                    joined.contains(&format!("line{}", MAX_TOOL_BODY_LINES - 1)),
                    "{ui_layout:?}:\n{joined}"
                );
                assert!(
                    !joined.contains(&format!("line{}", MAX_TOOL_BODY_LINES)),
                    "{ui_layout:?}:\n{joined}"
                );
                assert!(
                    joined.contains("ctrl+o to expand"),
                    "{ui_layout:?}:\n{joined}"
                );
            }
            UiLayout::Zen => {
                // Summary + hint render (truncation must stay discoverable),
                // but the body itself is hidden.
                assert!(!joined.contains("line0"), "{ui_layout:?}:\n{joined}");
                assert!(
                    joined.contains("ctrl+o to expand"),
                    "{ui_layout:?}:\n{joined}"
                );
            }
        }

        let mut expanded_screen = Screen::new();
        expanded_screen
            .transcript_mut()
            .push_cemented_for_test(expanded_item.clone());
        expanded_screen.set_layout(ui_layout);
        let frame = layout(&expanded_screen, 40, 40, &Theme::dark());
        let joined = frame
            .lines
            .iter()
            .map(|l| l.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        // Full body renders in BOTH layouts (explicit zen override).
        assert!(
            joined.contains("bash(cargo clippy)"),
            "{ui_layout:?}:\n{joined}"
        );
        assert!(joined.contains("line0"), "{ui_layout:?}:\n{joined}");
        assert!(
            joined.contains(&format!("line{}", MAX_TOOL_BODY_LINES)),
            "{ui_layout:?}:\n{joined}"
        );
    }

    // Combined screen, snapshot per layout/width like golden_ansi_stripped_frames.
    for ui_layout in [UiLayout::Transcript, UiLayout::Zen] {
        for width in [20u16, 40u16, 80u16] {
            let mut screen = Screen::new();
            screen
                .transcript_mut()
                .push_cemented_for_test(truncated_item.clone());
            screen
                .transcript_mut()
                .push_cemented_for_test(expanded_item.clone());
            screen.set_layout(ui_layout);
            let frame = layout(&screen, width, 40, &Theme::dark());
            let text: Vec<String> = frame.lines.iter().map(|l| l.plain_text()).collect();
            let name = format!("expand-{ui_layout:?}-{width}");
            insta::assert_snapshot!(name, text.join("\n"));
        }
    }
}

/// A `bash` command past the column budget is a headline, not a paragraph:
/// the cemented row cuts it to two rows and earns an expand handle even
/// though its two lines of output fit the body budget. The full command
/// lives in the expansion.
#[test]
fn golden_long_command_elides_to_a_two_row_headline() {
    let command = format!(
        "cd /workspace/pluto && grep -n 'fn render' {} | head -40",
        (0..8)
            .map(|module| format!("src/ui/component_{module}.rs"))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let args = format!(r#"{{"command":"{command}"}}"#);
    let output = "src/ui/view.rs:60\nsrc/ui/model.rs:212";

    let truncated_item = CementedItem::new(
        1,
        LiveContent::ToolComplete {
            name: "bash".to_string(),
            args: args.clone(),
            output: output.to_string(),
            status: ToolStatus::Ok,
        },
    );
    let expanded_item = CementedItem::new(
        2,
        LiveContent::ToolExpanded {
            name: "bash".to_string(),
            args: args.clone(),
            output: output.to_string(),
        },
    );

    let mut screen = Screen::new();
    screen
        .transcript_mut()
        .push_cemented_for_test(truncated_item.clone());
    let frame = layout(&screen, 120, 40, &Theme::dark());
    let text: Vec<String> = frame.lines.iter().map(|l| l.plain_text()).collect();
    let joined = text.join("\n");

    // Two rows of headline before the two-space-indented body — the shape
    // the cut exists to guarantee at a standard width.
    let headline_rows = text
        .iter()
        .skip_while(|row| !row.starts_with("✓ "))
        .take_while(|row| !row.starts_with("  "))
        .count();
    assert_eq!(headline_rows, 2, "{joined}");
    assert!(joined.contains('…'), "{joined}");
    assert!(!joined.contains("head -40"), "{joined}");
    // The body fits its budget, so the hint may not claim hidden lines —
    // but the row is still expandable, and still numbered.
    assert!(joined.contains("call truncated · ctrl+o"), "{joined}");
    assert!(!joined.contains("+0 lines"), "{joined}");
    // `/expand 1` and `ctrl+o` reach it. The right-margin `#n` does not
    // render: `push_ordinal` yields on a headline this wide rather than
    // push it around, which is why the hint names `ctrl+o` and not a
    // number.
    assert!(truncated_item.is_expandable_tool(), "{joined}");

    let mut expanded_screen = Screen::new();
    expanded_screen
        .transcript_mut()
        .push_cemented_for_test(expanded_item);
    let frame = layout(&expanded_screen, 120, 40, &Theme::dark());
    let expanded: String = frame
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("");
    // Wrapping breaks the command across rows, so the expansion is checked
    // for the tail the cemented row dropped rather than the whole string.
    assert!(expanded.contains("head -40"), "{expanded}");

    for width in [20u16, 40u16, 120u16] {
        let mut screen = Screen::new();
        screen
            .transcript_mut()
            .push_cemented_for_test(truncated_item.clone());
        let frame = layout(&screen, width, 40, &Theme::dark());
        let text: Vec<String> = frame.lines.iter().map(|l| l.plain_text()).collect();
        insta::assert_snapshot!(format!("long-command-{width}"), text.join("\n"));
    }
}

// -----------------------------------------------------------------------
// Golden content snapshots.
// Review/update with `cargo insta review`; the committed `.snap` files are
// the byte-level contract for glyphs, padding, wrapping, and styling.
// -----------------------------------------------------------------------

fn phased_live_screen(
    layout_kind: UiLayout,
    tick: usize,
    reasoning: Option<&str>,
    answer: Option<&str>,
) -> Screen {
    let mut screen = Screen::new();
    screen.set_layout(layout_kind);
    screen.set_model("anthropic/claude-opus-5".into());
    screen.set_input("summarize the change");
    assert_eq!(
        screen.submit_input().as_deref(),
        Some("summarize the change")
    );
    if let Some(reasoning) = reasoning {
        // Leave a long connection/round-trip prefix in the turn clock, then
        // open the reasoning window shortly before the frame is captured.
        screen.turn_mut().set_tick(tick.saturating_sub(12));
        screen.on_reasoning_chunk(reasoning.to_string());
        screen.turn_mut().set_tick(tick);
    } else {
        screen.turn_mut().set_tick(tick);
    }
    if let Some(answer) = answer {
        screen.on_text_chunk(answer.to_string());
    }
    screen
}

/// The live turn phases are intentionally covered at each state and at the two
/// narrow/alternative-layout boundaries where wrapping and sparse Zen output
/// are most likely to regress.
#[test]
fn golden_live_turn_phases() {
    for (name, screen, width) in [
        (
            "phased-connecting-80",
            phased_live_screen(UiLayout::Transcript, 22, None, None),
            80,
        ),
        (
            "phased-connecting-slow-80",
            phased_live_screen(UiLayout::Transcript, 63, None, None),
            80,
        ),
        (
            "phased-reasoning-80",
            phased_live_screen(
                UiLayout::Transcript,
                175,
                Some("Inspecting the workspace.\nComparing the relevant modules."),
                None,
            ),
            80,
        ),
        (
            "phased-streaming-80",
            phased_live_screen(
                UiLayout::Transcript,
                175,
                Some("Inspecting the workspace.\nComparing the relevant modules."),
                Some("The implementation is ready."),
            ),
            80,
        ),
        (
            "phased-connecting-Zen-40",
            phased_live_screen(UiLayout::Zen, 22, None, None),
            40,
        ),
        (
            "phased-connecting-20",
            phased_live_screen(UiLayout::Transcript, 22, None, None),
            20,
        ),
    ] {
        let frame = layout(&screen, width, 24, &Theme::dark());
        let text: Vec<String> = frame.lines.iter().map(|line| line.plain_text()).collect();
        insta::assert_snapshot!(name, text.join("\n"));
    }
}

// -----------------------------------------------------------------------
// Terminal turn-outcome blocks (budget stop, fault)
// -----------------------------------------------------------------------

/// The two terminal events, as the engine actually reports them.
fn budget_exhausted_event() -> AgentEvent {
    AgentEvent::BudgetExhausted {
        kind: BudgetKind::ModelRequests,
        limit: 800,
        usage: BudgetUsage {
            model_requests: 800,
            active_millis: 96_000,
            tool_calls: 1600,
            reported_input_tokens: 412_000,
            reported_output_tokens: 38_000,
            cached_input_tokens: 0,
            cache_write_tokens: 0,
        },
    }
}

fn fault_event() -> AgentEvent {
    AgentEvent::Error("stream ended without a response".to_string())
}

/// A turn that a terminal event lands on, driven through the real reducer
/// entry point. Nothing here hand-builds the `LiveContent` whose use is in
/// question.
fn terminal_event_screen(layout_kind: UiLayout, event: AgentEvent) -> Screen {
    let mut screen = Screen::new();
    screen.set_layout(layout_kind);
    screen.set_model("anthropic/claude-opus-5".into());
    screen.set_input("summarize the change");
    assert_eq!(
        screen.submit_input().as_deref(),
        Some("summarize the change")
    );
    screen.on_event(event);
    screen
}

fn frame_text(screen: &Screen, width: u16) -> Vec<String> {
    layout(screen, width, 24, &Theme::dark())
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect()
}

#[test]
fn golden_context_prompt_cache_states() {
    let usage = |input_tokens, cached_input_tokens, cache_write_tokens| AgentEvent::StreamUsage {
        input_tokens,
        output_tokens: 1,
        cached_input_tokens,
        cache_write_tokens,
    };
    for (name, events) in [
        ("none", vec![]),
        (
            "unreported",
            vec![AgentEvent::RequestUsageUnreported, usage(1_000, None, 500)],
        ),
        ("one", vec![usage(1_000, Some(0), 0)]),
        ("zero-input", vec![usage(0, Some(0), 0)]),
        (
            "partial",
            vec![
                usage(1_200_000, Some(1_092_000), 40_000),
                AgentEvent::RequestUsageUnreported,
                usage(100_000, Some(12), 0),
            ],
        ),
    ] {
        let mut screen = Screen::new();
        for event in events {
            screen.on_event(event);
        }
        let report = screen.context_report();
        screen.on_progress(report);
        for width in [100u16, 32] {
            let rows = frame_text(&screen, width);
            let start = rows
                .iter()
                .position(|row| row.contains("Prompt cache"))
                .expect("the report names the prompt cache");
            let end = rows
                .iter()
                .rposition(|row| row.contains("switches") || row.contains("no requests yet"))
                .unwrap_or(rows.len() - 1);
            insta::assert_snapshot!(
                format!("context-cache-{name}-{width}"),
                rows[start..=end.max(start)].join("\n")
            );
        }
    }
}

/// The fault block promises "send a follow-up to resume from saved history".
/// It has to still be there afterwards. A live `LiveContent::Error` is replaced
/// by the next submission, so the block deleted itself the instant the user did
/// what it asked — the recovery text was true and the screen was not. Drives
/// two real submissions rather than inspecting the live slot, because the
/// deletion only happens on the second one.
#[test]
fn fault_block_survives_the_follow_up_it_advertises() {
    let mut screen = terminal_event_screen(UiLayout::Transcript, fault_event());
    assert!(
        frame_text(&screen, 80)
            .iter()
            .any(|row| row.contains("FAULTED")),
        "the fault block never rendered"
    );

    screen.set_input("continue");
    assert_eq!(screen.submit_input().as_deref(), Some("continue"));

    let rows = frame_text(&screen, 80);
    assert!(
        rows.iter().any(|row| row.contains("FAULTED")),
        "the fault block vanished on the follow-up it advertises: {rows:?}"
    );
    assert!(
        !rows.iter().any(|row| row.contains("esc dismiss")),
        "esc is inert while idle; the block must not advertise it: {rows:?}"
    );
}

/// Resize replay renders cemented history through a different entry point than
/// the live tail. The fault block is the case that discriminates: only the
/// render policy reaching the replay renderer decides whether the replayed row
/// carries the block's cause and recovery rows. A replay that lost the policy
/// would change the row count on resize, against append-only scrollback.
#[test]
fn replayed_history_renders_the_fault_block_with_the_live_policy() {
    let screen = terminal_event_screen(UiLayout::Transcript, fault_event());
    let (lines, _, _, _) =
        crate::ui::view::history::render_history_tail(&screen, 80, &Theme::dark(), None);
    let replayed: Vec<String> = lines.iter().map(|line| line.plain_text()).collect();
    assert!(
        replayed.iter().any(|row| row.contains("FAULTED")),
        "resize replay dropped the render policy: {replayed:?}"
    );
    assert!(
        replayed
            .iter()
            .any(|row| row.contains("send a follow-up to resume")),
        "replay lost the recovery row: {replayed:?}"
    );
}

/// The payload is structured, so `screen::agent` never formats the words and
/// the renderer can vary them by width.
#[test]
fn budget_stop_cements_a_structured_payload() {
    let screen = terminal_event_screen(UiLayout::Transcript, budget_exhausted_event());
    let Some(LiveContent::BudgetExhausted { kind, limit, usage }) = screen
        .transcript()
        .cemented()
        .last()
        .map(|item| &item.content)
    else {
        panic!(
            "expected a structured budget block, got {:?}",
            screen.transcript().cemented().last()
        );
    };
    assert_eq!(*kind, BudgetKind::ModelRequests);
    assert_eq!(*limit, 800);
    assert_eq!(usage.tool_calls, 1600);
}

/// Rendering varies with the flag; routing does not. Both terminal events must
/// leave the turn idle with the approval closed, and the budget event — which
/// routes through the same path a normally-ending turn takes — must also drop
/// the in-flight tool row, on both sides of the gate. A call aborted without a
/// result would otherwise keep rendering as running under a stopped turn.
#[test]
fn terminal_events_clear_the_turn_identically_on_both_paths() {
    {
        for event in [budget_exhausted_event(), fault_event()] {
            let terminal = event.clone();
            let mut screen = Screen::new();
            screen.set_input("summarize the change");
            assert!(screen.submit_input().is_some());
            screen.on_event(AgentEvent::ToolStarted {
                id: "call-1".to_string(),
                name: "read_file".to_string(),
                args: "{\"path\":\"src/lib.rs\"}".to_string(),
            });
            screen.on_event(AgentEvent::ApprovalRequested {
                issuing_message_id: pluto_engine::history::MessageId::from(1),
                request_id: "req-1".to_string(),
                calls: Vec::new(),
            });
            assert!(screen.turn().is_busy(), "{terminal:?}");

            screen.on_event(terminal.clone());

            assert!(!screen.turn().is_busy(), "{terminal:?}");
            assert!(screen.approval().is_none(), "{terminal:?}");
            if matches!(terminal, AgentEvent::BudgetExhausted { .. }) {
                assert!(screen.transcript().running().is_empty());
                let rendered = frame_text(&screen, 80).join("\n");
                assert!(!rendered.contains("read_file"), "{rendered}");
            }
        }
    }
}

/// The budget block is an attention register, never the failure register:
/// nothing failed, and red sends the reader hunting for a problem that does
/// not exist. Asserted on the styled spans, because plain text cannot see it.
#[test]
fn the_budget_block_never_uses_the_error_colour() {
    let theme = Theme::dark();
    let screen = terminal_event_screen(UiLayout::Transcript, budget_exhausted_event());
    let frame = layout(&screen, 80, 24, &theme);
    let headlines = frame
        .lines
        .iter()
        .filter(|line| line.plain_text().contains("STOPPED"))
        .count();
    assert_eq!(headlines, 1, "{:?}", frame_text(&screen, 80));
    for line in frame.lines.iter().filter(|line| {
        let text = line.plain_text();
        text.contains("STOPPED") || text.contains("send a follow-up to continue")
    }) {
        for span in &line.spans {
            if let Span::Styled { style, .. } = span {
                assert_ne!(
                    style.foreground,
                    Some(theme.error),
                    "{:?}",
                    line.plain_text()
                );
            }
        }
    }
}

/// Both blocks must still say the two things that make them actionable at the
/// narrow boundary Phase 2 established: what stopped, and which key recovers.
#[test]
fn terminal_blocks_keep_cause_and_recovery_at_twenty_columns() {
    let budget = frame_text(
        &terminal_event_screen(UiLayout::Transcript, budget_exhausted_event()),
        20,
    );
    assert!(
        budget.contains(&"■ STOPPED · requests".to_string()),
        "{budget:?}"
    );
    assert!(
        budget.contains(&"  ↵ to continue".to_string()),
        "{budget:?}"
    );

    let faulted = frame_text(
        &terminal_event_screen(UiLayout::Transcript, fault_event()),
        20,
    );
    assert!(faulted.contains(&"✗ FAULTED".to_string()), "{faulted:?}");
    assert!(
        faulted.contains(&"  ↵ send to resume".to_string()),
        "{faulted:?}"
    );
    assert!(
        faulted.iter().all(|row| row.chars().count() <= 20),
        "{faulted:?}"
    );
}

/// The turn-outcome blocks are covered at the full width, at the narrow
/// boundary, and in Zen, where the one-line grammar truncates the cause but
/// must never drop the recovery row.
#[test]
fn golden_turn_outcome_blocks() {
    for (name, screen, width) in [
        (
            "budget-block-80",
            terminal_event_screen(UiLayout::Transcript, budget_exhausted_event()),
            80u16,
        ),
        (
            "budget-block-20",
            terminal_event_screen(UiLayout::Transcript, budget_exhausted_event()),
            20,
        ),
        (
            "fault-block-80",
            terminal_event_screen(UiLayout::Transcript, fault_event()),
            80,
        ),
        (
            "fault-block-Zen-40",
            terminal_event_screen(UiLayout::Zen, fault_event()),
            40,
        ),
    ] {
        insta::assert_snapshot!(name, frame_text(&screen, width).join("\n"));
    }
}

// -----------------------------------------------------------------------
// State-band tests.
// -----------------------------------------------------------------------

/// Enter a busy turn through the same submission boundary as production. The
/// band is rendering-only; setup deliberately does not construct a live state
/// by hand because doing so would not prove the experiment branch is selected
/// after a real prompt.
fn state_band_busy_screen(layout_kind: UiLayout) -> Screen {
    let mut screen = Screen::new();
    screen.set_layout(layout_kind);
    screen.set_model("anthropic/claude-opus-5".into());
    screen.set_input("inspect the state-band boundary");
    assert_eq!(
        screen.submit_input().as_deref(),
        Some("inspect the state-band boundary")
    );
    // The state clock is turn-relative, just like the production repaint
    // driver. A nonzero value makes snapshots catch a missing elapsed suffix.
    screen.turn_mut().set_tick(18);
    screen
}

fn state_band_executing_screen(layout_kind: UiLayout) -> Screen {
    let mut screen = state_band_busy_screen(layout_kind);
    screen.set_activity_detail(ActivityDetail::Compact);
    screen.set_input("draft while the batch finishes");
    let calls = (0..5)
        .map(|index| ToolBatchCall {
            id: format!("state-band-tool-{index}"),
            name: "read_file".to_string(),
        })
        .collect::<Vec<_>>();
    screen.on_event(AgentEvent::ToolBatch {
        issuing_message_id: 1.into(),
        calls,
    });
    for index in 0..5 {
        screen.on_event(AgentEvent::ToolStarted {
            id: format!("state-band-tool-{index}"),
            name: "read_file".to_string(),
            args: format!(r#"{{"absolute_path":"src/module_{index}.rs"}}"#),
        });
    }
    screen
}

/// A late reasoning update must be distinguishable from the age of the turn
/// that contains it. The quiet variant advances only the repaint clock, so it
/// exercises the band transition without injecting another provider event.
fn state_band_reasoning_screen(layout_kind: UiLayout, quiet: bool) -> Screen {
    let mut screen = state_band_busy_screen(layout_kind);
    screen.set_activity_detail(ActivityDetail::Compact);
    screen.turn_mut().set_tick(20_000);
    screen.on_event(AgentEvent::ReasoningChunk(
        "Checking the browser global scope before the next smoke test. ".into(),
    ));
    if quiet {
        screen.turn_mut().set_tick(20_225);
    }
    screen
}

fn state_band_approval_screen(layout_kind: UiLayout) -> Screen {
    let mut screen = state_band_busy_screen(layout_kind);
    screen.on_event(AgentEvent::ApprovalRequested {
        issuing_message_id: pluto_engine::history::MessageId::from(1),
        request_id: "state-band-approval".to_string(),
        calls: (0..3)
            .map(|index| {
                approval_call(
                    &format!("state-band-approval-{index}"),
                    &format!("git worktree remove /workspace/stale-{index}"),
                    ApprovalReason::ExplicitHostRequest,
                )
            })
            .collect(),
    });
    // Approval owns keyboard input, but the band must leave a visible composer
    // beneath it. Keeping a draft here makes the boundary observable.
    screen.set_input("review the held calls before deciding");
    screen
}

fn task_list_screen() -> Screen {
    let mut screen = Screen::new();
    screen.set_activity_detail(ActivityDetail::Compact);
    screen.set_model("anthropic/claude-opus-5".into());
    screen.set_input("implement the panel");
    screen.submit_input();
    screen.on_event(AgentEvent::ToolStarted {
        id: "task-list".into(),
        name: "update_plan".into(),
        args: "{}".into(),
    });
    screen.on_event(AgentEvent::ToolResult {
        id: "task-list".into(),
        name: "update_plan".into(),
        output: serde_json::json!({
            "items": [
                {"content": "inspect the state band", "status": "done"},
                {"content": "render the task panel", "status": "in_progress"},
                {"content": "run the gates", "status": "pending"}
            ],
            "done": 1,
            "total": 3
        })
        .to_string(),
        status: ToolStatus::Ok,
    });
    screen
}

#[test]
fn task_list_renders_below_turn_state_and_yields_before_it() {
    let screen = task_list_screen();
    let roomy = lines_in(&layout(&screen, 80, 24, &Theme::dark()), Region::StateBand);
    assert!(
        roomy
            .iter()
            .find(|line| !line.is_empty())
            .is_some_and(|line| line.contains("Working")),
        "{roomy:?}"
    );
    assert!(
        roomy
            .iter()
            .any(|line| line.contains("◐ render the task panel")),
        "{roomy:?}"
    );

    let tight = lines_in(&layout(&screen, 80, 4, &Theme::dark()), Region::StateBand);
    assert!(
        tight.iter().all(|line| !line.contains("task panel")),
        "{tight:?}"
    );
}

/// A list at the engine's 64-item ceiling, for the width where wrapping is
/// worst. Both surfaces must stay bounded: the panel by `MAX_TASK_ROWS`, the
/// cemented block by `MAX_TASK_BODY_LINES`.
fn long_task_list_screen(cemented: bool) -> Screen {
    let mut screen = Screen::new();
    screen.set_activity_detail(ActivityDetail::Compact);
    screen.set_input("exercise the ceiling");
    screen.submit_input();
    screen.on_event(AgentEvent::ToolStarted {
        id: "long".into(),
        name: "update_plan".into(),
        args: "{}".into(),
    });
    let items = (0..64)
        .map(|index| {
            let status = match index {
                _ if cemented || index < 30 => "done",
                30 => "in_progress",
                _ => "pending",
            };
            serde_json::json!({
                "content": format!("task number {index} with a long enough label to wrap"),
                "status": status,
            })
        })
        .collect::<Vec<_>>();
    screen.on_event(AgentEvent::ToolResult {
        id: "long".into(),
        name: "update_plan".into(),
        output: serde_json::json!({
            "items": items,
            "done": if cemented { 64 } else { 30 },
            "total": 64
        })
        .to_string(),
        status: ToolStatus::Ok,
    });
    screen
}

/// The panel's fixtures: an ordinary mid-list `◐`, the 64-item ceiling live and
/// cemented, and the narrow width where wrapping is worst.
#[test]
fn golden_task_list() {
    for (name, screen, width, height) in [
        ("task-list-80", task_list_screen(), 80u16, 24u16),
        ("task-list-40", task_list_screen(), 40, 24),
        ("task-list-20", task_list_screen(), 20, 24),
        ("task-list-long-20", long_task_list_screen(false), 20, 24),
        ("task-list-cemented-20", long_task_list_screen(true), 20, 24),
    ] {
        let frame = layout(&screen, width, height, &Theme::dark());
        let text = frame
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        insta::assert_snapshot!(name, text);
    }
}

#[test]
fn task_status_markers_use_distinct_semantic_inks() {
    let theme = Theme::dark();
    let frame = layout(&task_list_screen(), 80, 24, &theme);
    let marker_ink = |marker: &str| {
        frame
            .lines
            .iter()
            .filter(|line| line.region == Region::StateBand)
            .flat_map(|line| &line.spans)
            .find_map(|span| match span {
                Span::Styled { text, style } if text == marker => style.foreground,
                _ => None,
            })
            .unwrap_or_else(|| panic!("no task marker span for {marker:?}"))
    };

    assert_eq!(marker_ink("● "), theme.tool_result, "done is green");
    assert_eq!(
        marker_ink("◐ "),
        theme.reasoning,
        "in progress uses the warm reasoning ink"
    );
    assert_eq!(marker_ink("○ "), theme.muted, "pending stays muted");

    let completed = frame
        .lines
        .iter()
        .filter(|line| line.region == Region::StateBand)
        .flat_map(|line| &line.spans)
        .find_map(|span| match span {
            Span::Styled { text, style } if text == "inspect the state band" => Some(style),
            _ => None,
        })
        .expect("completed task text");
    assert!(
        completed.attributes.strikethrough,
        "completed task text must be crossed out"
    );
}

#[test]
fn in_progress_task_marker_animates_in_place() {
    let theme = Theme::dark();
    let mut screen = task_list_screen();
    let mut seen = Vec::new();
    for _ in 0..4 {
        let frame = layout(&screen, 80, 24, &theme);
        let marker = frame
            .lines
            .iter()
            .filter(|line| line.region == Region::StateBand)
            .flat_map(|line| &line.spans)
            .find_map(|span| match span {
                Span::Styled { text, .. } if ["◐ ", "◓ ", "◑ ", "◒ "].contains(&text.as_str()) => {
                    Some(text.clone())
                }
                _ => None,
            })
            .expect("animated in-progress marker");
        seen.push(marker);
        for _ in 0..3 {
            screen.tick();
        }
    }

    assert_eq!(seen, ["◐ ", "◓ ", "◑ ", "◒ "]);
}

/// The precedence decision, stated as the inversion it rules out: a full task
/// list must never cost the cancellation affordance a row. `cancelling` answers
/// "can I still stop this", is available nowhere else, and is time-critical;
/// the list is reference material that also reaches the transcript.
#[test]
fn a_full_task_list_never_displaces_the_cancelling_row() {
    let mut with_tasks = long_task_list_screen(false);
    with_tasks.begin_cancel();
    // The control carries the same turn state and no list, so whatever the band
    // renders for it is exactly what the panel is forbidden to cost.
    let mut control = Screen::new();
    control.set_activity_detail(ActivityDetail::Compact);
    control.set_input("exercise the ceiling");
    control.submit_input();
    control.begin_cancel();

    for height in [4u16, 6, 10, 24] {
        let expected = lines_in(
            &layout(&control, 80, height, &Theme::dark()),
            Region::StateBand,
        );
        let actual = lines_in(
            &layout(&with_tasks, 80, height, &Theme::dark()),
            Region::StateBand,
        );
        // Turn-state rows come first and are untouched; the panel may only add
        // rows after them, and at a tight budget adds none. A height where the
        // band yields entirely (4) is pre-existing behavior and applies to the
        // control too, which is why this compares rather than asserting text.
        assert_eq!(
            actual.iter().take(expected.len()).collect::<Vec<_>>(),
            expected.iter().collect::<Vec<_>>(),
            "height {height}: the task panel displaced turn-state chrome"
        );
    }
}

#[test]
fn task_list_never_displaces_the_composer() {
    let screen = task_list_screen();
    let frame = layout(&screen, 40, 6, &Theme::dark());
    assert!(
        frame
            .lines
            .iter()
            .any(|line| line.region == Region::InputContent)
    );
    assert!(frame.live_height <= 6);
    assert!(
        frame
            .lines
            .iter()
            .filter(|line| line.region == Region::StateBand)
            .all(|line| line.cement_id.is_none())
    );
}

fn assert_live_tail_fits_with_composer(screen: &Screen, case: &str, expects_band: bool) {
    for height in [10u16, 24] {
        let frame = layout(screen, 80, height, &Theme::dark());
        assert!(
            frame.live_height <= height as usize,
            "{case} at {height} rows left a live tail of {}: {:?}",
            frame.live_height,
            frame
                .lines
                .iter()
                .map(|line| line.plain_text())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            frame
                .lines
                .iter()
                .any(|line| line.region == Region::StateBand),
            expects_band,
            "{case} at {height} rows had the wrong state-band ownership"
        );
        assert!(
            frame
                .lines
                .iter()
                .any(|line| line.region == Region::InputContent),
            "{case} at {height} rows lost the composer"
        );
        assert!(
            frame
                .lines
                .iter()
                .filter(|line| line.region == Region::StateBand)
                .all(|line| line.cement_id.is_none()),
            "{case} at {height} rows gave chrome a cement id"
        );
    }
}

/// The working band retains its elapsed clock at narrow widths and sorts
/// between transcript content and input chrome.
#[test]
fn state_band_narrow_connecting_keeps_the_clock_and_region_order() {
    let screen = state_band_busy_screen(UiLayout::Transcript);
    let frame = layout(&screen, 20, 24, &Theme::dark());
    let regions = frame
        .lines
        .iter()
        .map(|line| line.region)
        .collect::<Vec<_>>();
    assert!(
        regions
            .windows(2)
            .all(|pair| region_rank(pair[0]) <= region_rank(pair[1])),
        "state band broke region order: {regions:?}"
    );
    let band = lines_in(&frame, Region::StateBand).join("\n");
    assert!(
        band.contains("Working · 1s"),
        "narrow state line dropped its elapsed clock: {band:?}"
    );
    assert!(
        !band.contains("anthro"),
        "provider identity was clipped instead of dropped: {band:?}"
    );
}

#[test]
fn every_model_state_band_is_separated_from_the_submitted_prompt() {
    for screen in [
        state_band_busy_screen(UiLayout::Transcript),
        state_band_reasoning_screen(UiLayout::Transcript, false),
    ] {
        let rows = layout(&screen, 80, 24, &Theme::dark())
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>();
        let state_row = rows
            .iter()
            .position(|row| row.contains("Working ·") || row.contains("Thinking"))
            .expect("busy turn should render its model state band");

        assert_eq!(
            rows.get(state_row.saturating_sub(1)).map(String::as_str),
            Some(""),
            "the submitted prompt and model state band must have a blank-row boundary: {rows:?}"
        );
    }
}

/// Approval wins the shared modal precedence even when a slash palette draft
/// remains underneath it. The dedicated approval surface must use that one
/// decision rather than independently treating the hidden palette as the front
/// view or rendering a competing state-band summary.
#[test]
fn state_band_approval_outranks_a_palette_draft() {
    let mut screen = state_band_busy_screen(UiLayout::Transcript);
    screen.set_input("/");
    assert!(
        screen.composer().palette().is_some(),
        "slash draft did not open a palette"
    );
    screen.on_event(AgentEvent::ApprovalRequested {
        issuing_message_id: pluto_engine::history::MessageId::from(1),
        request_id: "state-band-over-palette".to_string(),
        calls: vec![approval_call(
            "state-band-over-palette-call",
            "git status",
            ApprovalReason::ExplicitHostRequest,
        )],
    });

    let frame = layout(&screen, 80, 24, &Theme::dark());
    let text = frame
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        lines_in(&frame, Region::Palette)
            .iter()
            .any(|line| line.contains("Run this command?")),
        "approval surface disappeared behind the draft palette: {text}"
    );
    assert!(
        lines_in(&frame, Region::StateBand).is_empty(),
        "approval rendered a competing state-band summary: {text}"
    );
    assert!(
        !frame
            .lines
            .iter()
            .any(|line| line.region == Region::InputContent),
        "approval surface unexpectedly exposed the composer: {text}"
    );
}

/// At ordinary terminal sizes a state band must shrink before it displaces the
/// composer. A full executing batch exercises the variable-height live rail;
/// approval and terminal outcomes retain their dedicated surfaces instead of
/// borrowing state-band rows.
#[test]
fn state_band_bounds_every_variable_height_state_above_the_composer() {
    assert_live_tail_fits_with_composer(
        &state_band_executing_screen(UiLayout::Transcript),
        "executing batch",
        false,
    );

    let mut fault = terminal_event_screen(UiLayout::Transcript, fault_event());
    fault.set_input("resume from the saved history");
    let terminal = layout(&fault, 80, 24, &Theme::dark());
    assert!(lines_in(&terminal, Region::StateBand).is_empty());
    assert!(
        lines_in(&terminal, Region::Cement)
            .iter()
            .any(|line| line.contains("FAULTED"))
    );
}

/// The band is the single owner of the live turn phase: the inline transcript
/// must not repeat it, and the status line no longer carries a phase segment at
/// all. Two surfaces announcing the same fact in different words is what this
/// guards against.
#[test]
fn the_state_band_is_the_only_owner_of_the_turn_phase() {
    let phased = state_band_busy_screen(UiLayout::Transcript);
    assert!(phased.statusline_state().layout().shows_status());

    let phased_frame = layout(&phased, 80, 24, &Theme::dark());
    let phased_rows = phased_frame
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>();
    assert!(
        lines_in(&phased_frame, Region::StateBand)
            .iter()
            .any(|line| line.contains("Working ·")),
        "the band did not own the phase: {phased_rows:?}"
    );
    assert!(
        lines_in(&phased_frame, Region::Live).is_empty(),
        "the inline phase leaked through: {phased_rows:?}"
    );

    let status_rows = lines_in(&phased_frame, Region::Status);
    assert!(
        status_rows.iter().any(|line| line.contains("[build]")),
        "the fixture did not render the status view: {status_rows:?}"
    );
    assert!(
        !status_rows.iter().any(|line| line.contains("Working ·")),
        "the status phase duplicated the band: {status_rows:?}"
    );
}

/// `terminal-blocks` keeps its structured outcome in durable history. The
/// state-band experiment must not duplicate that dedicated terminal surface.
#[test]
fn state_band_moves_current_terminal_block_without_duplication() {
    let mut fault = terminal_event_screen(UiLayout::Transcript, fault_event());
    let in_band = layout(&fault, 80, 24, &Theme::dark());
    assert_eq!(
        in_band
            .lines
            .iter()
            .filter(|line| line.plain_text().contains("FAULTED"))
            .count(),
        1,
        "terminal block rendered twice: {:?}",
        in_band
            .lines
            .iter()
            .map(|line| (line.region, line.plain_text()))
            .collect::<Vec<_>>()
    );
    assert!(lines_in(&in_band, Region::StateBand).is_empty());
    assert!(
        lines_in(&in_band, Region::Cement)
            .iter()
            .any(|line| line.contains("FAULTED"))
    );

    // The durable terminal record remains visible while the follow-up is
    // composed; it is not moved into or duplicated by the band.
    fault.set_input("continue after the fault");
    assert_eq!(
        fault.submit_input().as_deref(),
        Some("continue after the fault")
    );
    let recovered = layout(&fault, 80, 24, &Theme::dark());
    assert_eq!(
        recovered
            .lines
            .iter()
            .filter(|line| line.plain_text().contains("FAULTED"))
            .count(),
        1,
        "terminal record did not return to history: {:?}",
        recovered
            .lines
            .iter()
            .map(|line| (line.region, line.plain_text()))
            .collect::<Vec<_>>()
    );
    assert!(
        lines_in(&recovered, Region::Cement)
            .iter()
            .any(|line| line.contains("FAULTED")),
    );
}

/// Band chrome must not promote an in-progress answer merely because it is the
/// extra row that crosses the viewport boundary. This active turn reaches the
/// fixture through real tool transitions: two settled tool rows precede a
/// Markdown value with a safe first paragraph and an unfinished suffix. The
/// latter is essential — `cement_live_prefix` must have content it *could*
/// promote for the band-on/off equality below to be falsifiable. The state band
/// must keep that model content out of its own overflow accounting.
#[test]
fn state_band_chrome_never_cements_streaming_markdown_early() {
    let mut base = state_band_busy_screen(UiLayout::Transcript);
    base.on_text_chunk("settled history used to establish the separator".to_string());
    base.on_event(AgentEvent::PromptTurnComplete {
        response: String::new(),
    });
    base.set_input("stream one answer across the constrained viewport");
    assert!(base.submit_input().is_some());
    for (id, name, args, output) in [
        (
            "state-band-cement-read",
            "read_file",
            r#"{"path":"src/state_band.rs"}"#,
            "settled source row",
        ),
        (
            "state-band-cement-search",
            "search_files",
            r#"{"pattern":"Region::StateBand"}"#,
            "settled search row",
        ),
    ] {
        base.on_event(AgentEvent::ToolStarted {
            id: id.to_string(),
            name: name.to_string(),
            args: args.to_string(),
        });
        base.on_event(AgentEvent::ToolResult {
            id: id.to_string(),
            name: name.to_string(),
            output: output.to_string(),
            status: ToolStatus::Ok,
        });
    }
    base.on_text_chunk("settled assistant paragraph after the tools.\n\n".to_string());
    base.on_text_chunk("in-progress model content".to_string());
    assert_eq!(
        base.transcript()
            .cemented()
            .iter()
            .filter(|item| matches!(&item.content, LiveContent::ToolComplete { .. }))
            .count(),
        2,
        "the fixture must retain settled tool rows before Markdown"
    );
    assert!(
        matches!(
            base.transcript().live(),
            LiveContent::Markdown(markdown)
                if markdown == "settled assistant paragraph after the tools.\n\nin-progress model content"
        ),
        "the fixture must leave a safe Markdown prefix before the active suffix: {:?}",
        base.transcript().live()
    );

    let mut off = base.clone();
    let mut on = base;
    let off_height = layout(&off, 80, u16::MAX, &Theme::dark()).live_height;
    let term_height = u16::try_from(off_height).expect("fixture live height fits a terminal");
    let off_layout = layout(&off, 80, term_height, &Theme::dark());
    let on_layout = layout(&on, 80, term_height, &Theme::dark());
    assert!(
        off_layout.live_height <= usize::from(term_height),
        "off path should fit its exact live height: {:?}",
        off_layout
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
    );
    assert!(
        on_layout.live_height <= usize::from(term_height),
        "band-on chrome displaced the live viewport: {:?}",
        on_layout
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
    );
    assert!(
        !on_layout.cement_live,
        "band-on chrome scheduled an unsafe Markdown cement: {:?}",
        on_layout
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
    );

    let _ = super::normalize(&mut off, &Theme::dark(), 80, term_height);
    let _ = super::normalize(&mut on, &Theme::dark(), 80, term_height);
    assert_eq!(
        on.transcript().cemented(),
        off.transcript().cemented(),
        "state chrome changed the model transcript's cement boundary"
    );
    assert!(
        on_layout
            .lines
            .iter()
            .filter(|line| line.region == Region::StateBand)
            .all(|line| line.cement_id.is_none()),
        "state rows must remain volatile"
    );
}

/// The state-band fixtures cover connecting, fresh and quiet model updates,
/// tool execution, held approval, constrained approval, Zen, and narrow width
/// without moving any shipped snapshots.
#[test]
fn golden_state_band() {
    let connecting = || state_band_busy_screen(UiLayout::Transcript);
    for (name, screen, width, height) in [
        ("state-band-connecting-80", connecting(), 80u16, 24u16),
        (
            "state-band-executing-80",
            state_band_executing_screen(UiLayout::Transcript),
            80,
            24,
        ),
        (
            "state-band-reasoning-fresh-80",
            state_band_reasoning_screen(UiLayout::Transcript, false),
            80,
            24,
        ),
        (
            "state-band-model-wait-80",
            state_band_reasoning_screen(UiLayout::Transcript, true),
            80,
            24,
        ),
        (
            "state-band-approval-80",
            state_band_approval_screen(UiLayout::Transcript),
            80,
            40,
        ),
        (
            "state-band-approval-24rows",
            state_band_approval_screen(UiLayout::Transcript),
            80,
            24,
        ),
        (
            "state-band-Zen-40",
            state_band_busy_screen(UiLayout::Zen),
            40,
            24,
        ),
        ("state-band-20", connecting(), 20, 24),
    ] {
        let frame = layout(&screen, width, height, &Theme::dark());
        let text = frame
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        insta::assert_snapshot!(name, text);
    }
}

/// A bare `/` lists all commands with the first row selected, a typed filter
/// narrows to one candidate, and an unmatched prefix shows the "no matching
/// command" row.
/// Width 20 exercises truncation; palette rows must stay one line wide.
#[test]
fn golden_palette() {
    for ui_layout in [UiLayout::Transcript, UiLayout::Zen] {
        for width in [20u16, 80u16] {
            let mut screen = Screen::new();
            screen.set_layout(ui_layout);
            screen.push_char('/');
            let frame = layout(&screen, width, 40, &Theme::dark());
            let regions: Vec<Region> = frame.lines.iter().map(|l| l.region).collect();
            assert!(
                regions
                    .windows(2)
                    .all(|w| region_rank(w[0]) <= region_rank(w[1])),
                "{ui_layout:?} {width}: {regions:?}"
            );
            let text: Vec<String> = frame.lines.iter().map(|l| l.plain_text()).collect();
            insta::assert_snapshot!(
                format!("palette-open-{ui_layout:?}-{width}"),
                text.join("\n")
            );
        }
    }

    for ui_layout in [UiLayout::Transcript, UiLayout::Zen] {
        let mut screen = Screen::new();
        screen.set_layout(ui_layout);
        for character in "/theme solarized-l".chars() {
            screen.push_char(character);
        }
        let frame = layout(&screen, 80, 40, &Theme::dark());
        let text: Vec<String> = frame.lines.iter().map(|l| l.plain_text()).collect();
        insta::assert_snapshot!(format!("palette-filter-{ui_layout:?}"), text.join("\n"));
    }

    // Typed, not counted in Downs: these goldens pin each group's second-stage
    // frame, and the grouped root's row order belongs to the section
    // vocabulary rather than to this test.
    for (group, name) in [
        ("provider", "palette-provider"),
        ("theme", "palette-theme"),
        ("layout", "palette-layout"),
    ] {
        let mut screen = Screen::new();
        screen.push_char('/');
        for character in group.chars() {
            screen.push_char(character);
        }
        assert!(screen.palette_enter());
        let frame = layout(&screen, 20, 40, &Theme::dark());
        let text: Vec<String> = frame.lines.iter().map(|l| l.plain_text()).collect();
        insta::assert_snapshot!(name, text.join("\n"));
        assert_eq!(screen.composer().text(), &format!("/{group} "));
    }

    for ui_layout in [UiLayout::Transcript, UiLayout::Zen] {
        let mut screen = Screen::new();
        screen.set_layout(ui_layout);
        for character in "/expand".chars() {
            screen.push_char(character);
        }
        let frame = layout(&screen, 80, 40, &Theme::dark());
        let text: Vec<String> = frame.lines.iter().map(|l| l.plain_text()).collect();
        insta::assert_snapshot!(format!("palette-no-match-{ui_layout:?}"), text.join("\n"));
    }
}

fn palette_root_screen(input: &str, busy: bool) -> Screen {
    let registry = test_registry();
    let mut screen = Screen::new();
    if busy {
        screen.set_input_with_registry("work in progress", &registry);
        assert_eq!(screen.submit_input().as_deref(), Some("work in progress"));
    }
    screen.set_input_with_registry(input, &registry);
    screen
}

#[test]
fn palette_root_highlights_the_subsequence_match() {
    let screen = palette_root_screen("/t", false);
    let frame = layout(&screen, 80, 24, &Theme::dark());
    let theme_row = frame
        .lines
        .iter()
        .find(|line| line.plain_text().contains("theme"))
        .expect("fuzzy palette rendered the theme row");
    assert!(theme_row.spans.iter().any(|span| matches!(
        span,
        Span::Styled { text, style }
            if text == "t" && style.attributes.bold
    )));
}

/// These are intentionally new snapshots. The twelve shipped palette goldens
/// remain the byte-level off-path contract.
#[test]
fn golden_palette_root() {
    for (name, input, busy, width) in [
        ("palette-root-80", "/", false, 80u16),
        ("palette-root-20", "/", false, 20),
        ("palette-root-busy-80", "/", true, 80),
        ("palette-root-no-match-80", "/retry", false, 80),
        ("palette-root-fuzzy-80", "/t", false, 80),
    ] {
        let screen = palette_root_screen(input, busy);
        let text = layout(&screen, width, 40, &Theme::dark())
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>();
        insta::assert_snapshot!(name, text.join("\n"));
    }
}

#[test]
fn exit_confirmation_renders_without_replacing_palette_or_composer() {
    for layout_kind in [UiLayout::Transcript, UiLayout::Zen] {
        let mut screen = Screen::new();
        screen.set_layout(layout_kind);
        screen.set_input_with_registry("/theme", &test_registry());
        screen
            .composer_mut()
            .arm_exit_confirmation(std::time::Instant::now() + std::time::Duration::from_secs(1));

        let text = layout(&screen, 80, 24, &Theme::dark())
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Press Ctrl+C again to exit"));
        assert!(text.contains("❯ /theme"));
        assert!(text.contains("↑↓ navigate"));
    }
}

#[test]
fn exit_confirmation_renders_with_overlay_and_approval() {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    let mut overlay = Screen::new();
    overlay.open_model_picker();
    overlay.composer_mut().arm_exit_confirmation(deadline);
    let overlay_text = layout(&overlay, 80, 24, &Theme::dark())
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(overlay_text.contains("Select a model"));
    assert!(overlay_text.contains("Press Ctrl+C again to exit"));

    let mut approval = Screen::new();
    approval.on_event(AgentEvent::ApprovalRequested {
        issuing_message_id: pluto_engine::history::MessageId::from(1),
        request_id: "exit-confirmation".into(),
        calls: vec![],
    });
    approval.composer_mut().arm_exit_confirmation(deadline);
    let approval_text = layout(&approval, 80, 24, &Theme::dark())
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(approval_text.contains("Run these commands?"));
    assert!(approval_text.contains("Press Ctrl+C again to exit"));
}

/// The agent picker at three widths, plus the queued-switch status segment.
///
/// Width 20 is the one that matters: `[build →plan]` is the widest string
/// the status line gained, and how it truncates has to be reviewed rather
/// than assumed.
#[test]
fn golden_agent_picker_and_queued_switch() {
    for width in [20u16, 40u16, 80u16] {
        let mut screen = Screen::new();
        screen.set_agent_catalog(vec![
            crate::ui::agent_picker::AgentChoice::new(
                "build",
                Some("Full-access coding agent".into()),
                "built-in",
            ),
            crate::ui::agent_picker::AgentChoice::new(
                "plan",
                Some("Read-only planning agent".into()),
                "built-in",
            ),
            crate::ui::agent_picker::AgentChoice::new(
                "reviewer",
                Some("Reviews a diff".into()),
                "file",
            ),
        ]);
        screen.open_agent_picker();
        let frame = layout(&screen, width, 40, &Theme::dark());
        let text: Vec<String> = frame.lines.iter().map(|l| l.plain_text()).collect();
        insta::assert_snapshot!(format!("agent-picker-{width}"), text.join("\n"));
    }

    for width in [20u16, 80u16] {
        let mut screen = Screen::new();
        screen.start_session("session-id");
        screen.queue_agent_switch("plan".to_string());
        let frame = layout(&screen, width, 40, &Theme::dark());
        let text: Vec<String> = frame.lines.iter().map(|l| l.plain_text()).collect();
        insta::assert_snapshot!(format!("agent-queued-{width}"), text.join("\n"));
    }
}

/// Budget exhaustion after partial work: the streamed answer and the
/// completed tool batch above it must survive, the notice must explain
/// which limit was hit and how to continue, and the composer must be back.
#[test]
fn golden_budget_exhausted_after_partial_work() {
    for width in [40u16, 80u16] {
        let mut screen = Screen::new();
        screen.start_session("session-id");
        screen.set_input("refactor the budget");
        screen.submit_input();
        screen.on_event(AgentEvent::ToolStarted {
            id: "read".to_string(),
            name: "read_file".to_string(),
            args: r#"{"path":"runner.rs"}"#.to_string(),
        });
        screen.on_event(AgentEvent::ToolResult {
            id: "read".to_string(),
            name: "read_file".to_string(),
            output: "fn run_loop() {}".to_string(),
            status: ToolStatus::Ok,
        });
        screen.on_text_chunk("I started the rewrite and ".to_string());
        screen.on_event(AgentEvent::BudgetExhausted {
            kind: pluto_engine::agent::BudgetKind::ModelRequests,
            limit: 800,
            usage: pluto_engine::agent::BudgetUsage {
                model_requests: 800,
                active_millis: 125_000,
                tool_calls: 1_600,
                reported_input_tokens: 12_000,
                reported_output_tokens: 3_400,
                cached_input_tokens: 0,
                cache_write_tokens: 0,
            },
        });
        let frame = layout(&screen, width, 40, &Theme::dark());
        let text: Vec<String> = frame.lines.iter().map(|l| l.plain_text()).collect();
        insta::assert_snapshot!(format!("budget-exhausted-{width}"), text.join("\n"));
    }
}

/// Every state a session can open in when it cannot answer a prompt yet,
/// rendered whole.
///
/// The notices come from `ProviderState::notices` rather than being
/// retyped here, so the snapshot pins the copy the product actually
/// composes; retyping it would pin this test's opinion of it and go on
/// passing after the real wording changed. Each state pairs a transcript
/// notice with an overlay, and the pairing is the contract: an explanation
/// with no remedy on screen is the failure this whole path replaced.
#[test]
fn golden_onboarding_states() {
    fn failure(name: &str, reason: &str) -> pluto_engine::providers::ProviderFailure {
        pluto_engine::providers::ProviderFailure {
            name: name.to_string(),
            reason: reason.to_string(),
        }
    }
    fn seed(state: &crate::runtime::onboarding::ProviderState) -> Screen {
        let mut screen = Screen::new();
        screen.set_provider_catalog(vec![
            ProviderOption::new(
                "openrouter",
                "Hundreds of models behind one key",
                true,
                false,
            ),
            ProviderOption::new("lmstudio", "A local LM Studio server", false, false),
        ]);
        screen.set_model_catalog(&std::collections::BTreeMap::from([(
            "test/model".to_string(),
            pluto_engine::config::ModelDescriptor {
                id: "test/model".to_string(),
                provider: "test".to_string(),
                wire_model: "model".to_string(),
                ..Default::default()
            },
        )]));
        screen.start_session("7c57b6cb-7783-4f2e-a6f6-99d04e4afbaa");
        // From the real `HOME` so the notice renders home-relative and the
        // golden does not bake in a developer path.
        let config_path = std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
            .join(".pluto/config.toml");
        for notice in state.notices(&config_path) {
            screen.cement_session_update(notice);
        }
        screen
    }

    let states = [
        (
            "missing",
            crate::runtime::onboarding::ProviderState::Missing,
        ),
        (
            "unusable",
            crate::runtime::onboarding::ProviderState::Unusable(vec![
                failure("acme", "provider \"acme\" needs credential ACME_API_KEY"),
                failure(
                    "local",
                    "provider configuration for \"local\" is invalid: missing base_url",
                ),
            ]),
        ),
        (
            "no-model",
            crate::runtime::onboarding::ProviderState::NoModel {
                warnings: Vec::new(),
            },
        ),
        (
            "degraded",
            crate::runtime::onboarding::ProviderState::Ready {
                warnings: vec![failure(
                    "acme",
                    "provider \"acme\" needs credential ACME_API_KEY",
                )],
            },
        ),
    ];

    for (name, state) in states {
        for width in [40u16, 80u16] {
            let mut screen = seed(&state);
            // The overlay each state opens is part of what is asserted:
            // the remedy has to be on screen beside the explanation.
            if state.needs_model() {
                screen.begin_model_selection();
            } else if !state.is_ready() {
                screen.begin_provider_onboarding();
            }
            let frame = layout(&screen, width, 40, &Theme::dark());
            let text: Vec<String> = frame.lines.iter().map(|l| l.plain_text()).collect();
            insta::assert_snapshot!(format!("onboarding-{name}-{width}"), text.join("\n"));
        }
    }
}

#[test]
fn expanded_restored_child_renders_its_transcript_rows() {
    let id = SubagentId::try_from(format!("sa_{:032x}", 1)).unwrap();
    let mut screen = Screen::new();
    screen.start_session("root-session");
    screen.restore_subagents([SubagentRecord {
        id: id.clone(),
        parent_session_id: "root-session".to_string(),
        child_session_id: "private-child-session".to_string(),
        continuation_of: None,
        history_start_message_id: 0.into(),
        ordinal: 1,
        occurrence: ToolCallOccurrence {
            parent_session_id: "root-session".to_string(),
            issuing_message_id: 12.into(),
            call_id: ToolCallId::from("provider-call-id"),
        },
        operation_id: None,
        agent: "review".to_string(),
        model: "provider/model".to_string(),
        mode: SubagentMode::Spawn,
        notice: NoticeState::Pending {
            kind: pluto_engine::history::CompletionNoticeKind::Spawn,
            notice_id: pluto_engine::history::NoticeId::for_subagent(&id),
        },
        prompt: "private child prompt".to_string(),
        title: "Review changes".to_string(),
        status: SubagentRecordStatus::Terminal(SubagentTerminalStatus::Completed),
        outcome: None,
        input_tokens: Some(5),
        output_tokens: Some(8),
        started_at: std::time::SystemTime::now(),
        ended_at: Some(std::time::SystemTime::now()),
        retired_at: Some(std::time::SystemTime::now()),
    }]);
    assert_eq!(screen.cycle_subagent_selection(true), Some(id.clone()));
    assert_eq!(
        screen.select_subagent_for_inspection(),
        Some((id.clone(), true))
    );
    let Some(crate::ui::contract::UiEffect::LoadSubagentTranscript { request, .. }) =
        screen.request_subagent_transcript(&id)
    else {
        panic!("the inspected child has no transcript request");
    };
    screen.install_subagent_transcript(
        &id,
        request,
        Ok(vec![IdentifiedHistoryEntry {
            id: 31.into(),
            entry: HistoryEntry::Message(Message {
                role: Role::Assistant,
                content: "Restored child transcript is visible".to_string(),
                tool_call_id: None,
                tool_calls: Vec::new(),
                reasoning: None,
                tool_status: None,
            }),
        }]),
    );

    let frame = layout(&screen, 120, 40, &Theme::dark());
    let panel = lines_in(&frame, Region::Live).join("\n");
    assert!(
        panel.contains("Restored child transcript is visible"),
        "{panel}"
    );
    assert!(!panel.contains("private-child-session"), "{panel}");
    assert!(!panel.contains("provider-call-id"), "{panel}");
}

/// A prompt typed while the session cannot answer it: the refusal names
/// the remedy for *this* block, and the composer keeps what was typed.
///
/// Both blocks are rendered because the wrong sentence is worse than none
/// — a user with a working provider and no model must not be told to add
/// a provider.
#[test]
fn golden_onboarding_refusals() {
    for (name, open) in [("no-provider", true), ("no-model", false)] {
        let mut screen = Screen::new();
        screen.set_provider_catalog(vec![ProviderOption::new(
            "openrouter",
            "Hundreds of models behind one key",
            true,
            false,
        )]);
        screen.start_session("7c57b6cb-7783-4f2e-a6f6-99d04e4afbaa");
        if open {
            screen.begin_provider_onboarding();
        } else {
            screen.begin_model_selection();
        }
        // Escape dismisses the overlay; the block does not go with it.
        screen.handle_overlay_key(Key::Esc);
        screen.set_input("summarize this repo".to_string());
        let block = screen.prompt_block().expect("the session is blocked");
        screen.refuse_blocked_prompt(block);

        let frame = layout(&screen, 80, 40, &Theme::dark());
        let text: Vec<String> = frame.lines.iter().map(|l| l.plain_text()).collect();
        insta::assert_snapshot!(format!("onboarding-refused-{name}"), text.join("\n"));
    }
}

/// Pin that the selected palette row is actually reversed-video (the ANSI
/// `\x1b[7m` attribute must be present, not just the `▸` marker).
#[test]
fn golden_palette_styled_reverse_row() {
    crossterm::style::force_color_output(true);
    let mut screen = Screen::new();
    screen.push_char('/');
    let frame = layout(&screen, 80, 40, &Theme::dark());
    let text: Vec<String> = frame.lines.iter().map(encode_line).collect();
    insta::assert_snapshot!(text.join("\n"));
}

/// The `/permissions` overlay, including the two states that are easy to
/// get wrong: the prefix marker that says a grant covers more than it
/// shows, and an empty list that has to distinguish "nothing saved" from
/// "nothing matched your search".
#[test]
fn golden_permissions_lists_grants_and_distinguishes_the_two_empties() {
    use crate::ui::permissions_picker::GrantChoice;

    let render = |screen: &Screen| {
        layout(screen, 80, 40, &Theme::dark())
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n")
    };

    let mut screen = Screen::new();
    screen.open_permissions_picker(vec![
        GrantChoice::new(
            "7",
            "bash",
            "cargo test",
            true,
            // The real vocabulary, not a stand-in: the golden is the one
            // place the whole row is read as a user would read it, so a
            // reworded reason should show up here rather than leaving the
            // snapshot quietly describing text nobody ships.
            None,
            "7h 58m",
        ),
        GrantChoice::new(
            "9",
            "bash",
            "cargo test && ./deploy.sh",
            false,
            Some(ApprovalReason::ExplicitHostRequest.to_string()),
            "12m",
        ),
    ]);
    insta::assert_snapshot!("permissions-list", render(&screen));

    let mut filtered = screen.clone();
    // Reached through the overlay's own key handling, so the golden shows
    // what a real search produces rather than a hand-built state.
    for character in "zzz".chars() {
        filtered.handle_overlay_key(crate::ui::contract::Key::Char(character));
    }
    insta::assert_snapshot!("permissions-no-match", render(&filtered));

    let mut empty = Screen::new();
    empty.open_permissions_picker(Vec::new());
    insta::assert_snapshot!("permissions-empty", render(&empty));
}

/// The `/resume` picker had no golden at any width, so the one overlay whose
/// rows carry four optional segments — message count, originating workspace,
/// the current-session marker, and a filter that hides all of them — was
/// never read back as a user reads it. Added when the picker views moved
/// onto shared chrome; the frames here were verified byte-identical against
/// the pre-refactor renderer.
#[test]
fn golden_session_picker() {
    let render = |screen: &Screen| {
        layout(screen, 80, 40, &Theme::dark())
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n")
    };

    let mut screen = Screen::new();
    screen.start_session("s-2");
    screen.open_resume_picker(vec![
        crate::ui::session_picker::SessionChoice::new("s-1", "fix the build", 12),
        // The running session: marked, and still selectable.
        crate::ui::session_picker::SessionChoice::new("s-2", "write the parser", 3),
        // A session from another checkout, which names its workspace.
        crate::ui::session_picker::SessionChoice::new("s-3", "no messages yet", 0)
            .from_elsewhere("~/dev/other"),
    ]);
    insta::assert_snapshot!("session-picker", render(&screen));

    let mut filtered = screen.clone();
    for character in "zzz".chars() {
        filtered.handle_overlay_key(crate::ui::contract::Key::Char(character));
    }
    insta::assert_snapshot!("session-picker-no-match", render(&filtered));
}

fn picker_palette_lines(screen: &Screen, width: u16) -> String {
    layout(screen, width, 40, &Theme::dark())
        .lines
        .iter()
        .filter(|line| line.region == Region::Palette)
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n")
}

fn model_picker_fixture() -> Screen {
    use pluto_engine::config::{
        CapabilityEvidence, ModelCapability, ModelDescriptor, ReasoningEffort,
    };

    let mut screen = Screen::new();
    let models = std::collections::BTreeMap::from([
        (
            "acme/atlas".to_string(),
            ModelDescriptor {
                id: "acme/atlas".to_string(),
                provider: "acme".to_string(),
                wire_model: "atlas".to_string(),
                display_name: Some("Atlas".to_string()),
                capabilities: vec![ModelCapability::Thinking],
                support_efforts: vec![ReasoningEffort::Low, ReasoningEffort::High],
                reasoning_style: pluto_engine::config::ReasoningStyle::Flat,
                tool_support: CapabilityEvidence::Supported,
                ..Default::default()
            },
        ),
        (
            "openrouter/compact".to_string(),
            ModelDescriptor {
                id: "openrouter/compact".to_string(),
                provider: "openrouter".to_string(),
                wire_model: "compact".to_string(),
                display_name: Some("Compact".to_string()),
                tool_support: CapabilityEvidence::Supported,
                ..Default::default()
            },
        ),
    ]);
    screen.set_model("acme/atlas".to_string());
    screen
        .selection_mut()
        .set_reasoning_effort(Some(ReasoningEffort::High));
    screen.set_model_catalog(&models);
    screen.open_model_picker();
    screen
}

fn agent_picker_fixture() -> Screen {
    let mut screen = Screen::new();
    screen.set_agent_catalog(vec![
        crate::ui::agent_picker::AgentChoice::new(
            "build",
            Some("Full-access coding agent".into()),
            "built-in",
        ),
        crate::ui::agent_picker::AgentChoice::new(
            "plan",
            Some("Read-only planning agent".into()),
            "built-in",
        ),
        crate::ui::agent_picker::AgentChoice::new(
            "reviewer",
            Some("Reviews a diff".into()),
            "file",
        ),
    ]);
    screen.open_agent_picker();
    screen
}

fn session_picker_fixture() -> Screen {
    let mut screen = Screen::new();
    screen.start_session("s-2");
    screen.open_resume_picker(vec![
        crate::ui::session_picker::SessionChoice::new("s-1", "fix the build", 12),
        crate::ui::session_picker::SessionChoice::new("s-2", "write the parser", 3),
        crate::ui::session_picker::SessionChoice::new("s-3", "no messages yet", 0)
            .from_elsewhere("~/dev/other"),
    ]);
    screen
}

fn permissions_picker_fixture() -> Screen {
    let mut screen = Screen::new();
    screen.open_permissions_picker(vec![
        crate::ui::permissions_picker::GrantChoice::new(
            "7",
            "bash",
            "cargo test",
            true,
            None,
            "7h 58m",
        ),
        crate::ui::permissions_picker::GrantChoice::new(
            "9",
            "bash",
            "cargo test && ./deploy.sh",
            false,
            Some(ApprovalReason::ExplicitHostRequest.to_string()),
            "12m",
        ),
    ]);
    screen
}

fn palette_picker_fixture() -> Screen {
    let mut screen = Screen::new();
    screen.set_input("/");
    screen
}

#[test]
fn golden_unified_palette_wide() {
    let palette = palette_picker_fixture();
    insta::assert_snapshot!("unified-palette-80", picker_palette_lines(&palette, 80));
}

/// The experimental branch gets a narrow frame of its own; legacy snaps above
/// stay untouched so review can compare both contracts side by side.
#[test]
fn golden_unified_palette_narrow() {
    let palette = palette_picker_fixture();
    insta::assert_snapshot!("unified-palette-20", picker_palette_lines(&palette, 20));
}

#[test]
fn golden_unified_palette_busy() {
    let mut busy_palette = palette_picker_fixture();
    busy_palette.set_input("work in progress");
    assert_eq!(
        busy_palette.submit_input().as_deref(),
        Some("work in progress")
    );
    busy_palette.set_input("/");
    insta::assert_snapshot!(
        "unified-palette-busy-80",
        picker_palette_lines(&busy_palette, 80)
    );
}

#[test]
fn golden_unified_model_picker() {
    let model = model_picker_fixture();
    insta::assert_snapshot!("unified-model-80", picker_palette_lines(&model, 80));
}

#[test]
fn golden_unified_agent_picker_busy() {
    let mut busy_agent = agent_picker_fixture();
    busy_agent.set_input("switch agents after this turn");
    assert_eq!(
        busy_agent.submit_input().as_deref(),
        Some("switch agents after this turn")
    );
    busy_agent.open_agent_picker();
    insta::assert_snapshot!(
        "unified-agent-busy-80",
        picker_palette_lines(&busy_agent, 80)
    );
}

#[test]
fn golden_unified_session_picker() {
    let session = session_picker_fixture();
    insta::assert_snapshot!("unified-session-80", picker_palette_lines(&session, 80));
}

#[test]
fn golden_unified_permissions_picker() {
    let permissions = permissions_picker_fixture();
    insta::assert_snapshot!(
        "unified-permissions-80",
        picker_palette_lines(&permissions, 80)
    );
}

#[test]
fn unified_picker_legends_share_navigation_and_dismissal_vocabulary() {
    let mut fixtures = vec![
        palette_picker_fixture(),
        model_picker_fixture(),
        agent_picker_fixture(),
        session_picker_fixture(),
        permissions_picker_fixture(),
    ];
    for screen in &mut fixtures {
        let rows = picker_palette_lines(screen, 120);
        let legend = rows
            .lines()
            .find(|line| line.contains("↑↓ navigate"))
            .expect("every unified picker has a legend");
        assert!(
            legend.contains(" • "),
            "legend lacks separators: {legend:?}"
        );
        assert!(
            legend.contains("Esc cancel"),
            "legend lacks dismissal: {legend:?}"
        );
        assert!(
            !legend.contains("↑↓ move"),
            "legacy movement wording leaked: {legend:?}"
        );
    }
}

#[test]
fn unified_picker_reports_hidden_filtered_rows() {
    let mut screen = Screen::new();
    screen.set_agent_catalog(
        (0..9)
            .map(|index| {
                crate::ui::agent_picker::AgentChoice::new(
                    format!("agent-{index}"),
                    Some("picker pagination fixture".to_string()),
                    "test",
                )
            })
            .collect(),
    );
    screen.open_agent_picker();

    assert!(
        picker_palette_lines(&screen, 120).contains("▼ 1 more"),
        "the shared picker must expose rows beyond its visible page"
    );
}

fn approval_call(id: &str, command: &str, reason: ApprovalReason) -> ApprovalCall {
    ApprovalCall {
        id: id.to_string(),
        name: "bash".to_string(),
        args: format!(r#"{{"command":"{command}"}}"#),
        reason,
    }
}

fn rendered(screen: &Screen, width: u16, height: u16) -> String {
    layout(screen, width, height, &Theme::dark())
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n")
}

fn prompt_for(calls: Vec<ApprovalCall>) -> Screen {
    let mut screen = Screen::new();
    screen.on_event(AgentEvent::ApprovalRequested {
        issuing_message_id: pluto_engine::history::MessageId::from(1),
        request_id: "golden".to_string(),
        calls,
    });
    screen
}

/// The prompt every user sees by default, which had never been rendered by
/// any test.
///
/// Both existing approval goldens use `ExplicitHostRequest` — the rare
/// case, where the model deliberately asks to leave the sandbox. With no
/// `[tools.external_runner]` configured, which is the shipped default,
/// every prompt is `SandboxUnavailable` instead. That screen appeared in
/// zero snapshots, so the line that repeated on all of them was invisible
/// to review; it took running the real binary to notice.
#[test]
fn golden_approval_in_the_default_no_sandbox_configuration() {
    let screen = prompt_for(vec![approval_call(
        "call-default",
        "printf \\\"alpha again\\\"",
        ApprovalReason::SandboxUnavailable,
    )]);
    insta::assert_snapshot!("approval-sandbox-unavailable", rendered(&screen, 80, 40));
}

/// One batch carrying both reasons.
///
/// The point of keeping the two wordings unalike is that the alarming one
/// stands out; that claim is only testable where they sit next to each
/// other, and it is exactly the case a single-call golden cannot show.
#[test]
fn golden_approval_mixed_reasons_keep_the_alarming_one_distinct() {
    let screen = prompt_for(vec![
        approval_call("c1", "cargo test", ApprovalReason::SandboxUnavailable),
        approval_call(
            "c2",
            "curl example.com",
            ApprovalReason::ExplicitHostRequest,
        ),
        approval_call("c3", "ls -la", ApprovalReason::SandboxUnavailable),
    ]);
    let text = rendered(&screen, 80, 40);

    assert!(
        text.contains("Run these commands?"),
        "a multi-call batch must use the plural heading: {text}"
    );
    insta::assert_snapshot!("approval-mixed-reasons", text);
}

/// A long command at a narrow width, where wrapping and truncation happen.
#[test]
fn golden_approval_wraps_a_long_command_at_a_narrow_width() {
    let screen = prompt_for(vec![approval_call(
        "call-long",
        "cargo test --workspace --all-features -- --nocapture --test-threads 1",
        ApprovalReason::SandboxUnavailable,
    )]);
    insta::assert_snapshot!("approval-narrow", rendered(&screen, 39, 40));
}

/// Every action row renders, with the marker on exactly the selected one,
/// at every selection index.
///
/// Not a golden: the property is "the marker tracks the selection for all
/// N rows", and pinning five snapshots would assert the wording five times
/// while still not saying that. The two goldens above cover the wording.
#[test]
fn every_approval_action_can_be_selected_and_marks_exactly_one_row() {
    let mut screen = prompt_for(vec![approval_call(
        "call-nav",
        "ls",
        ApprovalReason::SandboxUnavailable,
    )]);

    for index in 0..ApprovalAction::COUNT {
        let text = rendered(&screen, 80, 40);
        let marked = text.lines().filter(|line| line.contains('▸')).count();
        // The heading carries a marker too, so the action list contributes
        // exactly one more.
        assert_eq!(
            marked, 2,
            "selection {index} marked {marked} rows, expected the heading plus one action:\n{text}"
        );

        let expected = ApprovalAction::from_index(index).expect("index within COUNT");
        assert!(
            text.lines()
                .any(|line| line.contains('▸') && line.contains(expected.label())),
            "selection {index} did not mark {:?}:\n{text}",
            expected
        );
        for action in ApprovalAction::ALL {
            assert!(
                text.contains(action.label()),
                "row {action:?} missing at selection {index}:\n{text}"
            );
        }
        screen.move_approval(1);
    }
}

/// No approval line may reach the terminal's final column at any width.
///
/// Writing it puts xterm-compatible terminals into wrap-pending state,
/// where a later resize reflows volatile rows into native scrollback. The
/// repaint sweep asserts this for the transcript; the approval palette is
/// rendered by its own component, and a long reason string pushed against
/// that limit is exactly how it would first be broken here.
#[test]
fn approval_lines_never_reach_the_wrap_pending_column() {
    use pluto_tui::geometry::inline_content_width;
    use unicode_width::UnicodeWidthStr;

    let screen = prompt_for(vec![
        approval_call(
            "c1",
            "cargo test --workspace --all-features -- --nocapture",
            ApprovalReason::ExplicitHostRequest,
        ),
        approval_call("c2", "ls", ApprovalReason::SandboxUnavailable),
    ]);

    for terminal_width in [20u16, 24, 40, 60, 80, 120] {
        // `layout` takes the *content* width, which is what reserves the
        // final column; passing the terminal width here would assert
        // against a frame the renderer never produces. Mirrors how
        // `repaint_invariants` drives the same property.
        let content_width = inline_content_width(terminal_width).expect("widths above start at 20");
        let frame = layout(&screen, content_width, 40, &Theme::dark());
        for line in &frame.lines {
            let text = line.plain_text();
            assert!(
                UnicodeWidthStr::width(text.as_str()) < terminal_width as usize,
                "terminal width {terminal_width}: line reached the wrap-pending column: {text:?}"
            );
        }
    }
}

#[test]
fn golden_approval_hides_composer_and_renders_selection() {
    let mut screen = Screen::new();
    screen.on_event(AgentEvent::ApprovalRequested {
        issuing_message_id: pluto_engine::history::MessageId::from(1),
        request_id: "approval-golden".to_string(),
        calls: vec![ApprovalCall {
            id: "call-golden".to_string(),
            name: "bash".to_string(),
            args: r#"{"command":"ls -la ~/.config/nvim/ 2>/dev/null","cwd":"/Users/devajitasem/dev/pluto"}"#.to_string(),
            reason: ApprovalReason::ExplicitHostRequest,
        }],
    });
    let frame = layout(&screen, 80, 40, &Theme::dark());
    assert!(screen.approval().is_some());
    assert!(frame.caret.is_none());
    assert!(
        frame
            .lines
            .iter()
            .all(|line| !matches!(line.region, Region::InputChrome | Region::InputContent))
    );
    let text = frame
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!("approval-prompt", text);

    screen.move_approval(1);
    let selected = layout(&screen, 80, 40, &Theme::dark());
    let selected_text = selected
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!("approval-selected-session", selected_text);
}

#[test]
fn golden_rejection_restores_composer_after_feedback_choice() {
    let mut screen = Screen::new();
    screen.on_event(AgentEvent::ApprovalRequested {
        issuing_message_id: pluto_engine::history::MessageId::from(1),
        request_id: "approval-rejection".to_string(),
        calls: vec![ApprovalCall {
            id: "call-rejection".to_string(),
            name: "bash".to_string(),
            args: r#"{"command":"ls -la ~/.config/nvim/"}"#.to_string(),
            reason: ApprovalReason::ExplicitHostRequest,
        }],
    });
    screen.select_approval(3);
    assert!(screen.confirm_approval().is_some());
    let frame = layout(&screen, 80, 24, &Theme::dark());
    assert!(frame.caret.is_some());
    assert!(
        frame
            .lines
            .iter()
            .any(|line| line.plain_text().contains("Rejected: Running:"))
    );
    assert!(
        frame
            .lines
            .iter()
            .any(|line| line.region == Region::InputContent)
    );
    let text = frame
        .lines
        .iter()
        .map(|line| line.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!("approval-rejection-feedback", text);
}

/// A screen carrying the two result shapes that render as something other
/// than raw output: an `edit_file` diff (numbered gutter, per-sign ink, a
/// create suppressed to its headline) and a `list_directory` whose wire
/// summary is lifted into the headline.
///
/// Kept out of `canonical_screen` deliberately. That screen is the baseline
/// every other golden shares, and widening it to cover these would have
/// reflowed every committed snapshot for content most of them are not
/// about.
fn mutation_screen() -> Screen {
    let mut screen = Screen::new();
    let report = |operation: &str, path: &str, added: usize, removed: usize, diff: &str| {
        serde_json::json!({
            "operation": operation,
            "path": path,
            "final_size": 512,
            "sha256": "0".repeat(64),
            "lines_added": added,
            "lines_removed": removed,
            "diff": diff,
            "diff_truncated": false,
        })
        .to_string()
    };
    screen.transcript_mut().push_cemented_for_test(CementedItem::new(
        1,
        LiveContent::ToolComplete {
            name: "edit_file".to_string(),
            args: r#"{"absolute_path":"pluto-cli/src/ui/toolview.rs"}"#.to_string(),
            // Two hunks: the second proves old and new diverge, and the
            // long line proves a continuation row keeps a blank gutter.
            output: report(
                "edit",
                "pluto-cli/src/ui/toolview.rs",
                3,
                2,
                "@@ -8,4 +8,5 @@\n fn diff_color(line: &str) -> Color {\n-    let color = muted;\n+    let color = theme.muted; // the gutter is scaffolding, not content\n+    let sign = line.as_bytes().first();\n@@ -98,3 +99,2 @@\n     let mut spans = Vec::new();\n-    for line in self.lines.iter() {\n+    for row in rows.iter() {",
            ),
            status: ToolStatus::Ok,
        },
    ));
    screen.transcript_mut().push_cemented_for_test(CementedItem::new(
        2,
        LiveContent::ToolComplete {
            name: "write_file".to_string(),
            args: r#"{"absolute_path":"src/palindrome.rs"}"#.to_string(),
            output: report(
                "create",
                "src/palindrome.rs",
                4,
                0,
                "@@ -1,0 +1,4 @@\n+pub fn is_palindrome(s: &str) -> bool {\n+    let c: Vec<char> = s.chars().collect();\n+    c.iter().eq(c.iter().rev())\n+}",
            ),
            status: ToolStatus::Ok,
        },
    ));
    screen
        .transcript_mut()
        .push_cemented_for_test(CementedItem::new(
            3,
            LiveContent::ToolComplete {
                name: "list_directory".to_string(),
                args: r#"{"absolute_path":"pluto-cli/src/ui"}"#.to_string(),
                output: serde_json::json!({
                    "entries": ["toolview.rs\t9210", "view.rs\t41880"],
                    "directories": 0,
                    "files": 2,
                    "truncated": false,
                })
                .to_string(),
                status: ToolStatus::Ok,
            },
        ));
    screen
}

/// Pins how a diff body, a suppressed create, and a lifted summary actually
/// render — the paths no committed golden covered.
#[test]
fn golden_mutation_and_summary_results() {
    for ui_layout in [UiLayout::Transcript, UiLayout::Zen] {
        for width in [20u16, 40u16, 80u16] {
            let mut screen = mutation_screen();
            screen.set_layout(ui_layout);
            let frame = layout(&screen, width, 40, &Theme::dark());
            let text: Vec<String> = frame.lines.iter().map(|line| line.plain_text()).collect();
            let name = format!("mutation-{ui_layout:?}-{width}");
            insta::assert_snapshot!(name, text.join("\n"));
        }
    }
}

/// One styled snapshot pins the inks the plain-text goldens cannot see:
/// the gutter must be muted while the line it numbers carries its own
/// per-sign color.
#[test]
fn golden_mutation_styled() {
    crossterm::style::force_color_output(true);
    let frame = layout(&mutation_screen(), 80, 40, &Theme::dark());
    let text: Vec<String> = frame.lines.iter().map(encode_line).collect();
    insta::assert_snapshot!("mutation-styled", text.join("\n"));
}

#[test]
fn golden_ansi_stripped_frames() {
    for ui_layout in [UiLayout::Transcript, UiLayout::Zen] {
        for width in [20u16, 40u16, 80u16] {
            let mut screen = canonical_screen();
            screen.set_layout(ui_layout);
            let frame = layout(&screen, width, 40, &Theme::dark());
            let text: Vec<String> = frame
                .lines
                .iter()
                // Tagged for reviewability; snapshot the plain text lines.
                .map(|l| l.plain_text())
                .collect();
            let name = format!("ansi_stripped-{ui_layout:?}-{width}");
            insta::assert_snapshot!(name, text.join("\n"));
        }
    }
}

/// One unstripped snapshot per layout pins that styling (ANSI SGR) is
/// actually applied, not just the glyphs.
#[test]
fn golden_styled_single_layout() {
    // crossterm 0.29 honors NO_COLOR; snapshots must be hermetic.
    crossterm::style::force_color_output(true);
    for ui_layout in [UiLayout::Transcript, UiLayout::Zen] {
        let mut screen = canonical_screen();
        screen.set_layout(ui_layout);
        let frame = layout(&screen, 40, 40, &Theme::dark());
        let text: Vec<String> = frame.lines.iter().map(encode_line).collect();
        let name = format!("styled-{ui_layout:?}");
        insta::assert_snapshot!(name, text.join("\n"));
    }
}

/// One turn's calls under one rail, per layout/width: the `╭─ n calls`
/// header, the `│ ` gutter carrying a truncated body and its hint, and the
/// `╰ ` on the last block. The rail is charged to the content width, so this
/// also pins that a railed row never grows past the terminal.
#[test]
fn golden_turn_rail() {
    use pluto_engine::agent::{AgentEvent, ToolBatchCall};

    let calls = [
        (
            "read_file",
            r#"{"absolute_path":"pluto-cli/src/ui/view.rs"}"#,
        ),
        (
            "search_files",
            r#"{"pattern":"component","glob":"**/*.rs"}"#,
        ),
        ("bash", r#"{"command":"cargo test"}"#),
    ];
    for ui_layout in [UiLayout::Transcript, UiLayout::Zen] {
        for width in [20u16, 40u16, 80u16] {
            let mut screen = Screen::new();
            screen.set_layout(ui_layout);
            screen.on_event(AgentEvent::ToolBatch {
                issuing_message_id: 1.into(),
                calls: calls
                    .iter()
                    .enumerate()
                    .map(|(index, (name, _))| ToolBatchCall {
                        id: format!("c{index}"),
                        name: (*name).to_string(),
                    })
                    .collect(),
            });
            for (index, (name, args)) in calls.iter().enumerate() {
                screen.on_event(AgentEvent::ToolStarted {
                    id: format!("c{index}"),
                    name: (*name).to_string(),
                    args: (*args).to_string(),
                });
            }
            for (index, (name, _)) in calls.iter().enumerate() {
                screen.on_event(AgentEvent::ToolResult {
                    id: format!("c{index}"),
                    name: (*name).to_string(),
                    // The first call is long enough to truncate, so the
                    // rail has to carry a hint row and an ordinal too.
                    output: (0..=index * 4).map(|n| format!("out{n}\n")).collect(),
                    status: ToolStatus::Ok,
                });
            }
            let frame = layout(&screen, width, 40, &Theme::dark());
            assert!(
                frame.lines.iter().all(|line| line.display_width() <= width),
                "{ui_layout:?} {width}: a row outgrew the terminal"
            );
            let text: Vec<String> = frame.lines.iter().map(|l| l.plain_text()).collect();
            insta::assert_snapshot!(format!("turn-rail-{ui_layout:?}-{width}"), text.join("\n"));
        }
    }
}

#[test]
fn golden_waiting_for_subagents_in_both_layouts_and_widths() {
    use pluto_engine::agent::AgentEvent;

    for ui_layout in [UiLayout::Transcript, UiLayout::Zen] {
        let mut screen = Screen::new();
        screen.set_layout(ui_layout);
        screen.set_model("provider/model".into());
        screen.set_input("finish the delegated task");
        assert!(screen.submit_input().is_some());
        screen.on_event(AgentEvent::TextChunk(
            "The answer is ready while the child is finishing.".into(),
        ));
        screen.on_event(AgentEvent::ChildrenWaitStarted);
        let quiet_ticks = crate::ui::screen::MODEL_UPDATE_QUIET_AFTER
            .as_millis()
            .div_ceil(crate::ui::contract::TICK_INTERVAL.as_millis())
            as usize
            + 1;
        screen.turn_mut().set_tick(quiet_ticks);

        let mut text = String::new();
        for (label, width) in [("wide", 80), ("narrow", 10)] {
            let frame = layout(&screen, width, 14, &Theme::dark());
            let frame_text = frame
                .lines
                .iter()
                .map(|line| line.plain_text())
                .collect::<Vec<_>>()
                .join("\n");
            let wait_label = if width > 20 {
                "Waiting for subagents"
            } else {
                "Waiting"
            };
            assert_eq!(
                frame_text.matches(wait_label).count(),
                1,
                "wait status must appear once across the complete frame:\n{frame_text}"
            );
            assert!(!frame_text.contains("Waiting for model"), "{frame_text}");
            text.push_str(&format!(
                "--- {label} ({width} columns) ---\n{frame_text}\n"
            ));
        }
        insta::assert_snapshot!(format!("children-wait-{ui_layout:?}"), text);
    }
}

/// Compact activity receipts at the narrow, normal, and wide review
/// widths. These snapshots pin one-line coalesced rows and the stable
/// heading in both chrome layouts.
#[test]
fn golden_compact_activity_rail() {
    use pluto_engine::agent::AgentEvent;

    let calls = [
        (
            "read_file",
            r#"{"absolute_path":"pluto-cli/src/ui/components/status.rs"}"#,
        ),
        (
            "read_file",
            r#"{"absolute_path":"pluto-cli/src/ui/components/view.rs"}"#,
        ),
        (
            "search_files",
            r#"{"pattern":"activity","glob":"pluto-cli/src/ui/**/*.rs"}"#,
        ),
        ("bash", r#"{"command":"cargo test -p pluto-cli"}"#),
        (
            "read_file",
            r#"{"absolute_path":"pluto-cli/src/ui/model.rs"}"#,
        ),
    ];
    for ui_layout in [UiLayout::Transcript, UiLayout::Zen] {
        for width in [20u16, 80u16, 120u16] {
            let mut screen = Screen::new();
            screen.set_layout(ui_layout);
            screen.set_activity_detail(ActivityDetail::Compact);
            screen.on_event(AgentEvent::ReasoningChunk(
                "Fixing the inconsistent statusline gap. ".into(),
            ));
            for (index, (name, args)) in calls.iter().enumerate() {
                let id = format!("activity-{index}");
                screen.on_event(AgentEvent::ToolStarted {
                    id: id.clone(),
                    name: (*name).to_string(),
                    args: (*args).to_string(),
                });
                screen.on_event(AgentEvent::ToolResult {
                    id,
                    name: (*name).to_string(),
                    output: "ok".into(),
                    status: ToolStatus::Ok,
                });
            }
            screen.on_event(AgentEvent::PromptTurnComplete {
                response: String::new(),
            });
            let frame = layout(&screen, width, 40, &Theme::dark());
            assert!(frame.lines.iter().all(|line| line.display_width() <= width));
            let text: Vec<String> = frame.lines.iter().map(|line| line.plain_text()).collect();
            insta::assert_snapshot!(
                format!("compact-activity-{ui_layout:?}-{width}"),
                text.join("\n")
            );
        }
    }
}

/// A collapsed batch group (summary + targets + expand hint) and its
/// expanded companion, per layout/width. Groups render identically in both
/// layouts — the target row is summary, not body — and the expanded form
/// reproduces every member's full output, so this pins the byte-level
/// contract for the batch view.
#[test]
fn golden_batch_group() {
    let members = vec![
        ToolGroupMember {
            args: r#"{"absolute_path":"src/main.rs","start_line":1}"#.to_string(),
            output: "fn main() {}\n".to_string(),
        },
        ToolGroupMember {
            args: r#"{"absolute_path":"src/lib.rs","start_line":1}"#.to_string(),
            output: "pub mod ui;\n".to_string(),
        },
        ToolGroupMember {
            args: r#"{"absolute_path":"src/state.rs","start_line":1}"#.to_string(),
            output: "#[derive(Default)]\npub struct State;\n".to_string(),
        },
        ToolGroupMember {
            args: r#"{"absolute_path":"Cargo.toml","start_line":1}"#.to_string(),
            output: "[workspace]\nmembers = []\n".to_string(),
        },
    ];

    for ui_layout in [UiLayout::Transcript, UiLayout::Zen] {
        for width in [20u16, 40u16, 80u16] {
            let mut collapsed = Screen::new();
            collapsed.set_layout(ui_layout);
            collapsed
                .transcript_mut()
                .push_cemented_for_test(CementedItem::new(
                    1,
                    LiveContent::ToolGroup {
                        name: "read_file".to_string(),
                        members: members.clone(),
                    },
                ));
            let frame = layout(&collapsed, width, 40, &Theme::dark());
            let text: Vec<String> = frame.lines.iter().map(|l| l.plain_text()).collect();
            let name = format!("batch-group-{ui_layout:?}-{width}");
            insta::assert_snapshot!(name, text.join("\n"));

            let mut expanded = Screen::new();
            expanded.set_layout(ui_layout);
            expanded
                .transcript_mut()
                .push_cemented_for_test(CementedItem::new(
                    1,
                    LiveContent::ToolGroupExpanded {
                        name: "read_file".to_string(),
                        members: members.clone(),
                    },
                ));
            let frame = layout(&expanded, width, 40, &Theme::dark());
            let text: Vec<String> = frame.lines.iter().map(|l| l.plain_text()).collect();
            let name = format!("batch-expanded-{ui_layout:?}-{width}");
            insta::assert_snapshot!(name, text.join("\n"));
        }
    }
}

use crate::ui::test_utils::screen_with_child_session;

fn live_rows(frame: &Frame) -> Vec<String> {
    frame
        .lines
        .iter()
        .filter(|line| line.region != Region::Cement)
        .map(|line| line.plain_text())
        .collect()
}

#[test]
fn child_session_view_fits_every_height_and_keeps_its_header() {
    for ui_layout in [UiLayout::Transcript, UiLayout::Zen] {
        let screen = screen_with_child_session(ui_layout, 40);
        for width in [10, 40, 80] {
            for height in 4..=40 {
                let frame = layout(&screen, width, height, &Theme::dark());
                let visible = live_rows(&frame);
                let overlay_rows = frame
                    .lines
                    .iter()
                    .filter(|line| line.region == Region::Palette)
                    .count();
                // The composer tail may exceed a tiny viewport on its own; the
                // view must only use the rows that tail leaves.
                let tail_rows = visible.len() - overlay_rows;
                assert!(
                    overlay_rows <= usize::from(height).saturating_sub(tail_rows),
                    "{ui_layout:?} {width}x{height}: {overlay_rows} view rows over a {tail_rows}-row tail:\n{}",
                    visible.join("\n")
                );
                // Room for the rule, title, hint, and one body row.
                if overlay_rows >= 4 {
                    let text = visible.join("\n");
                    assert!(text.contains("#1"), "{width}x{height}:\n{text}");
                    // Narrow widths wrap the item, so match its last token.
                    assert!(text.contains("39"), "{width}x{height}:\n{text}");
                }
            }
        }
    }
}

#[test]
fn child_session_view_reaches_the_omitted_marker_at_its_oldest_output() {
    let mut screen = screen_with_child_session(UiLayout::Transcript, 100);
    let following = live_rows(&layout(&screen, 80, 14, &Theme::dark())).join("\n");
    assert!(
        !following.contains("older child output omitted"),
        "{following}"
    );

    super::normalize(&mut screen, &Theme::dark(), 80, 14);
    for _ in 0..40 {
        screen.handle_overlay_key(Key::PageUp);
    }
    let oldest = live_rows(&layout(&screen, 80, 14, &Theme::dark())).join("\n");
    assert!(
        oldest.contains("… older child output omitted …"),
        "{oldest}"
    );
    assert!(oldest.contains("newer rows below"), "{oldest}");

    screen.handle_overlay_key(Key::End);
    let followed = live_rows(&layout(&screen, 80, 14, &Theme::dark())).join("\n");
    assert!(followed.contains("child step 99"), "{followed}");
}

#[test]
fn scrolled_child_session_view_keeps_its_rows_while_output_arrives() {
    let id = SubagentId::try_from(format!("sa_{:032x}", 41)).expect("canonical fixture id");
    let progress = |screen: &mut Screen, item: usize| {
        screen.on_subagent_event(
            id.clone(),
            1,
            pluto_engine::tools::subagent::SubagentEvent::Inner(Box::new(AgentEvent::Progress(
                format!("child step {item}"),
            ))),
        );
    };
    let steps = |screen: &mut Screen| {
        super::normalize(screen, &Theme::dark(), 80, 14);
        live_rows(&layout(screen, 80, 14, &Theme::dark()))
            .into_iter()
            .filter(|row| row.contains("child step"))
            .collect::<Vec<_>>()
    };
    // 96 notices fill the child's retention, so later ones evict from the front.
    for retained in [40, 96] {
        let mut screen = screen_with_child_session(UiLayout::Transcript, retained);
        steps(&mut screen);
        screen.handle_overlay_key(Key::PageUp);
        let scrolled = steps(&mut screen);
        let newest = format!("child step {}", retained - 1);
        assert!(
            !scrolled.is_empty() && !scrolled.contains(&newest),
            "{scrolled:?}"
        );

        progress(&mut screen, retained);
        progress(&mut screen, retained + 1);
        assert_eq!(steps(&mut screen), scrolled, "{retained} retained");

        screen.handle_overlay_key(Key::End);
        progress(&mut screen, retained + 2);
        let followed = steps(&mut screen);
        let latest = format!("child step {}", retained + 2);
        assert!(followed.last() == Some(&latest), "{followed:?}");
    }
}

#[test]
fn child_session_view_covers_root_live_rows_and_restores_them_on_close() {
    let mut screen = screen_with_child_session(UiLayout::Transcript, 3);
    screen.on_event(AgentEvent::TextChunk("ROOT-LIVE-PIN streaming".into()));

    let covered = live_rows(&layout(&screen, 80, 14, &Theme::dark())).join("\n");
    assert!(!covered.contains("ROOT-LIVE-PIN"), "{covered}");
    assert!(covered.contains("child step 2"), "{covered}");

    assert!(screen.handle_overlay_key(Key::Esc).is_empty());
    let restored = live_rows(&layout(&screen, 80, 14, &Theme::dark())).join("\n");
    assert!(restored.contains("ROOT-LIVE-PIN"), "{restored}");
    assert!(!restored.contains("Esc close"), "{restored}");
}

#[test]
fn golden_child_session_view_in_both_layouts_and_widths() {
    for ui_layout in [UiLayout::Transcript, UiLayout::Zen] {
        let mut screen = screen_with_child_session(ui_layout, 100);
        let mut text = String::new();
        for (label, width) in [("wide", 80), ("narrow", 24)] {
            screen.handle_overlay_key(Key::End);
            let following = layout(&screen, width, 14, &Theme::dark());
            super::normalize(&mut screen, &Theme::dark(), width, 14);
            for _ in 0..40 {
                screen.handle_overlay_key(Key::PageUp);
            }
            let oldest = layout(&screen, width, 14, &Theme::dark());
            for (state, frame) in [("following", following), ("oldest", oldest)] {
                text.push_str(&format!(
                    "--- {label} ({width} columns), {state} ---\n{}\n",
                    live_rows(&frame).join("\n")
                ));
            }
        }
        insta::assert_snapshot!(format!("child-session-{ui_layout:?}"), text);
    }
}
