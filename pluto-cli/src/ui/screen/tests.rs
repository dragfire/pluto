use super::test_api::ScreenTestExt;

/// Models routinely open by narrating the prompt back. Because the heading
/// is pinned for the whole segment, such a sentence would sit above the
/// rail restating what the user typed one line above it.
#[test]
fn pinned_headings_skip_sentences_that_restate_the_request() {
    use crate::ui::transcript::content::first_complete_headline;
    assert_eq!(
        first_complete_headline(
            "The user is asking me to solve fibonacci in typescript. \
                 I will write the file and run it. "
        )
        .as_deref(),
        Some("I will write the file and run it.")
    );
    assert_eq!(
        first_complete_headline("The user says \"run it\". Running the script now. ").as_deref(),
        Some("Running the script now.")
    );
    // A sentence that merely mentions the user is not a restatement.
    assert_eq!(
        first_complete_headline("Checking what the user config sets. ").as_deref(),
        Some("Checking what the user config sets.")
    );
    // Nothing but restatement leaves the heading unset, which renders the
    // neutral `Working` label rather than an empty rail heading.
    assert_eq!(
        first_complete_headline("The user wants a file. The user is asking for it. "),
        None
    );
    // Skipping a restatement must not promote a fragment of it. The
    // splitter breaks on the period inside the quote, leaving `fix that".`
    // as the next candidate; it starts lowercase and says one thing.
    assert_eq!(
        first_complete_headline(
            "The user is asking to fix a bug: \"toggling renders an inconsistent gap. \
                 fix that\". I will read the statusline component. "
        )
        .as_deref(),
        Some("I will read the statusline component.")
    );
    // Bare acknowledgements are sentences but not headings.
    assert_eq!(
        first_complete_headline("Good. Now I will run the suite. ").as_deref(),
        Some("Now I will run the suite.")
    );
}

use super::Screen;
use super::turn::BusyState;
use crate::ui::command::test_registry;
use crate::ui::contract::UiEffect;
use crate::ui::screen::composer::PromptBlock;
use crate::ui::screen::statusline::UiLayout;
use crate::ui::toolview::MAX_TOOL_BODY_LINES;
use crate::ui::transcript::{ActivityDetail, CementedItem, LiveContent, Rail, ReasoningState};
use crate::ui::transcript::{ActivityState, paragraph_boundary};
use pluto_engine::agent::{AgentEvent, ToolStatus};
use pluto_engine::history::{Message as StoredMessage, Role};

#[test]
fn reasoning_headline_waits_for_a_chunk_split_sentence_boundary() {
    let mut reasoning = ReasoningState::new("Inspecting the UI state.".to_string());
    assert_eq!(reasoning.headline(), None);
    reasoning.push_str(" transitions continue");
    assert_eq!(reasoning.headline(), Some("Inspecting the UI state."));
}

#[test]
fn reasoning_headline_uses_latest_complete_sentence_and_keeps_incomplete_tail() {
    let mut reasoning =
        ReasoningState::new("First observation. Second conclusion! unfinished".to_string());
    assert_eq!(reasoning.headline(), Some("Second conclusion!"));
    reasoning.push_str(" tail");
    assert_eq!(reasoning.headline(), Some("Second conclusion!"));
    reasoning.push_str("? ");
    assert_eq!(reasoning.headline(), Some("unfinished tail?"));
}

#[test]
fn compact_activity_pins_the_first_complete_reasoning_sentence() {
    let mut activity = ActivityState::new();
    activity.push_reasoning("First observation. Second conclusion. ");
    assert_eq!(activity.heading.as_deref(), Some("First observation."));
    assert_eq!(activity.reasoning.headline(), Some("Second conclusion."));
}

#[test]
fn reasoning_headline_normalizes_lines_markdown_and_unicode() {
    let reasoning =
        ReasoningState::new("##   Inspecting   日本語 state\n- Checking café output\n".to_string());
    assert_eq!(reasoning.headline(), Some("Checking café output"));
    assert_eq!(
        reasoning.text(),
        "##   Inspecting   日本語 state\n- Checking café output\n"
    );
}

#[test]
fn layout_cycles_transcript_zen() {
    let mut screen = Screen::new();
    assert_eq!(screen.statusline_state().layout(), UiLayout::Transcript);
    let next = screen.statusline_state().layout().cycle();
    screen.statusline_state_mut().set_layout(next);
    assert_eq!(screen.statusline_state().layout(), UiLayout::Zen);
    let next = screen.statusline_state().layout().cycle();
    screen.statusline_state_mut().set_layout(next);
    assert_eq!(screen.statusline_state().layout(), UiLayout::Transcript);
}

#[test]
fn legacy_layout_labels_map_to_transcript() {
    assert_eq!(UiLayout::from_label("classic"), Some(UiLayout::Transcript));
    assert_eq!(UiLayout::from_label("hybrid"), Some(UiLayout::Transcript));
    assert_eq!(UiLayout::from_label("zen"), Some(UiLayout::Zen));
}

/// Cycling asks; it does not decide. The predecessor of this method
/// mutated the label directly and told the user the mode had changed while
/// the engine kept running the previous agent's tools.
#[test]
fn cycling_requests_the_next_agent_without_moving_the_active_one() {
    let mut screen = Screen::new();
    screen.set_agent_catalog(vec![
        crate::ui::agent_picker::AgentChoice::new("build", None, "built-in"),
        crate::ui::agent_picker::AgentChoice::new("plan", None, "built-in"),
    ]);

    let effect = screen.cycle_agent().expect("a switch request");

    assert_eq!(
        effect,
        UiEffect::RequestAgentSwitch {
            name: "plan".to_string(),
            persist: true
        }
    );
    assert_eq!(screen.selection().agent(), "build");
}

#[test]
fn cycling_wraps_and_refuses_while_a_request_is_in_flight() {
    let mut screen = Screen::new();
    screen.set_agent_catalog(vec![
        crate::ui::agent_picker::AgentChoice::new("build", None, "built-in"),
        crate::ui::agent_picker::AgentChoice::new("plan", None, "built-in"),
    ]);

    assert!(screen.cycle_agent().is_some());
    // Second press before the engine answers must not queue a second
    // request for an agent the engine has not heard about.
    assert!(screen.cycle_agent().is_none());

    screen.accept_agent_switch("plan".to_string());
    assert_eq!(screen.selection().agent(), "plan");
    let effect = screen.cycle_agent().expect("wraps to the first agent");
    assert_eq!(
        effect,
        UiEffect::RequestAgentSwitch {
            name: "build".to_string(),
            persist: true
        }
    );
}

#[test]
fn a_lone_agent_has_nothing_to_cycle_to() {
    let mut screen = Screen::new();
    screen.set_agent_catalog(vec![crate::ui::agent_picker::AgentChoice::new(
        "build", None, "built-in",
    )]);
    assert!(screen.cycle_agent().is_none());
}

/// The queue must leave a durable trace. A statusline marker alone
/// disappears the moment the switch lands, and the user's evidence that
/// their keystroke registered goes with it.
#[test]
fn a_queued_switch_is_cemented_and_marked_before_it_lands() {
    let mut screen = Screen::new();
    screen.start_session("s");
    screen.set_agent_catalog(vec![
        crate::ui::agent_picker::AgentChoice::new("build", None, "built-in"),
        crate::ui::agent_picker::AgentChoice::new("plan", None, "built-in"),
    ]);
    screen.cycle_agent();

    screen.queue_agent_switch("plan".to_string());

    assert_eq!(screen.selection().queued_agent(), Some("plan"));
    assert_eq!(screen.selection().agent(), "build");
    assert!(screen.transcript().cemented().iter().any(|item| matches!(
        &item.content,
        LiveContent::SessionUpdate(text) if text.contains("queued")
    )));

    screen.accept_agent_switch("plan".to_string());
    assert_eq!(screen.selection().agent(), "plan");
    assert_eq!(screen.selection().queued_agent(), None);
}

#[test]
fn a_rejected_switch_leaves_the_active_agent_and_says_why() {
    let mut screen = Screen::new();
    screen.start_session("s");
    screen.reject_agent_switch("ghost", "unknown agent".to_string());

    assert_eq!(screen.selection().agent(), "build");
    assert!(screen.transcript().cemented().iter().any(|item| matches!(
        &item.content,
        LiveContent::SessionUpdate(text) if text.contains("unknown agent")
    )));
}

#[test]
fn session_header_precedes_history_and_transitions_append_compact_updates() {
    let mut screen = Screen::new();
    screen.set_model("provider/initial".to_string());
    screen.start_session("session-id");
    screen.restore(
        &[StoredMessage {
            role: Role::User,
            content: "restored".to_string(),
            tool_call_id: None,
            tool_calls: Vec::new(),
            reasoning: None,
            tool_status: None,
        }],
        1,
    );
    screen.set_model("provider/next".to_string());
    screen.cement_session_metadata_update(false);
    screen.accept_agent_switch("plan".to_string());
    screen.set_layout(UiLayout::Zen);
    assert!(matches!(
        screen.transcript().cemented()[0].content,
        LiveContent::SessionHeader { .. }
    ));
    assert!(matches!(
        screen.transcript().cemented()[1].content,
        LiveContent::Echo(_)
    ));
    assert!(matches!(
        screen.transcript().cemented()[2].content,
        LiveContent::SessionUpdate(_)
    ));
    assert!(matches!(
        screen.transcript().cemented()[3].content,
        LiveContent::SessionUpdate(_)
    ));
    assert!(matches!(
        screen.transcript().cemented()[4].content,
        LiveContent::SessionUpdate(_)
    ));
}

#[test]
fn clear_transcript_keeps_the_session_header_and_model_only() {
    let mut screen = Screen::new();
    screen.set_model("provider/kept".to_string());
    screen.start_session("session-id");
    screen
        .transcript_mut()
        .push_cemented_for_test(truncated_tool(2, &long_tool_output("first")));
    screen
        .transcript_mut()
        .push_cemented_for_test(CementedItem::new(
            3,
            LiveContent::Echo("a whole conversation".to_string()),
        ));
    // Make `expand_latest` track an id so the clear's cleanup is observable.
    assert!(screen.expand_latest(), "tool is truncated enough to expand");
    assert_eq!(
        screen.transcript().cemented().len(),
        4,
        "header + tool + echo + expansion"
    );

    let id_before = screen.transcript().next_cement_id();
    screen.clear_transcript();

    assert_eq!(
        screen.transcript().cemented().len(),
        1,
        "only the session header survives"
    );
    assert!(matches!(
        screen.transcript().cemented()[0].content,
        LiveContent::SessionHeader { .. }
    ));
    assert_eq!(
        screen.selection().model(),
        "provider/kept",
        "model is session state, not transcript"
    );
    assert_eq!(
        screen.transcript().next_cement_id(),
        id_before,
        "cement ids stay monotonic so the emit-once watermark never regresses"
    );
    // Expansions reference cleared ids; dropping them keeps future
    // `expand_latest` walks clean even though ids keep increasing.
    assert!(
        !screen.expand_latest(),
        "no expandable block survives a clear"
    );
    assert_eq!(screen.transcript().cemented().len(), 1);
}

#[test]
fn clear_transcript_without_a_header_drops_everything() {
    let mut screen = Screen::new();
    screen
        .transcript_mut()
        .push_cemented_for_test(CementedItem::new(
            1,
            LiveContent::Echo("no session ever started".to_string()),
        ));
    screen.set_model("provider/kept".to_string());

    screen.clear_transcript();

    assert!(screen.transcript().cemented().is_empty());
    assert_eq!(screen.selection().model(), "provider/kept");
}

#[test]
fn a_cleared_transcript_still_stacks_session_updates() {
    let mut screen = Screen::new();
    screen.set_model("provider/kept".to_string());
    screen.start_session("session-id");
    screen
        .transcript_mut()
        .push_cemented_for_test(CementedItem::new(2, LiveContent::Echo("old".to_string())));
    screen.clear_transcript();

    // The surviving header keeps `cement_session_update` working, so the
    // session continues to narrate itself after the clear.
    screen.cement_session_metadata_update(false);
    assert!(matches!(
        screen.transcript().cemented().last().unwrap().content,
        LiveContent::SessionUpdate(_)
    ));
}

#[test]
fn phase_switch_cements_previous_content() {
    let mut screen = Screen::new();
    screen.on_text_chunk("answer".to_string());
    screen.on_reasoning_chunk("reason".to_string());

    assert_eq!(
        screen.transcript().live(),
        &LiveContent::Reasoning("reason".into())
    );
    assert_eq!(
        screen.transcript().cemented()[0].content,
        LiveContent::Markdown("answer".to_string())
    );
}

#[test]
fn leading_whitespace_only_text_does_not_split_reasoning_from_the_answer() {
    let mut screen = Screen::new();
    screen.set_activity_detail(ActivityDetail::Compact);
    screen.on_reasoning_chunk("reasoning".to_string());
    screen.on_text_chunk("    \n\t\n  \n".to_string());

    assert!(screen.transcript().cemented().is_empty());
    assert_eq!(
        screen.transcript().live(),
        &LiveContent::Activity({
            let mut activity = ActivityState::new();
            activity.push_reasoning("reasoning");
            activity
        })
    );

    screen.on_text_chunk("A real answer starts here.".to_string());
    assert_eq!(screen.transcript().cemented().len(), 1);
    // The first chunk carrying text closes the window into a receipt.
    assert!(matches!(
        screen.transcript().cemented()[0].content,
        LiveContent::ThoughtReceipt { .. }
    ));
    assert_eq!(
        screen.transcript().live(),
        &LiveContent::Markdown("A real answer starts here.".to_string())
    );
}

#[test]
fn submitting_input_cements_echo_and_starts_spinner() {
    let mut screen = Screen::new();
    screen.set_input("ls");

    assert_eq!(screen.submit_input().as_deref(), Some("ls"));
    assert_eq!(
        screen.transcript().cemented()[0].content,
        LiveContent::Echo("ls".to_string())
    );
    assert_eq!(
        screen.transcript().live(),
        &LiveContent::Spinner {
            label: "Thinking".to_string(),
            detail: Some(screen.selection().spinner_detail()),
        }
    );
    assert!(screen.turn().is_busy());
}

/// Submit one prompt and leave the composer idle for the next one — a
/// successful `submit_input` flips the screen to `Busy`, which would
/// refuse a second submission.
fn submit_idle(screen: &mut Screen, registry: &crate::ui::command::CommandRegistry, text: &str) {
    screen.set_input_with_registry(text, registry);
    assert_eq!(screen.submit_input().as_deref(), Some(text));
    screen.turn.set_busy(BusyState::Idle);
}

#[test]
fn history_up_and_down_walk_entries_and_restore_the_draft() {
    let registry = test_registry();
    let mut screen = Screen::new();
    for text in ["a", "b"] {
        submit_idle(&mut screen, &registry, text);
    }
    screen.set_input_with_registry("wip", &registry);

    screen.history_previous_with_registry(&registry);
    assert_eq!(screen.composer().text(), "b");
    screen.history_previous_with_registry(&registry);
    assert_eq!(screen.composer().text(), "a");
    screen.history_next_with_registry(&registry);
    assert_eq!(screen.composer().text(), "b");
    // Past the newest entry the draft comes back and browsing ends.
    screen.history_next_with_registry(&registry);
    assert_eq!(screen.composer().text(), "wip");
    // Browsing over, another Down is a no-op on the live composer.
    screen.history_next_with_registry(&registry);
    assert_eq!(screen.composer().text(), "wip");

    // The walk is still intact: Up from the restored draft starts at the
    // newest entry again (the draft is saved fresh, not replayed stale).
    screen.history_previous_with_registry(&registry);
    assert_eq!(screen.composer().text(), "b");
}

#[test]
fn history_is_a_noop_on_empty_history_and_down_without_browsing() {
    let registry = test_registry();
    let mut screen = Screen::new();
    screen.set_input("untouched");

    screen.history_previous_with_registry(&registry);
    assert_eq!(screen.composer().text(), "untouched");
    screen.history_next_with_registry(&registry);
    assert_eq!(screen.composer().text(), "untouched");
    assert!(screen.history_entries().is_empty());
}

#[test]
fn history_clamps_at_the_oldest_entry() {
    let registry = test_registry();
    let mut screen = Screen::new();
    for text in ["a", "b", "c"] {
        submit_idle(&mut screen, &registry, text);
    }
    screen.set_input("wip");

    // More Ups than entries: the walk pins at the oldest instead of
    // falling off the top.
    for _ in 0..5 {
        screen.history_previous_with_registry(&registry);
    }
    assert_eq!(screen.composer().text(), "a");
    // And Down still walks forward from the clamped position.
    screen.history_next_with_registry(&registry);
    assert_eq!(screen.composer().text(), "b");
}

#[test]
fn history_dedupes_consecutive_submissions_only() {
    let registry = test_registry();
    let mut screen = Screen::new();
    for text in ["x", "x"] {
        submit_idle(&mut screen, &registry, text);
    }
    assert_eq!(screen.history_entries().len(), 1);

    // A repeat separated by another prompt is a distinct entry again, the
    // way bash's `ignoredups` treats only adjacent repeats.
    submit_idle(&mut screen, &registry, "y");
    submit_idle(&mut screen, &registry, "x");
    assert_eq!(screen.history_entries().len(), 3);
    assert_eq!(screen.history_entries(), ["x", "y", "x"]);
}

#[test]
fn history_ignores_whitespace_only_submissions() {
    let registry = test_registry();
    let mut screen = Screen::new();
    screen.set_input_with_registry("   \n\t ", &registry);
    assert_eq!(screen.submit_input().as_deref(), Some("   \n\t "));
    // The composer accepted and echoed it, but whitespace-only text is not
    // worth recalling.
    screen.turn.set_busy(BusyState::Idle);
    assert!(screen.history_entries().is_empty());

    screen.set_input_with_registry("real", &registry);
    screen.submit_input();
    assert_eq!(screen.history_entries(), ["real"]);
    screen.turn.set_busy(BusyState::Idle);
}

#[test]
fn history_caps_at_max_entries_dropping_the_oldest() {
    let registry = test_registry();
    let mut screen = Screen::new();
    for index in 0..101 {
        submit_idle(&mut screen, &registry, &format!("prompt {index}"));
    }

    assert_eq!(screen.history_entries().len(), 100);
    // The very first entry was drained; the oldest survivor is prompt 1.
    screen.history_previous_with_registry(&registry);
    assert_eq!(screen.composer().text(), "prompt 100");
    for _ in 0..99 {
        screen.history_previous_with_registry(&registry);
    }
    assert_eq!(screen.composer().text(), "prompt 1");
}

#[test]
fn submitted_steers_are_recorded_for_history_recall() {
    let registry = test_registry();
    let mut screen = Screen::new();
    screen.turn.set_busy(BusyState::Busy);
    screen.set_input_with_registry("focus the parser", &registry);

    assert!(screen.submit_steer().is_some());
    assert_eq!(screen.history_entries(), ["focus the parser"]);

    screen.history_previous_with_registry(&registry);
    assert_eq!(screen.composer().text(), "focus the parser");

    // And a *refused* steer (while cancelling, or over the pending cap)
    // leaves nothing behind — the guard is the refusal, not history.
    screen.turn.set_busy(BusyState::Cancelling);
    screen.set_input_with_registry("dropped", &registry);
    assert!(screen.submit_steer().is_none());
    assert_eq!(screen.history_entries(), ["focus the parser"]);
}

#[test]
fn refused_submissions_are_not_recorded() {
    let registry = test_registry();
    let mut screen = Screen::new();

    // Empty input is refused by `submit_input` itself.
    assert_eq!(screen.submit_input(), None);
    // A submit while cancelling is refused before anything mutates.
    screen.begin_cancel();
    screen.set_input_with_registry("hi", &registry);
    assert_eq!(screen.submit_input(), None);
    assert_eq!(screen.composer().text(), "hi");
    // A prompt blocked at onboarding never reaches `submit_input`.
    let mut blocked = Screen::new();
    blocked.set_prompt_block(Some(PromptBlock::NoProvider));
    blocked.set_input_with_registry("hi", &registry);
    crate::ui::command::dispatch::submit(&mut blocked, &registry);
    assert_eq!(blocked.composer().text(), "hi");

    assert!(screen.history_entries().is_empty());
    assert!(blocked.history_entries().is_empty());

    // None of the refusals poisoned the funnel: a real submit records.
    screen.turn.set_busy(BusyState::Idle);
    screen.set_input_with_registry("go", &registry);
    assert_eq!(screen.submit_input().as_deref(), Some("go"));
    assert_eq!(screen.history_entries(), ["go"]);
}

#[test]
fn editing_while_browsing_keeps_walking_from_where_you_are() {
    let registry = test_registry();
    let mut screen = Screen::new();
    for text in ["a", "b", "c"] {
        submit_idle(&mut screen, &registry, text);
    }
    screen.set_input("wip");

    screen.history_previous_with_registry(&registry); // "c"
    screen.history_previous_with_registry(&registry); // "b"
    // Edit the recalled entry in place.
    screen.set_input_with_registry("b edited", &registry);
    // Up keeps walking further back rather than resetting to the newest.
    screen.history_previous_with_registry(&registry);
    assert_eq!(screen.composer().text(), "a");
    // Down walks forward through the saved entries as if nothing changed.
    screen.history_next_with_registry(&registry);
    assert_eq!(screen.composer().text(), "b");
    screen.history_next_with_registry(&registry);
    assert_eq!(screen.composer().text(), "c");
    // Past the newest, the original draft returns and browsing ends.
    screen.history_next_with_registry(&registry);
    assert_eq!(screen.composer().text(), "wip");
    assert!(screen.history_position().is_none());
}

/// An empty turn's notice cements like any other block, above whatever
/// partial stream preceded it: it is the only record the turn leaves, so
/// it must survive in scrollback, not live only in the live region.
#[test]
fn on_notice_cements_above_the_partial_stream_and_clears_busy() {
    let mut screen = Screen::new();
    screen.on_reasoning_chunk("thinking…".to_string());
    screen.on_notice("no reply".to_string());

    assert!(!screen.turn().is_busy());
    assert_eq!(screen.transcript().live(), &LiveContent::Empty);
    assert_eq!(screen.transcript().cemented().len(), 2);
    assert_eq!(
        screen.transcript().cemented()[0].content,
        LiveContent::Reasoning("thinking…".into())
    );
    assert_eq!(
        screen.transcript().cemented()[1].content,
        LiveContent::Notice("no reply".to_string())
    );
}

/// A notice ends the turn, so it must leave no tool rendering as running.
/// A notice can close a turn that dispatched tools — a model that ran tools and
/// then answered with reasoning alone — and a call aborted without a result then
/// spins forever under a finished turn.
#[test]
fn on_notice_clears_a_tool_left_running() {
    let mut screen = Screen::new();
    screen.on_tool_started("t-1".to_string(), "bash".to_string(), "ls".to_string());
    screen.on_notice("no reply".to_string());

    assert!(!screen.turn().is_busy());
    assert!(screen.transcript().running().is_empty());
    assert!(screen.pending_approval().is_none());
    assert_eq!(
        screen
            .transcript()
            .cemented()
            .last()
            .map(|item| &item.content),
        Some(&LiveContent::Notice("no reply".to_string()))
    );
}

/// Every rail row a screen holds, cemented and live, as `(id, resolved)`.
/// Duplication is a property of the whole screen, not of one region, so
/// the assertions below count across both.
#[cfg(test)]
fn rail_rows(screen: &Screen) -> Vec<(String, bool)> {
    screen.transcript().rail_rows()
}

#[cfg(test)]
fn assert_one_row_per_call(screen: &Screen, ids: &[&str]) {
    let rows = rail_rows(screen);
    for id in ids {
        let seen: Vec<&(String, bool)> = rows.iter().filter(|(row, _)| row == id).collect();
        assert_eq!(
            seen.len(),
            1,
            "{id} should occupy exactly one rail row, got {seen:?} (all rows: {rows:?})"
        );
        assert!(seen[0].1, "{id} should be resolved, not frozen at `•`");
    }
}

/// Escape must not cement the in-flight rail before swapping in the cancelling
/// spinner. Cemented rows are never revised, so each arriving result is
/// re-pushed into a fresh rail and the same call renders twice — once as `•`,
/// once as `✓`.
#[test]
fn cancelling_mid_flight_does_not_duplicate_the_rail() {
    let mut screen = Screen::new();
    screen.set_activity_detail(ActivityDetail::Compact);
    screen.on_tool_started("t-1".to_string(), "read_file".to_string(), "{}".to_string());
    screen.on_tool_started("t-2".to_string(), "read_file".to_string(), "{}".to_string());

    screen.begin_cancel();
    screen.on_tool_result(
        "t-1",
        "read_file".to_string(),
        "ok".to_string(),
        ToolStatus::Ok,
    );
    screen.on_tool_result(
        "t-2",
        "read_file".to_string(),
        "ok".to_string(),
        ToolStatus::Ok,
    );

    assert_one_row_per_call(&screen, &["t-1", "t-2"]);
}

/// The live-overflow cement fires whenever the rail outgrows the viewport, and
/// on a short terminal it fires repeatedly within one turn. A firing that cements
/// the unresolved rail and re-arms the re-push costs one copy of the call each
/// time it happens.
#[test]
fn repeated_overflow_cement_does_not_triplicate_the_rail() {
    let mut screen = Screen::new();
    screen.set_activity_detail(ActivityDetail::Compact);
    screen.on_tool_started("t-1".to_string(), "read_file".to_string(), "{}".to_string());

    // Two overflow transitions while the call is still in flight.
    screen.cement_live_prefix();
    screen.cement_live_prefix();
    screen.on_tool_result(
        "t-1",
        "read_file".to_string(),
        "ok".to_string(),
        ToolStatus::Ok,
    );

    assert_one_row_per_call(&screen, &["t-1"]);
}

/// An approval arriving mid-stream overwrote the live region outright,
/// dropping a partial answer that had never reached scrollback.
#[test]
fn an_approval_cements_the_partial_answer_it_interrupts() {
    let mut screen = Screen::new();
    screen.on_text_chunk("partial answer".to_string());
    screen.on_event(AgentEvent::ApprovalRequested {
        issuing_message_id: pluto_engine::history::MessageId::from(1),
        request_id: "r-1".to_string(),
        calls: Vec::new(),
    });

    assert!(
        screen
            .transcript()
            .cemented()
            .iter()
            .any(|item| item.content == LiveContent::Markdown("partial answer".to_string())),
        "the interrupted answer should be cemented, not dropped: {:?}",
        screen.transcript().cemented()
    );
}

/// Cement is appended to scrollback and never revised, so the overflow
/// transition may only cut streamed markdown where both halves still render
/// as they did. Regression: cutting at the byte the stream happened to
/// reach severed words mid-token and split tables and lists, which the
/// markdown renderer then re-rendered with duplicated headers and restarted
/// numbering.
#[test]
fn markdown_only_cements_at_a_paragraph_boundary() {
    // The cut lands where the following content begins, so each side is a
    // whole document; `find` states that rather than a hand-counted offset.
    let at = |text: &str, resumes: &str| {
        assert_eq!(
            paragraph_boundary(text),
            Some(text.find(resumes).unwrap()),
            "{text:?} should cut where {resumes:?} begins"
        );
    };
    // A blank line between two paragraphs is a boundary.
    at("one\n\ntwo\n", "two");
    // The last such boundary wins, keeping the live tail short.
    at("a\n\nb\n\nc\n", "c\n");
    // Nothing safe to cut: no blank line at all, or only a trailing one
    // whose following content the stream has not produced yet.
    assert_eq!(paragraph_boundary("still streaming"), None);
    assert_eq!(paragraph_boundary("done\n\n"), None);

    // A blank line inside a fence is code, not a boundary.
    assert_eq!(
        paragraph_boundary("```rust\nlet a = 1;\n\nlet b = 2;\n"),
        None
    );
    // Once the fence closes, the blank line after it is a boundary.
    at("```rust\nlet a = 1;\n\nlet b = 2;\n```\n\nafter\n", "after");

    // A table has no interior blank line, so it is never cut apart.
    let table = "| a | b |\n|---|---|\n| 1 | 2 |\n";
    assert_eq!(paragraph_boundary(table), None);

    // A blank line before a list item may be separating one loose list.
    assert_eq!(paragraph_boundary("intro\n\n1. first\n\n2. second\n"), None);
    assert_eq!(paragraph_boundary("intro\n\n- first\n\n- second\n"), None);
    // A decimal in prose is not a list item.
    at("intro\n\ne.g. a value\n", "e.g.");
}

#[test]
fn overflow_cements_the_settled_prefix_and_keeps_the_rest_live() {
    let mut screen = Screen::new();
    screen.on_text_chunk("settled paragraph\n\n| a | b |\n|---|---|\n| 1 |".to_string());
    screen.cement_live_prefix();

    // The complete paragraph cements; the half-built table stays live.
    match screen.transcript().cemented() {
        [item] => assert_eq!(
            item.content,
            LiveContent::Markdown("settled paragraph\n\n".to_string())
        ),
        other => panic!("expected one cemented block, got {other:?}"),
    }
    assert_eq!(
        screen.transcript().live(),
        &LiveContent::Markdown("| a | b |\n|---|---|\n| 1 |".to_string())
    );

    // With nothing safe to cut, cementing is declined rather than forced —
    // the viewport clips instead of corrupting scrollback.
    let before = screen.transcript().cemented().len();
    screen.cement_live_prefix();
    assert_eq!(screen.transcript().cemented().len(), before);
    assert_eq!(
        screen.transcript().live(),
        &LiveContent::Markdown("| a | b |\n|---|---|\n| 1 |".to_string())
    );
}

/// A resumed transcript must pair each stored tool result back with the
/// call that produced it — they are separate rows, and the name/arguments
/// live only on the assistant message that issued the call.
#[test]
fn restoring_rebuilds_tool_calls_from_their_dispatch() {
    use pluto_engine::history::{Message as StoredMessage, Role};
    use pluto_engine::providers::{ToolCall, ToolCallId};

    let stored = vec![
        StoredMessage {
            role: Role::User,
            content: "find it".into(),
            tool_call_id: None,
            tool_calls: Vec::new(),
            reasoning: None,
            tool_status: None,
        },
        StoredMessage {
            role: Role::Assistant,
            content: "  ".into(),
            tool_call_id: None,
            tool_calls: vec![ToolCall {
                id: ToolCallId::new("c1".into()),
                name: "read_file".into(),
                args: r#"{"absolute_path":"a.rs"}"#.into(),
            }],
            reasoning: None,
            tool_status: None,
        },
        StoredMessage {
            role: Role::Tool,
            content: "file body".into(),
            tool_call_id: Some("c1".into()),
            tool_calls: Vec::new(),
            reasoning: None,
            tool_status: None,
        },
        StoredMessage {
            role: Role::Assistant,
            content: "Here it is.".into(),
            tool_call_id: None,
            tool_calls: Vec::new(),
            reasoning: None,
            tool_status: None,
        },
    ];

    let mut screen = Screen::new();
    screen.restore(&stored, 50);
    let contents: Vec<&LiveContent> = screen
        .transcript()
        .cemented()
        .iter()
        .map(|item| &item.content)
        .collect();

    // The text-free assistant turn contributes no block of its own; its
    // call surfaces as the result.
    assert_eq!(contents.len(), 3);
    assert_eq!(contents[0], &LiveContent::Echo("find it".into()));
    match contents[1] {
        LiveContent::ToolComplete {
            name, args, output, ..
        } => {
            assert_eq!(name, "read_file");
            assert_eq!(args, r#"{"absolute_path":"a.rs"}"#);
            assert_eq!(output, "file body");
        }
        other => panic!("expected a completed tool, got {other:?}"),
    }
    assert_eq!(contents[2], &LiveContent::Markdown("Here it is.".into()));
}

#[test]
fn restoring_shows_cancelled_tools_and_the_interruption_cause() {
    use pluto_engine::history::{HistoryEntry, InterruptionCause, Message, Role};
    use pluto_engine::providers::{ToolCall, ToolCallId};

    let entries = vec![
        HistoryEntry::Message(Message {
            role: Role::Assistant,
            content: "partial answer".into(),
            tool_call_id: None,
            tool_calls: vec![ToolCall {
                id: ToolCallId::new("c1".into()),
                name: "bash".into(),
                args: "sleep 30".into(),
            }],
            reasoning: Some("partial thought".into()),
            tool_status: None,
        }),
        HistoryEntry::ToolCancelled {
            tool_call_id: ToolCallId::new("c1".into()),
            cause: InterruptionCause::UserCancellation,
        },
        HistoryEntry::TurnInterrupted {
            cause: InterruptionCause::UserCancellation,
        },
    ];
    let mut screen = Screen::new();
    screen.restore_entries(&entries, 50);

    assert!(matches!(
        &screen.transcript().cemented()[2].content,
        LiveContent::ToolComplete { name, status: ToolStatus::Cancelled, .. } if name == "bash"
    ));
    assert_eq!(
        screen.transcript().cemented()[3].content,
        LiveContent::Notice("Interrupted by user".into())
    );
}

/// A restored tool row keeps the outcome that was persisted with it. The
/// verbose path used to stamp every row `Ok`, so a resumed session showed a
/// failed call in success coloring — with its error text as the body.
#[test]
fn restoring_keeps_the_stored_outcome_of_each_tool_row() {
    use pluto_engine::history::{HistoryEntry, Message, Role, ToolOutcome};
    use pluto_engine::providers::{ToolCall, ToolCallId};

    let dispatch = |id: &str, name: &str| ToolCall {
        id: ToolCallId::new(id.into()),
        name: name.into(),
        args: String::new().into(),
    };
    let result = |id: &str, content: &str, outcome: ToolOutcome| {
        HistoryEntry::Message(Message {
            role: Role::Tool,
            content: content.into(),
            tool_call_id: Some(id.into()),
            tool_calls: Vec::new(),
            reasoning: None,
            tool_status: Some(outcome),
        })
    };
    let entries = vec![
        HistoryEntry::Message(Message {
            role: Role::Assistant,
            content: String::new(),
            tool_call_id: None,
            tool_calls: vec![
                dispatch("c1", "read_file"),
                dispatch("c2", "bash"),
                dispatch("c3", "bash"),
            ],
            reasoning: None,
            tool_status: None,
        }),
        result("c1", "contents", ToolOutcome::Ok),
        result("c2", "no such file", ToolOutcome::Err),
        result("c3", "aborted", ToolOutcome::Cancelled),
    ];

    let mut screen = Screen::new();
    screen.restore_entries(&entries, 50);

    let statuses: Vec<ToolStatus> = screen
        .transcript()
        .cemented()
        .iter()
        .filter_map(|item| match &item.content {
            LiveContent::ToolComplete { status, .. } => Some(*status),
            _ => None,
        })
        .collect();
    assert_eq!(
        statuses,
        [ToolStatus::Ok, ToolStatus::Err, ToolStatus::Cancelled]
    );
}

/// Only the tail is replayed: the model still receives the whole history,
/// but the terminal must not be buried before the prompt appears.
#[test]
fn restoring_keeps_only_the_newest_blocks() {
    use pluto_engine::history::{Message as StoredMessage, Role};
    let stored: Vec<StoredMessage> = (0..30)
        .map(|index| StoredMessage {
            role: Role::User,
            content: format!("turn{index}"),
            tool_call_id: None,
            tool_calls: Vec::new(),
            reasoning: None,
            tool_status: None,
        })
        .collect();

    let mut screen = Screen::new();
    screen.restore(&stored, 5);
    assert_eq!(screen.transcript().cemented().len(), 5);
    assert_eq!(
        screen.transcript().cemented()[0].content,
        LiveContent::Echo("turn25".into())
    );
    assert_eq!(
        screen.transcript().cemented()[4].content,
        LiveContent::Echo("turn29".into())
    );
}

/// Tool calls run concurrently in the engine, so results arrive interleaved
/// and out of order. Each must cement against the dispatch it belongs to.
/// Regression: a single in-flight slot orphaned the first spinner row forever,
/// cemented the first result under the *second* call's arguments, and
/// dropped the second result without a trace.
#[test]
fn concurrent_tools_pair_each_result_with_its_own_dispatch() {
    let mut screen = Screen::new();
    let started = |id: &str, args: &str| AgentEvent::ToolStarted {
        id: id.to_string(),
        name: "read_file".to_string(),
        args: args.to_string(),
    };
    let finished = |id: &str, output: &str| AgentEvent::ToolResult {
        id: id.to_string(),
        name: "read_file".to_string(),
        output: output.to_string(),
        status: ToolStatus::Ok,
    };

    screen.on_event(started("a", "edit.rs"));
    screen.on_event(started("b", "write.rs"));
    assert_eq!(
        screen.transcript().running().len(),
        2,
        "both calls are in flight"
    );
    assert!(
        screen.transcript().cemented().is_empty(),
        "neither has resolved yet"
    );

    // Resolved in reverse dispatch order, as a slower first call would.
    screen.on_event(finished("b", "WRITE BODY"));
    screen.on_event(finished("a", "EDIT BODY"));

    assert!(
        screen.transcript().running().is_empty(),
        "no dispatch is left dangling"
    );
    let pairs: Vec<(&str, &str)> = screen
        .transcript()
        .cemented()
        .iter()
        .map(|item| match &item.content {
            LiveContent::ToolComplete { args, output, .. } => (args.as_str(), output.as_str()),
            other => panic!("expected a completed tool, got {other:?}"),
        })
        .collect();
    assert_eq!(
        pairs,
        vec![("write.rs", "WRITE BODY"), ("edit.rs", "EDIT BODY")],
        "each result carries its own call's arguments, and none was dropped"
    );
}

/// A result with no matching dispatch keeps its output rather than being
/// silently discarded — losing it is worse than showing it bare.
#[test]
fn an_unmatched_result_is_still_cemented() {
    let mut screen = Screen::new();
    screen.on_event(AgentEvent::ToolResult {
        id: "ghost".to_string(),
        name: "bash".to_string(),
        output: "orphaned output".to_string(),
        status: ToolStatus::Ok,
    });
    match screen.transcript().cemented() {
        [item] => assert!(
            matches!(&item.content, LiveContent::ToolComplete { name, args, output, .. }
                    if name == "bash" && args.is_empty() && output == "orphaned output"),
            "{:?}",
            item.content
        ),
        other => panic!("expected exactly one cemented item, got {other:?}"),
    }
}

#[test]
fn tool_result_cements_result_and_returns_to_thinking() {
    let mut screen = Screen::new();
    screen.on_event(AgentEvent::ToolStarted {
        id: "1".to_string(),
        name: "bash".to_string(),
        args: "ls".to_string(),
    });
    screen.on_event(AgentEvent::ToolResult {
        id: "1".to_string(),
        name: "bash".to_string(),
        output: "file.txt".to_string(),
        status: ToolStatus::Ok,
    });

    assert_eq!(screen.transcript().cemented().len(), 1);
    assert!(matches!(
        screen.transcript().cemented()[0].content,
        LiveContent::ToolComplete { .. }
    ));
    assert_eq!(
        screen.transcript().live(),
        &LiveContent::Spinner {
            label: "Thinking".to_string(),
            detail: None,
        }
    );
}

#[test]
fn palette_state_is_registry_backed() {
    let registry = test_registry();
    let mut screen = Screen::new();
    screen.push_char_with_registry('/', &registry);
    assert_eq!(screen.palette_candidates_with_registry(&registry).len(), 17);
    // Drill in by name: the grouped root selects the first *available*
    // row, which is not the group this test is about.
    for character in "provider".chars() {
        screen.push_char_with_registry(character, &registry);
    }
    assert!(screen.palette_enter_with_registry(&registry));
    assert_eq!(screen.composer().text(), "/provider ");
    assert_eq!(screen.palette_candidates_with_registry(&registry).len(), 1);
    assert!(screen.palette_left_with_registry(&registry));
    assert_eq!(screen.composer().text(), "/");
}

// -----------------------------------------------------------------------
// Tool expansion uses truncation plus append-only expansion. Expansion
// cements a new ToolExpanded item and never mutates
// the truncated ToolComplete original.
// -----------------------------------------------------------------------

/// A tool output exactly one line over the truncation budget.
fn long_tool_output(tag: &str) -> String {
    (0..=MAX_TOOL_BODY_LINES)
        .map(|i| format!("{tag} {i}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn truncated_tool(id: u64, output: &str) -> CementedItem {
    CementedItem::new(
        id,
        LiveContent::ToolComplete {
            name: "bash".to_string(),
            args: "long".to_string(),
            output: output.to_string(),
            status: ToolStatus::Ok,
        },
    )
}

#[test]
fn expand_latest_returns_false_when_nothing_truncated() {
    let mut screen = Screen::new();
    screen
        .transcript_mut()
        .push_cemented_for_test(truncated_tool(1, "short\noutput"));
    screen
        .transcript_mut()
        .push_cemented_for_test(truncated_tool(2, "also short"));
    assert!(!screen.expand_latest());
    assert_eq!(
        screen.transcript().cemented().len(),
        2,
        "no-op must not cement"
    );
}

#[test]
fn expand_latest_cements_the_most_recent_truncated_tool() {
    let mut screen = Screen::new();
    screen
        .transcript_mut()
        .push_cemented_for_test(truncated_tool(1, &long_tool_output("first")));
    screen
        .transcript_mut()
        .push_cemented_for_test(truncated_tool(2, &long_tool_output("second")));
    assert!(screen.expand_latest());
    assert_eq!(screen.transcript().cemented().len(), 3);
    match &screen.transcript().cemented()[2].content {
        LiveContent::ToolExpanded { name, output, .. } => {
            assert_eq!(name, "bash");
            assert_eq!(output, &long_tool_output("second"));
        }
        other => panic!("expected ToolExpanded, got {other:?}"),
    }
}

/// The meter's denominator comes from outside the model, so it defends
/// itself: zero would report every session as full.
#[test]
fn context_limit_ignores_a_zero_window() {
    let mut screen = Screen::new();
    screen.tokens_mut().set_context_limit(128_000);
    assert_eq!(screen.tokens().context_limit(), 128_000);
    screen.tokens_mut().set_context_limit(0);
    assert_eq!(screen.tokens().context_limit(), 128_000);
}

/// ctrl+o reaches thinking too: a reasoning block the 3-row window clips
/// expands to its full text, once, and short thoughts are never offered.
#[test]
fn expand_latest_expands_clipped_reasoning_once() {
    let long = (1..=9)
        .map(|n| format!("thought line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut screen = Screen::new();
    screen
        .transcript_mut()
        .push_cemented_for_test(CementedItem::new(1, LiveContent::Reasoning("brief".into())));
    screen
        .transcript_mut()
        .push_cemented_for_test(CementedItem::new(
            2,
            LiveContent::Reasoning(long.clone().into()),
        ));

    assert!(screen.expand_latest());
    assert_eq!(
        screen.transcript().cemented().last().unwrap().content,
        LiveContent::ReasoningExpanded(long)
    );

    // The short block is not clippable, so there is nothing left to expand.
    assert!(!screen.expand_latest());
    assert_eq!(screen.transcript().cemented().len(), 3);
}

/// One key, one ordering: the newest clipped block wins whether it is a
/// tool or a thought, and repeats walk backwards.
#[test]
fn expand_latest_interleaves_tools_and_reasoning() {
    let long = "reasoning ".repeat(60);
    let mut screen = Screen::new();
    screen
        .transcript_mut()
        .push_cemented_for_test(truncated_tool(1, &long_tool_output("older")));
    screen
        .transcript_mut()
        .push_cemented_for_test(CementedItem::new(
            2,
            LiveContent::Reasoning(long.clone().into()),
        ));

    assert!(screen.expand_latest());
    assert_eq!(
        screen.transcript().cemented().last().unwrap().content,
        LiveContent::ReasoningExpanded(long)
    );

    assert!(screen.expand_latest());
    assert!(matches!(
        &screen.transcript().cemented().last().unwrap().content,
        LiveContent::ToolExpanded { .. }
    ));

    assert!(!screen.expand_latest());
}

#[test]
fn expand_tool_picks_the_nth_truncated_tool() {
    let mut screen = Screen::new();
    screen
        .transcript_mut()
        .push_cemented_for_test(truncated_tool(1, &long_tool_output("first")));
    screen
        .transcript_mut()
        .push_cemented_for_test(truncated_tool(2, "small"));
    screen
        .transcript_mut()
        .push_cemented_for_test(truncated_tool(3, &long_tool_output("third")));

    // n is 1-based in chronological order: #2 skips the small tool.
    assert!(screen.expand_tool(2));
    assert_eq!(screen.transcript().cemented().len(), 4);
    match &screen.transcript().cemented()[3].content {
        LiveContent::ToolExpanded { output, .. } => {
            assert_eq!(output, &long_tool_output("third"));
        }
        other => panic!("expected ToolExpanded, got {other:?}"),
    }

    // n == 0 and out-of-range ordinals are silent no-ops.
    assert!(!screen.expand_tool(0));
    assert!(!screen.expand_tool(9));
    assert_eq!(screen.transcript().cemented().len(), 4);
}

#[test]
fn expansion_uses_normal_cement_ids() {
    let mut screen = Screen::new();
    screen
        .transcript_mut()
        .push_cemented_for_test(truncated_tool(1, &long_tool_output("tag")));
    let base = screen.transcript().next_cement_id();
    assert!(screen.expand_latest());
    assert_eq!(screen.transcript().cemented().last().unwrap().id, base);
    assert_eq!(screen.transcript().next_cement_id(), base + 1);
}

#[test]
fn expand_latest_cycles_to_older_tools_on_repeat() {
    let mut screen = Screen::new();
    screen
        .transcript_mut()
        .push_cemented_for_test(truncated_tool(1, &long_tool_output("first")));
    screen
        .transcript_mut()
        .push_cemented_for_test(truncated_tool(2, &long_tool_output("second")));
    screen
        .transcript_mut()
        .push_cemented_for_test(truncated_tool(3, &long_tool_output("third")));

    // Repeated ctrl+o expands newest → older → oldest, never duplicating.
    assert!(screen.expand_latest());
    assert!(matches!(
        &screen.transcript().cemented()[3].content,
        LiveContent::ToolExpanded { output, .. }
            if output == &long_tool_output("third")
    ));
    assert!(screen.expand_latest());
    assert!(matches!(
        &screen.transcript().cemented()[4].content,
        LiveContent::ToolExpanded { output, .. }
            if output == &long_tool_output("second")
    ));
    assert!(screen.expand_latest());
    assert!(matches!(
        &screen.transcript().cemented()[5].content,
        LiveContent::ToolExpanded { output, .. }
            if output == &long_tool_output("first")
    ));

    // All three expanded: further ctrl+o is a silent no-op.
    assert!(!screen.expand_latest());
    assert_eq!(screen.transcript().cemented().len(), 6);
}

#[test]
fn explicit_expand_is_unconditional_but_records_the_id() {
    let mut screen = Screen::new();
    screen
        .transcript_mut()
        .push_cemented_for_test(truncated_tool(1, &long_tool_output("first")));
    screen
        .transcript_mut()
        .push_cemented_for_test(truncated_tool(2, &long_tool_output("second")));

    // Explicit /expand 1 twice appends twice — explicit is explicit.
    assert!(screen.expand_tool(1));
    assert!(screen.expand_tool(1));
    assert_eq!(screen.transcript().cemented().len(), 4);
    assert!(matches!(
        &screen.transcript().cemented()[2].content,
        LiveContent::ToolExpanded { output, .. }
            if output == &long_tool_output("first")
    ));
    assert!(matches!(
        &screen.transcript().cemented()[3].content,
        LiveContent::ToolExpanded { output, .. }
            if output == &long_tool_output("first")
    ));

    // The recorded ids make ctrl+o pick the never-expanded tool.
    assert!(screen.expand_latest());
    assert!(matches!(
        &screen.transcript().cemented()[4].content,
        LiveContent::ToolExpanded { output, .. }
            if output == &long_tool_output("second")
    ));
    assert!(!screen.expand_latest());
    assert_eq!(screen.transcript().cemented().len(), 5);
}

// --- Tool batch hold/flush/grouping ---

use crate::ui::transcript::{LiveToolRow, ToolGroupMember};
use pluto_engine::agent::ToolBatchCall;

/// Announce a batch of `count` calls to `name` and start every call with
/// identifying args, returning the ids in dispatch order.
fn dispatch_batch(screen: &mut Screen, name: &str, count: usize) -> Vec<String> {
    let ids: Vec<String> = (0..count).map(|index| format!("batch-{index}")).collect();
    screen.on_event(AgentEvent::ToolBatch {
        issuing_message_id: 1.into(),
        calls: ids
            .iter()
            .map(|id| ToolBatchCall {
                id: id.clone(),
                name: name.to_string(),
            })
            .collect(),
    });
    for (index, id) in ids.iter().enumerate() {
        screen.on_event(AgentEvent::ToolStarted {
            id: id.clone(),
            name: name.to_string(),
            args: format!("{{\"path\": \"src/file_{index}.rs\"}}"),
        });
    }
    ids
}

fn resolve(screen: &mut Screen, id: &str, name: &str, status: ToolStatus) {
    screen.on_event(AgentEvent::ToolResult {
        id: id.to_string(),
        name: name.to_string(),
        output: format!("output of {id}"),
        status,
    });
}

/// A lone call keeps the immediate cement path: it has no batch-mates to be
/// railed with, so holding it would cost immediacy for nothing.
#[test]
fn a_single_call_batch_does_not_hold_its_result() {
    let mut screen = Screen::new();
    let ids = dispatch_batch(&mut screen, "read_file", 1);

    resolve(&mut screen, &ids[0], "read_file", ToolStatus::Ok);
    assert!(!screen.transcript().has_held_results());
    assert_eq!(screen.transcript().cemented().len(), 1);
    assert!(matches!(
        screen.transcript().cemented()[0].content,
        LiveContent::ToolComplete { .. }
    ));
    assert_eq!(
        screen.transcript().cemented()[0].rail,
        None,
        "one block needs no rail"
    );
}

/// A pair is below the collapse threshold but still a turn: it is held so
/// both rows can be written under one rail, which is only knowable once the
/// roster has closed.
#[test]
fn a_pair_is_held_and_cements_under_one_rail() {
    let mut screen = Screen::new();
    let ids = dispatch_batch(&mut screen, "read_file", 2);

    resolve(&mut screen, &ids[1], "read_file", ToolStatus::Ok);
    assert!(screen.transcript().has_held_results());
    assert!(
        screen.transcript().cemented().is_empty(),
        "the roster is still open"
    );

    resolve(&mut screen, &ids[0], "read_file", ToolStatus::Ok);
    assert!(!screen.transcript().has_held_results());
    let rails: Vec<Option<Rail>> = screen
        .transcript()
        .cemented()
        .iter()
        .map(|item| item.rail)
        .collect();
    assert_eq!(
        rails,
        vec![Some(Rail::Opening { calls: 2 }), Some(Rail::Closing)]
    );
}

/// Rail positions count *calls*, and a turn that collapsed to one block is
/// already a single visual unit, so it gets no rail at all.
#[test]
fn rail_positions_span_the_blocks_a_turn_cemented() {
    let mut screen = Screen::new();
    let ids = dispatch_batch(&mut screen, "read_file", 3);
    for id in &ids {
        resolve(&mut screen, id, "read_file", ToolStatus::Ok);
    }
    assert_eq!(
        screen.transcript().cemented().len(),
        1,
        "three reads collapse into one"
    );
    assert_eq!(screen.transcript().cemented()[0].rail, None);

    // The same three calls, one of them failed: three blocks, one rail, and
    // the header still counts the three calls that were dispatched.
    let mut screen = Screen::new();
    let ids = dispatch_batch(&mut screen, "read_file", 3);
    resolve(&mut screen, &ids[0], "read_file", ToolStatus::Ok);
    resolve(&mut screen, &ids[1], "read_file", ToolStatus::Err);
    resolve(&mut screen, &ids[2], "read_file", ToolStatus::Ok);
    let rails: Vec<Option<Rail>> = screen
        .transcript()
        .cemented()
        .iter()
        .map(|item| item.rail)
        .collect();
    assert_eq!(
        rails,
        vec![
            Some(Rail::Opening { calls: 3 }),
            Some(Rail::Inside),
            Some(Rail::Closing),
        ]
    );
}

/// Three or more calls to a groupable tool hold their results until the
/// roster completes, then cement as one group — in dispatch order even
/// though they finished out of order.
#[test]
fn groupable_batch_flushes_to_one_group_in_dispatch_order() {
    let mut screen = Screen::new();
    let ids = dispatch_batch(&mut screen, "read_file", 4);

    resolve(&mut screen, &ids[2], "read_file", ToolStatus::Ok);
    resolve(&mut screen, &ids[0], "read_file", ToolStatus::Ok);
    // Held, not cemented: a group cannot be assembled from rows already
    // written to scrollback.
    assert!(screen.transcript().has_held_results());
    assert!(screen.transcript().cemented().is_empty());

    resolve(&mut screen, &ids[3], "read_file", ToolStatus::Ok);
    resolve(&mut screen, &ids[1], "read_file", ToolStatus::Ok);
    assert!(!screen.transcript().has_held_results());
    assert_eq!(screen.transcript().cemented().len(), 1);
    match &screen.transcript().cemented()[0].content {
        LiveContent::ToolGroup { name, members } => {
            assert_eq!(name, "read_file");
            let targets: Vec<&str> = members.iter().map(|member| member.args.as_str()).collect();
            assert_eq!(
                targets,
                [
                    "{\"path\": \"src/file_0.rs\"}",
                    "{\"path\": \"src/file_1.rs\"}",
                    "{\"path\": \"src/file_2.rs\"}",
                    "{\"path\": \"src/file_3.rs\"}",
                ]
            );
        }
        other => panic!("expected ToolGroup, got {other:?}"),
    }
}

/// A failed call breaks the collapse: its batch-mates cement as ordinary
/// rows and the failure keeps its own row — nothing hides behind a group.
#[test]
fn a_failure_in_the_batch_prevents_grouping() {
    let mut screen = Screen::new();
    let ids = dispatch_batch(&mut screen, "read_file", 3);

    resolve(&mut screen, &ids[0], "read_file", ToolStatus::Ok);
    resolve(&mut screen, &ids[1], "read_file", ToolStatus::Err);
    resolve(&mut screen, &ids[2], "read_file", ToolStatus::Ok);

    assert_eq!(screen.transcript().cemented().len(), 3);
    for (index, item) in screen.transcript().cemented().iter().enumerate() {
        match &item.content {
            LiveContent::ToolComplete { name, status, .. } => {
                assert_eq!(name, "read_file");
                let expected = if index == 1 {
                    ToolStatus::Err
                } else {
                    ToolStatus::Ok
                };
                assert_eq!(*status, expected);
            }
            other => panic!("expected ToolComplete, got {other:?}"),
        }
    }
}

/// A mixed batch cements the group where its first member was dispatched;
/// non-groupable calls keep their own rows around it.
#[test]
fn mixed_batch_groups_only_the_groupable_calls() {
    let mut screen = Screen::new();
    let read_ids: Vec<String> = (0..3).map(|index| format!("read-{index}")).collect();
    let bash_id = "bash-0".to_string();
    screen.on_event(AgentEvent::ToolBatch {
        issuing_message_id: 1.into(),
        calls: [
            read_ids
                .iter()
                .map(|id| ToolBatchCall {
                    id: id.clone(),
                    name: "read_file".to_string(),
                })
                .collect::<Vec<_>>(),
            vec![ToolBatchCall {
                id: bash_id.clone(),
                name: "bash".to_string(),
            }],
        ]
        .concat(),
    });
    for (index, id) in read_ids.iter().enumerate() {
        screen.on_event(AgentEvent::ToolStarted {
            id: id.clone(),
            name: "read_file".to_string(),
            args: format!("{{\"path\": \"src/file_{index}.rs\"}}"),
        });
    }
    screen.on_event(AgentEvent::ToolStarted {
        id: bash_id.clone(),
        name: "bash".to_string(),
        args: "cargo test".to_string(),
    });

    resolve(&mut screen, &bash_id, "bash", ToolStatus::Ok);
    for id in &read_ids {
        resolve(&mut screen, id, "read_file", ToolStatus::Ok);
    }

    assert_eq!(screen.transcript().cemented().len(), 2);
    assert!(matches!(
        screen.transcript().cemented()[0].content,
        LiveContent::ToolGroup { .. }
    ));
    match &screen.transcript().cemented()[1].content {
        LiveContent::ToolComplete { name, .. } => assert_eq!(name, "bash"),
        other => panic!("expected ToolComplete, got {other:?}"),
    }
}

/// A held batch keeps one row per call in dispatch order, and each result
/// flips its own row's status while the remaining calls are still running.
#[test]
fn live_rows_update_status_as_batch_results_land() {
    let mut screen = Screen::new();
    let ids = dispatch_batch(&mut screen, "read_file", 5);

    let initial = screen.transcript().live_tool_rows();
    assert_eq!(initial.len(), 5);
    assert!(initial.iter().all(|row| row.status.is_none()));

    resolve(&mut screen, &ids[3], "read_file", ToolStatus::Ok);
    resolve(&mut screen, &ids[0], "read_file", ToolStatus::Err);

    let rows = screen.transcript().live_tool_rows();
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[0].args, r#"{"path": "src/file_0.rs"}"#);
    assert_eq!(rows[0].status, Some(ToolStatus::Err));
    assert_eq!(rows[1].status, None);
    assert_eq!(rows[3].status, Some(ToolStatus::Ok));
    assert_eq!(rows[4].status, None);
}

#[test]
fn live_rows_hold_one_row_per_call() {
    let mut screen = Screen::new();
    dispatch_batch(&mut screen, "read_file", 2);

    let rows = screen.transcript().live_tool_rows();
    assert_eq!(
        rows,
        vec![
            LiveToolRow {
                name: "read_file".to_string(),
                args: r#"{"path": "src/file_0.rs"}"#.to_string(),
                status: None,
            },
            LiveToolRow {
                name: "read_file".to_string(),
                args: r#"{"path": "src/file_1.rs"}"#.to_string(),
                status: None,
            },
        ]
    );
}

#[test]
fn verbose_to_compact_switch_keeps_held_batch_results() {
    let mut screen = Screen::new();
    screen.set_activity_detail(ActivityDetail::Verbose);
    let ids = dispatch_batch(&mut screen, "read_file", 3);
    resolve(&mut screen, &ids[0], "read_file", ToolStatus::Ok);
    resolve(&mut screen, &ids[1], "read_file", ToolStatus::Ok);
    assert!(screen.transcript().has_held_results());

    assert!(screen.set_activity_detail(ActivityDetail::Compact));
    assert!(!screen.transcript().has_held_results());

    resolve(&mut screen, &ids[2], "read_file", ToolStatus::Ok);
    screen.on_event(AgentEvent::PromptTurnComplete {
        response: String::new(),
    });

    let receipts: Vec<&ActivityState> = screen
        .transcript()
        .cemented()
        .iter()
        .filter_map(|item| match &item.content {
            LiveContent::ActivityReceipt(activity) => Some(activity),
            _ => None,
        })
        .collect();
    assert_eq!(
        receipts.len(),
        1,
        "expected one compact receipt: {receipts:?}"
    );
    let calls = &receipts[0].calls;
    assert_eq!(calls.len(), 3);
    for (index, call) in calls.iter().enumerate() {
        assert_eq!(call.id, ids[index]);
        assert_eq!(call.status, Some(ToolStatus::Ok));
        assert_eq!(call.output, format!("output of {}", ids[index]));
    }
    assert!(screen.transcript().running().is_empty());
}

#[test]
fn compact_to_verbose_switch_does_not_freeze_or_duplicate_unresolved_calls() {
    let mut screen = Screen::new();
    screen.set_activity_detail(ActivityDetail::Compact);
    let ids = dispatch_batch(&mut screen, "read_file", 2);
    resolve(&mut screen, &ids[0], "read_file", ToolStatus::Ok);

    assert!(screen.set_activity_detail(ActivityDetail::Verbose));

    let receipts: Vec<&ActivityState> = screen
        .transcript()
        .cemented()
        .iter()
        .filter_map(|item| match &item.content {
            LiveContent::ActivityReceipt(activity) => Some(activity),
            _ => None,
        })
        .collect();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].calls.len(), 1);
    assert_eq!(receipts[0].calls[0].id, ids[0]);
    assert_eq!(receipts[0].calls[0].status, Some(ToolStatus::Ok));
    assert_eq!(screen.transcript().running().len(), 1);
    assert_eq!(screen.transcript().live_tool_rows().len(), 1);

    resolve(&mut screen, &ids[1], "read_file", ToolStatus::Ok);

    let completed: Vec<(&str, &str)> = screen
        .transcript()
        .cemented()
        .iter()
        .filter_map(|item| match &item.content {
            LiveContent::ToolComplete { args, output, .. } => {
                Some((args.as_str(), output.as_str()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        completed,
        vec![(r#"{"path": "src/file_1.rs"}"#, "output of batch-1")]
    );
    assert!(screen.transcript().live_tool_rows().is_empty());
    assert!(screen.transcript().running().is_empty());
}

#[test]
fn verbose_live_rows_hide_update_plan() {
    use pluto_tui::render::Region;
    use pluto_tui::theme::Theme;

    let live_rows = |screen: &Screen| -> Vec<String> {
        crate::ui::view::layout(screen, 100, 30, &Theme::dark())
            .lines
            .iter()
            .filter(|line| line.region == Region::Live)
            .map(|line| line.plain_text())
            .collect()
    };

    let mut lone = Screen::new();
    lone.set_activity_detail(ActivityDetail::Verbose);
    lone.on_event(AgentEvent::ToolStarted {
        id: "plan-solo".to_string(),
        name: "update_plan".to_string(),
        args: "{}".to_string(),
    });
    assert!(lone.transcript().live_tool_rows().is_empty());
    assert!(live_rows(&lone).iter().all(|row| !row.starts_with("╭─")));

    let mut screen = Screen::new();
    screen.set_activity_detail(ActivityDetail::Verbose);
    screen.on_event(AgentEvent::ToolBatch {
        issuing_message_id: 12.into(),
        calls: vec![
            ToolBatchCall {
                id: "plan-batch".to_string(),
                name: "update_plan".to_string(),
            },
            ToolBatchCall {
                id: "read-batch".to_string(),
                name: "read_file".to_string(),
            },
        ],
    });
    for (id, name, args) in [
        ("plan-batch", "update_plan", "{}"),
        ("read-batch", "read_file", "src/lib.rs"),
    ] {
        screen.on_event(AgentEvent::ToolStarted {
            id: id.to_string(),
            name: name.to_string(),
            args: args.to_string(),
        });
    }
    resolve(&mut screen, "plan-batch", "update_plan", ToolStatus::Ok);

    assert_eq!(screen.transcript().live_tool_rows().len(), 1);
    let live = live_rows(&screen);
    assert_eq!(
        live.first().map(String::as_str),
        Some("╭─ 1 call"),
        "{live:?}"
    );
    assert!(
        live.iter().all(|row| !row.contains("Updated plan")),
        "held Ok update_plan leaked into the live rail: {live:?}"
    );

    resolve(&mut screen, "read-batch", "read_file", ToolStatus::Ok);
    assert!(screen.transcript().live_tool_rows().is_empty());
    assert!(
        live_rows(&screen)
            .iter()
            .all(|row| !row.contains("Updated plan"))
    );
}

/// A turn that ends with the roster incomplete must still cement the held
/// results — completed work is never dropped.
#[test]
fn turn_complete_with_an_open_roster_cements_held_results() {
    let mut screen = Screen::new();
    let ids = dispatch_batch(&mut screen, "read_file", 4);

    resolve(&mut screen, &ids[0], "read_file", ToolStatus::Ok);
    resolve(&mut screen, &ids[1], "read_file", ToolStatus::Ok);
    screen.on_event(AgentEvent::PromptTurnComplete {
        response: String::new(),
    });

    assert!(!screen.transcript().has_held_results());
    // The roster never closed, so the held results cement individually —
    // a partial batch cannot form a truthful group.
    assert_eq!(screen.transcript().cemented().len(), 2);
    assert!(
        screen
            .transcript()
            .cemented()
            .iter()
            .all(|item| matches!(item.content, LiveContent::ToolComplete { .. }))
    );
}

/// Cancel flushes held results the same way and records why the turn ended.
#[test]
fn cancel_cements_held_results() {
    let mut screen = Screen::new();
    let ids = dispatch_batch(&mut screen, "read_file", 3);

    resolve(&mut screen, &ids[0], "read_file", ToolStatus::Ok);
    screen.cancel();

    assert!(!screen.transcript().has_held_results());
    assert_eq!(screen.transcript().cemented().len(), 2);
    assert!(matches!(
        screen.transcript().cemented()[0].content,
        LiveContent::ToolComplete { .. }
    ));
    assert_eq!(
        screen.transcript().cemented()[1].content,
        LiveContent::Notice("Interrupted by user".to_string())
    );
}

/// Expanding a group cements a `ToolGroupExpanded` holding every member's
/// full output, and the group participates in ordinal selection.
#[test]
fn expand_latest_expands_a_group() {
    let mut screen = Screen::new();
    let ids = dispatch_batch(&mut screen, "read_file", 3);
    for id in &ids {
        resolve(&mut screen, id, "read_file", ToolStatus::Ok);
    }
    assert_eq!(screen.transcript().cemented().len(), 1);

    assert!(screen.expand_tool(1));
    assert_eq!(screen.transcript().cemented().len(), 2);
    match &screen.transcript().cemented()[1].content {
        LiveContent::ToolGroupExpanded { name, members } => {
            assert_eq!(name, "read_file");
            assert_eq!(members.len(), 3);
            assert_eq!(
                members[0],
                ToolGroupMember {
                    args: "{\"path\": \"src/file_0.rs\"}".to_string(),
                    output: "output of batch-0".to_string(),
                }
            );
        }
        other => panic!("expected ToolGroupExpanded, got {other:?}"),
    }

    // The group is recorded as expanded; nothing else is clipped.
    assert!(!screen.expand_latest());
}

#[test]
fn compact_activity_spans_sequential_calls_and_cements_at_prose() {
    let mut screen = Screen::new();
    screen.set_activity_detail(ActivityDetail::Compact);
    screen.on_reasoning_chunk("private thought".into());
    screen.on_tool_started("read".into(), "read_file".into(), "a.rs".into());
    screen.on_tool_result(
        "read",
        "read_file".into(),
        "contents".into(),
        ToolStatus::Ok,
    );
    screen.on_tool_started("shell".into(), "bash".into(), "cargo test".into());
    screen.on_tool_result("shell", "bash".into(), "passed".into(), ToolStatus::Ok);

    assert!(matches!(
        screen.transcript().live(),
        LiveContent::Activity(_)
    ));
    assert_eq!(screen.transcript().cemented().len(), 1);
    assert!(matches!(
        screen.transcript().cemented()[0].content,
        LiveContent::ThoughtReceipt { .. }
    ));

    screen.on_text_chunk("The answer is ready.".into());
    assert!(matches!(
        screen.transcript().cemented()[1].content,
        LiveContent::ActivityReceipt(_)
    ));
    assert!(matches!(
        screen.transcript().live(),
        LiveContent::Markdown(_)
    ));
    screen.on_text_chunk(" More detail follows.".into());
    assert!(matches!(
        &screen.transcript().live(),
        LiveContent::Markdown(text) if text == "The answer is ready. More detail follows."
    ));
    assert_eq!(screen.transcript().cemented().len(), 2);
    assert!(screen.expand_latest());
    assert!(matches!(
        screen.transcript().cemented()[2].content,
        LiveContent::ActivityExpanded(_)
    ));
}

/// The turn-end path carries a thought to the same receipt the answer and
/// tool paths do. It used to cement the live activity instead, which renders
/// the thought's first sentence as a visible rail headline — the text this
/// test is named for keeping hidden.
#[test]
fn compact_activity_keeps_full_reasoning_until_expansion() {
    let mut screen = Screen::new();
    screen.set_activity_detail(ActivityDetail::Compact);
    screen.on_reasoning_chunk("do not show this automatically".into());
    assert!(matches!(
        screen.transcript().live(),
        LiveContent::Activity(_)
    ));
    screen.on_prompt_turn_complete();
    assert!(
        matches!(
            &screen.transcript().cemented()[0].content,
            LiveContent::ThoughtReceipt { thought, .. }
                if thought == "do not show this automatically"
        ),
        "a reasoning-only turn did not settle into its thought receipt: {:?}",
        screen.transcript().cemented()[0].content
    );
    assert!(screen.expand_latest());
    assert!(matches!(
        &screen.transcript().cemented()[1].content,
        LiveContent::ReasoningExpanded(text) if text == "do not show this automatically"
    ));
}

fn plan_output(content: &str, status: &str) -> String {
    serde_json::json!({
        "items": [{"content": content, "status": status}],
        "done": usize::from(status == "done"),
        "total": 1
    })
    .to_string()
}

#[test]
fn successful_plan_result_settles_hidden_call_and_updates_panel() {
    let mut screen = Screen::new();
    screen.on_tool_started("plan".into(), "update_plan".into(), "{}".into());
    screen.on_tool_result(
        "plan",
        "update_plan".into(),
        plan_output("implement", "in_progress"),
        ToolStatus::Ok,
    );

    assert_eq!(screen.transcript().live_tool_count(), 0);
    assert_eq!(
        screen.task_list().unwrap().report().items[0].content,
        "implement"
    );
    screen.on_prompt_turn_complete();
    assert!(screen.transcript().cemented().is_empty());
    assert!(screen.task_list().unwrap().is_live());
}

#[test]
fn failed_plan_update_preserves_previous_revision_and_remains_visible() {
    let mut screen = Screen::new();
    screen.on_tool_started("first".into(), "update_plan".into(), "{}".into());
    screen.on_tool_result(
        "first",
        "update_plan".into(),
        plan_output("original", "in_progress"),
        ToolStatus::Ok,
    );
    screen.on_tool_started("failed".into(), "update_plan".into(), "{}".into());
    screen.on_tool_result(
        "failed",
        "update_plan".into(),
        "invalid status".into(),
        ToolStatus::Err,
    );

    assert_eq!(
        screen.task_list().unwrap().report().items[0].content,
        "original"
    );
    assert!(screen.transcript().cemented().iter().any(|item| matches!(
        &item.content,
        LiveContent::ToolComplete { name, status: ToolStatus::Err, .. }
            if name == "update_plan"
    )));
}

#[test]
fn completed_plan_cements_once_and_goes_dark() {
    let mut screen = Screen::new();
    screen.on_tool_started("plan".into(), "update_plan".into(), "{}".into());
    screen.on_tool_result(
        "plan",
        "update_plan".into(),
        plan_output("finish", "done"),
        ToolStatus::Ok,
    );

    assert!(!screen.task_list().unwrap().is_live());
    assert_eq!(screen.transcript().cemented().len(), 1);
    screen.cement_task_list_on_exit();
    assert_eq!(screen.transcript().cemented().len(), 1);
}

#[test]
fn steer_changes_plan_only_after_the_following_successful_update() {
    let mut screen = Screen::new();
    screen.on_tool_started("first".into(), "update_plan".into(), "{}".into());
    screen.on_tool_result(
        "first",
        "update_plan".into(),
        plan_output("original", "in_progress"),
        ToolStatus::Ok,
    );
    screen.set_input("change direction");
    let steer = screen.submit_steer().expect("busy turn accepts steer");

    screen.on_event(AgentEvent::SteerQueued {
        id: steer.id.clone(),
    });
    assert_eq!(
        screen.task_list().unwrap().report().items[0].content,
        "original"
    );
    screen.on_event(AgentEvent::SteerApplied { id: steer.id });
    assert_eq!(
        screen.task_list().unwrap().report().items[0].content,
        "original"
    );

    screen.on_tool_started("second".into(), "update_plan".into(), "{}".into());
    screen.on_tool_result(
        "second",
        "update_plan".into(),
        plan_output("revised", "in_progress"),
        ToolStatus::Ok,
    );
    assert_eq!(
        screen.task_list().unwrap().report().items[0].content,
        "revised"
    );
    assert!(screen.transcript().cemented().iter().all(|item| !matches!(
        &item.content,
        LiveContent::ToolComplete { name, .. } if name == "update_plan"
    )));
}

/// Hidden from dispatch, not shown and then withdrawn. A row that appears
/// for the fraction of a second the call takes and then vanishes is the
/// flicker this design exists to avoid.
#[test]
fn a_pending_plan_call_is_hidden_before_its_result_arrives() {
    let mut screen = Screen::new();
    screen.set_activity_detail(ActivityDetail::Compact);
    screen.on_tool_started("plan".into(), "update_plan".into(), "{}".into());

    let LiveContent::Activity(activity) = screen.transcript().live() else {
        panic!("expected a live activity rail");
    };
    assert_eq!(activity.calls.len(), 1, "the call is tracked");
    assert!(
        !activity.calls[0].is_rail_visible(),
        "a pending plan call must not render a row"
    );
    assert!(
        !activity.has_content(),
        "a rail holding only hidden calls has nothing to show"
    );
}

/// An empty list retires the revision that preceded it: the plan is gone,
/// so the panel goes dark, and the transcript keeps the last state it held.
#[test]
fn clearing_the_plan_cements_the_previous_revision_exactly_once() {
    let mut screen = Screen::new();
    screen.on_tool_started("first".into(), "update_plan".into(), "{}".into());
    screen.on_tool_result(
        "first",
        "update_plan".into(),
        plan_output("outstanding", "in_progress"),
        ToolStatus::Ok,
    );
    assert!(screen.transcript().cemented().is_empty());

    screen.on_tool_started("clear".into(), "update_plan".into(), "{}".into());
    screen.on_tool_result(
        "clear",
        "update_plan".into(),
        serde_json::json!({"items": [], "done": 0, "total": 0}).to_string(),
        ToolStatus::Ok,
    );

    assert!(screen.task_list().is_none(), "the panel goes dark");
    let cemented: Vec<_> = screen
            .transcript()
            .cemented()
            .iter()
            .filter(|item| {
                matches!(&item.content, LiveContent::ToolComplete { name, .. } if name == "update_plan")
            })
            .collect();
    assert_eq!(cemented.len(), 1, "exactly one revision was retired");
    match &cemented[0].content {
        LiveContent::ToolComplete { output, .. } => {
            assert!(output.contains("outstanding"), "{output}");
        }
        other => panic!("expected a cemented plan, got {other:?}"),
    }

    // A second exit has nothing left to retire.
    screen.cement_task_list_on_exit();
    assert_eq!(
        screen
            .transcript()
            .cemented()
            .iter()
            .filter(|item| matches!(
                &item.content,
                LiveContent::ToolComplete { name, .. } if name == "update_plan"
            ))
            .count(),
        1
    );
}

/// `apply_steer` calls `settle_and_cement`, so it is a cement point the
/// calls themselves did not trigger — the likeliest place for an empty
/// `╭─ ╰─` frame to slip through when every call in the turn was hidden.
#[test]
fn a_steer_after_a_hidden_only_turn_cements_its_echo_and_no_empty_frame() {
    let mut screen = Screen::new();
    screen.set_activity_detail(ActivityDetail::Compact);
    screen.set_input("start");
    screen.submit_input();
    screen.on_tool_started("plan".into(), "update_plan".into(), "{}".into());
    screen.on_tool_result(
        "plan",
        "update_plan".into(),
        plan_output("still going", "in_progress"),
        ToolStatus::Ok,
    );

    screen.set_input("change direction");
    let steer = screen.submit_steer().expect("busy turn accepts steer");
    screen.on_event(AgentEvent::SteerApplied { id: steer.id });

    let echoes = screen
        .transcript()
        .cemented()
        .iter()
        .filter(
            |item| matches!(&item.content, LiveContent::Echo(text) if text == "change direction"),
        )
        .count();
    assert_eq!(echoes, 1, "the steer's echo is cemented");
    assert!(
        screen.transcript().cemented().iter().all(|item| !matches!(
            &item.content,
            LiveContent::ActivityReceipt(_) | LiveContent::Activity(_)
        )),
        "a turn of hidden-only calls cements no receipt: {:?}",
        screen.transcript().cemented()
    );
    assert!(
        screen
            .task_list()
            .is_some_and(crate::ui::task_list::TaskListState::is_live),
        "the panel is untouched by the steer"
    );
}

#[test]
fn verbose_batch_settles_hidden_plan_without_cementing_it() {
    let mut screen = Screen::new();
    screen.on_event(AgentEvent::ToolBatch {
        issuing_message_id: 1.into(),
        calls: vec![
            pluto_engine::agent::ToolBatchCall {
                id: "plan".into(),
                name: "update_plan".into(),
            },
            pluto_engine::agent::ToolBatchCall {
                id: "read".into(),
                name: "read_file".into(),
            },
        ],
    });
    screen.on_tool_started("plan".into(), "update_plan".into(), "{}".into());
    screen.on_tool_started("read".into(), "read_file".into(), "file.rs".into());
    screen.on_tool_result(
        "plan",
        "update_plan".into(),
        plan_output("continue", "in_progress"),
        ToolStatus::Ok,
    );
    screen.on_tool_result(
        "read",
        "read_file".into(),
        "contents".into(),
        ToolStatus::Ok,
    );

    assert_eq!(screen.transcript().live_tool_count(), 0);
    assert!(screen.transcript().cemented().iter().all(|item| !matches!(
        &item.content,
        LiveContent::ToolComplete { name, .. } if name == "update_plan"
    )));
    assert!(screen.transcript().cemented().iter().any(|item| matches!(
        &item.content,
        LiveContent::ToolComplete { name, .. } if name == "read_file"
    )));
}

#[test]
fn session_bootstrap_selects_varied_tips_and_reflow_keeps_the_choice() {
    use crate::ui::tips::Tip;
    use pluto_tui::theme::Theme;

    let mut seen = Vec::new();
    for index in 0..64 {
        let id = format!("00000000-0000-4000-8000-{index:012x}");
        let mut screen = Screen::new();
        screen.start_session(id.clone());
        let LiveContent::SessionHeader(meta) = &screen.transcript().cemented()[0].content else {
            panic!("bootstrap did not emit a header");
        };
        let tip = meta.tip;
        if !seen.contains(&tip) {
            seen.push(tip);
        }
        for width in [120, 40, 80, 120] {
            let frame = crate::ui::view::layout(&screen, width, 24, &Theme::dark());
            let rendered = frame
                .lines
                .iter()
                .map(|line| line.plain_text())
                .collect::<Vec<_>>()
                .join("\n");
            // Tip text may wrap beside the box-drawing wordmark. Compare its
            // letters across those row boundaries; goldens cover punctuation.
            let letters: String = rendered.chars().filter(|ch| ch.is_alphanumeric()).collect();
            let expected: String = tip
                .text()
                .chars()
                .filter(|ch| ch.is_alphanumeric())
                .collect();
            assert!(
                rendered.contains("✨ Tip:") && letters.contains(&expected),
                "selected tip lost at width {width}: {rendered}"
            );
        }
        screen.start_session("a second bootstrap must not replace the header");
        assert_eq!(screen.transcript().cemented().len(), 1);
        let mut resumed = Screen::new();
        resumed.start_session(id);
        assert_eq!(
            screen.transcript().cemented()[0].content,
            resumed.transcript().cemented()[0].content
        );
    }
    for tip in [Tip::Commands, Tip::Models, Tip::Themes, Tip::Resume] {
        assert!(seen.contains(&tip), "bootstrap never selected {tip:?}");
    }
}
