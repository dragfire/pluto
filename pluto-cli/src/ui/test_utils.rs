//! Test-only helpers for the renderer tests. Everything here is
//! `#[cfg(test)]`, so it never ships.

use pluto_engine::agent::{
    AgentEvent, ApprovalCall, BudgetKind, BudgetUsage, SubagentOccupancySnapshot, ToolBatchCall,
    ToolStatus,
};
use pluto_engine::history::{MessageId, ToolCallOccurrence};
use pluto_engine::identity::SubagentId;
use pluto_engine::providers::ToolCallId;
use pluto_engine::tools::subagent::{
    DelegateMode, SubagentEvent, SubagentSnapshot, SubagentStatus,
};
use proptest::prelude::*;

use crate::ui::screen::Screen;
use crate::ui::screen::test_api::ScreenTestExt;

/// Whitespace + wide-char-copy normalization. Rows are space-padded and
/// wrapping inserts whitespace; keep wide chars' content so duplicates are not
/// masked.
pub fn norm(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Two calls of MCP tools: one with more arguments than most panes hold, one
/// with a name that needs many rows in a narrow one.
pub fn mcp_approval_calls() -> [ApprovalCall; 2] {
    let queries = serde_json::json!({ "queries": vec!["a longer line of text"; 60] });
    let call = |id: &str, arguments: String, tool: &str| {
        let server = "docs".parse().expect("the name of a server");
        ApprovalCall::for_mcp_tool(id, "mcp__docs__x", arguments, server, tool)
    };
    [
        call("mcp-long", queries.to_string(), "search"),
        call("mcp-short", "{}".to_string(), &"\u{202e}name ".repeat(20)),
    ]
}

/// A root turn with one working child that emitted `progress_items` notices,
/// selected and open in the full session view. More than 96 items makes the
/// child drop its oldest history.
pub fn screen_with_child_session(
    ui_layout: crate::ui::screen::statusline::UiLayout,
    progress_items: usize,
) -> Screen {
    let mut screen = Screen::new();
    screen.start_session("root");
    screen.set_layout(ui_layout);
    screen.set_model("provider/model".into());
    screen.set_input("delegate the review");
    assert!(screen.submit_input().is_some());
    let id = SubagentId::try_from(format!("sa_{:032x}", 41)).expect("canonical fixture id");
    screen.on_subagent_event(
        id.clone(),
        1,
        SubagentEvent::Spawned {
            snapshot: SubagentSnapshot {
                id: id.clone(),
                ordinal: 1,
                agent: "review".to_string(),
                title: "Review the change".to_string(),
                mode: DelegateMode::Spawn,
                status: SubagentStatus::Working,
            },
            occurrence: ToolCallOccurrence {
                parent_session_id: "root".to_string(),
                issuing_message_id: MessageId::from(5),
                call_id: ToolCallId::from("child-view-call"),
            },
            model: "test/model".to_string(),
            child_session_id: "child-view-session".to_string(),
        },
    );
    for item in 0..progress_items {
        screen.on_subagent_event(
            id.clone(),
            1,
            SubagentEvent::Inner(Box::new(AgentEvent::Progress(format!("child step {item}")))),
        );
    }
    screen.cycle_subagent_selection(true);
    assert!(screen.open_child_session().is_some());
    screen
}

/// A random mutation applied to the screen by the repaint sweep.
#[derive(Debug, Clone)]
pub enum Step {
    Push(char),
    Pop,
    Submit,
    Text(String),
    Reason(String),
    FoldReasoning,
    ToolOk,
    ToolErr,
    /// Dispatch a call and leave it in flight. Separating dispatch from
    /// resolution is what lets other steps land while a call is unresolved —
    /// `ToolOk`/`ToolErr` settle immediately, so under them no rail is ever
    /// cemented mid-flight and the duplication class is unreachable.
    ToolStart(u8),
    /// Resolve a call dispatched earlier, possibly many steps later.
    ToolSettle(u8, bool),
    PlanUpdate(u8),
    /// Escape against a still-running turn.
    Cancel,
    PromptTurnCancelled,
    PromptTurnComplete,
    ChildrenWaitStarted,
    ChildrenWaitEnded,
    Usage(u64, u64),
    Error(String),
    /// A terminal budget stop. Distinct from `Error`: it clears the turn the
    /// way a normal completion does, and under `terminal-blocks` it cements a
    /// multi-row block — the shape the append-only and watermark properties
    /// exist to guard.
    BudgetExhausted,
    /// A mid-turn diagnostic. Distinct from every terminal step: it cements a
    /// block while the turn stays live, so the live region has to survive it.
    Progress,
    Tick,
    /// Expand the most recent truncated tool output.
    Expand,
    /// Spawn one bounded child transcript and open its inspection attachment.
    ExpandChild,
    /// Settle one `delegate` call, awaited when `true`.
    ///
    /// Distinct from `ToolOk`, which is always `bash`: a subagent row builds
    /// its target from *both* payloads and cuts a title by display column, so
    /// it is the one row shape whose width accounting is its own. The awaited
    /// form also carries a body the row did not get from its output lines.
    Delegate(bool),
    /// Cement one collection report with a long, wide child summary.
    SubagentReport,
    /// A `subagent_send`, whose row names its child from neither payload: the
    /// ordinal and agent are joined from child records.
    ///
    /// In the sweep because the join changes the row's *width* — `#1 审查
    /// review` against `sa_00000000…` — and which of the two a row gets
    /// depends on whether a child has been spawned yet. Drawn independently of
    /// `ExpandChild` so both forms are in the search space.
    Steer,
    /// Update the cached runtime occupancy shown in the status line.
    SubagentOccupancy {
        operation_owned: usize,
    },
    /// Move the slash-command palette selection (no-op when closed).
    PaletteUp,
    PaletteDown,
    /// Open one of the five selectable surfaces. The repaint sweep otherwise
    /// exercises only the slash palette incidentally through typed `/` input,
    /// leaving the other four shared-picker branches outside its search space.
    OpenPicker(PickerSurface),
    /// Ask for external files with more details than most panes hold (no-op
    /// while a request is open).
    AskForExternalFiles,
    /// Ask for external files and two calls of MCP tools, which takes three
    /// answers (no-op while a request is open).
    AskForMcpTools,
    /// Answer the open approval request, if there is one.
    AnswerApproval,
    /// Open the full session view on the selected child. A no-op until
    /// `ExpandChild` has spawned and selected one.
    OpenChildSession,
    /// Stream enough child output to fill the view at every swept height, so
    /// root cement can arrive while the overlay covers the whole viewport.
    ChildOutput,
    /// One key to the open child session view: scroll, switch, or close.
    ChildSessionKey(crate::ui::contract::Key),
}

/// A picker surface the repaint sweep can open through the same `Screen`
/// entry points production uses after command dispatch or runtime population.
#[derive(Debug, Clone, Copy)]
pub enum PickerSurface {
    Palette,
    Model,
    Agent,
    Session,
    Permissions,
}

pub fn step_strategy() -> impl Strategy<Value = Step> {
    // `/` is in the pushable set so `Push('/')` opens the palette naturally and
    // the live-region invariants cover it — no dedicated palette-open step is
    // needed. The wide characters are what catch width accounting that uses
    // `chars().count()` instead of display width; the combining acute is the
    // other direction, where a character occupies no column at all and
    // `chars().count()` over-counts.
    let characters = prop_oneof![
        Just('界'),
        Just('a'),
        Just('汉'),
        Just(' '),
        Just('x'),
        Just('/'),
        Just('\u{301}'),
    ];
    let capacity = SubagentOccupancySnapshot::default().capacity;
    let occupancy =
        (0..=capacity).prop_map(|operation_owned| Step::SubagentOccupancy { operation_owned });
    prop_oneof![
        characters.prop_map(Step::Push).boxed(),
        Just(Step::Pop).boxed(),
        Just(Step::Submit).boxed(),
        proptest::string::string_regex("[a-z ]{0,12}")
            .expect("literal regex")
            .prop_map(Step::Text)
            .boxed(),
        // Text the width helpers and the terminal have to agree about:
        // decomposed marks, a wide glyph, and an emoji with a variation
        // selector.
        prop_oneof![
            Just("e\u{301}cole".to_string()),
            Just("a\u{300}\u{301}b".to_string()),
            Just("界 x".to_string()),
            Just("\u{2764}\u{fe0f} ok".to_string()),
        ]
        .prop_map(Step::Text)
        .boxed(),
        proptest::string::string_regex("[a-z ]{0,12}")
            .expect("literal regex")
            .prop_map(Step::Reason)
            .boxed(),
        prop_oneof![
            Just("Checking **bold** and `code` in a live thought.\n".to_string()),
            Just("界 and decomposed e\u{301} remain width-safe.\n".to_string()),
        ]
        .prop_map(Step::Reason)
        .boxed(),
        Just(Step::FoldReasoning).boxed(),
        Just(Step::ToolOk).boxed(),
        Just(Step::ToolErr).boxed(),
        // A small id space on purpose: distinct ids would almost never collide
        // across a 40-step sequence, and the interesting sequences are the ones
        // where a call is dispatched, something cements, and it resolves.
        (0u8..3).prop_map(Step::ToolStart).boxed(),
        (0u8..3, any::<bool>())
            .prop_map(|(id, ok)| Step::ToolSettle(id, ok))
            .boxed(),
        (0u8..8).prop_map(Step::PlanUpdate).boxed(),
        Just(Step::Cancel).boxed(),
        Just(Step::PromptTurnCancelled).boxed(),
        Just(Step::PromptTurnComplete).boxed(),
        Just(Step::ChildrenWaitStarted).boxed(),
        Just(Step::ChildrenWaitEnded).boxed(),
        (0u64..500, 0u64..500)
            .prop_map(|(input, output)| Step::Usage(input, output))
            .boxed(),
        Just(Step::Error("boom".to_string())).boxed(),
        Just(Step::BudgetExhausted).boxed(),
        Just(Step::Progress).boxed(),
        Just(Step::Tick).boxed(),
        Just(Step::Expand).boxed(),
        Just(Step::ExpandChild).boxed(),
        any::<bool>().prop_map(Step::Delegate).boxed(),
        Just(Step::SubagentReport).boxed(),
        Just(Step::Steer).boxed(),
        occupancy.boxed(),
        Just(Step::PaletteUp).boxed(),
        Just(Step::PaletteDown).boxed(),
        Just(Step::OpenPicker(PickerSurface::Palette)).boxed(),
        Just(Step::OpenPicker(PickerSurface::Model)).boxed(),
        Just(Step::OpenPicker(PickerSurface::Agent)).boxed(),
        Just(Step::OpenPicker(PickerSurface::Session)).boxed(),
        Just(Step::OpenPicker(PickerSurface::Permissions)).boxed(),
        Just(Step::AskForExternalFiles).boxed(),
        Just(Step::AskForMcpTools).boxed(),
        Just(Step::AnswerApproval).boxed(),
        Just(Step::OpenChildSession).boxed(),
        Just(Step::ChildOutput).boxed(),
        prop_oneof![
            Just(crate::ui::contract::Key::Esc),
            Just(crate::ui::contract::Key::Up),
            Just(crate::ui::contract::Key::PageUp),
            Just(crate::ui::contract::Key::PageDown),
            Just(crate::ui::contract::Key::End),
            Just(crate::ui::contract::Key::Alt('j')),
        ]
        .prop_map(Step::ChildSessionKey)
        .boxed(),
    ]
}

/// Sweep-local dispatch bookkeeping.
///
/// Tool call ids are globally unique in production — an engine never issues one
/// twice, in a turn or across turns. The generator draws from a deliberately
/// tiny id space so `ToolStart`/`ToolSettle` pair up, so that uniqueness has to
/// be restored here; without it the sweep reports its own id reuse as a
/// duplicate rail row, which is an artifact rather than a defect. State lives
/// in the caller's loop rather than a global, so replay and shrinking stay
/// deterministic.
#[derive(Debug, Default)]
pub struct Fixture {
    /// Bumped whenever a turn ends, so the next turn's ids are fresh.
    turn: usize,
    /// Ids already dispatched in the current turn. An id is spent once used:
    /// being merely settled does not make it reusable, because production never
    /// issues the same id twice within a turn either.
    spent: std::collections::HashSet<u8>,
    child_spawned: bool,
}

impl Fixture {
    fn call_id(&self, id: u8) -> String {
        format!("t-{}-{id}", self.turn)
    }

    fn is_in_flight(&self, screen: &Screen, id: u8) -> bool {
        let id = self.call_id(id);
        screen
            .transcript()
            .running()
            .iter()
            .any(|tool| tool.id == id)
    }

    fn end_turn(&mut self) {
        self.turn += 1;
        self.spent.clear();
    }
}

/// `seq` makes each `ToolOk`/`ToolErr` a distinct dispatch: an engine never
/// issues the same tool call id twice, and the sweep's duplication property
/// reads a repeated id as the bug it exists to catch. It is the step index, so
/// replay and shrinking stay deterministic.
pub fn apply(screen: &mut Screen, step: &Step, seq: usize, fixture: &mut Fixture) {
    match step {
        Step::Push(character) => screen.push_char(*character),
        Step::Pop => screen.pop_char(),
        Step::Submit => {
            screen.submit_input();
        }
        Step::Text(text) => screen.on_event(AgentEvent::TextChunk(text.clone())),
        Step::Reason(text) => screen.on_event(AgentEvent::ReasoningChunk(text.clone())),
        Step::FoldReasoning => {
            screen.toggle_reasoning_fold();
        }
        Step::ToolOk => {
            screen.on_event(AgentEvent::ToolStarted {
                id: format!("t{seq}"),
                name: "bash".into(),
                args: "ls".into(),
            });
            screen.on_event(AgentEvent::ToolResult {
                id: format!("t{seq}"),
                name: "bash".into(),
                output: "file1\nfile2".into(),
                status: ToolStatus::Ok,
            });
        }
        Step::ToolErr => {
            screen.on_event(AgentEvent::ToolStarted {
                id: format!("t{seq}"),
                name: "bash".into(),
                args: "ls".into(),
            });
            screen.on_event(AgentEvent::ToolResult {
                id: format!("t{seq}"),
                name: "bash".into(),
                output: "boom".into(),
                status: ToolStatus::Err,
            });
        }
        Step::PlanUpdate(focus) => {
            let id = format!("plan-{seq}");
            screen.on_event(AgentEvent::ToolStarted {
                id: id.clone(),
                name: "update_plan".into(),
                args: "{}".into(),
            });
            screen.on_event(AgentEvent::ToolResult {
                id,
                name: "update_plan".into(),
                output: serde_json::json!({
                    "items": (0..10).map(|index| serde_json::json!({
                        "content": format!("generated task {index}"),
                        "status": if index < *focus { "done" } else if index == *focus { "in_progress" } else { "pending" }
                    })).collect::<Vec<_>>(),
                    "done": *focus as usize,
                    "total": 10
                }).to_string(),
                status: ToolStatus::Ok,
            });
        }
        // The id space is small so start/settle pair up, which means the
        // generator can also produce sequences no engine emits: a second
        // dispatch of a live id, or a result for a call that never started.
        // Those are filtered here rather than asserted on — a fixture that
        // reuses an id would trip the duplication property with an artifact
        // instead of a defect.
        Step::ToolStart(id) if fixture.spent.contains(id) => {}
        Step::ToolSettle(id, _) if !fixture.is_in_flight(screen, *id) => {}
        Step::ToolStart(id) => {
            fixture.spent.insert(*id);
            screen.on_event(AgentEvent::ToolStarted {
                id: fixture.call_id(*id),
                // A mutation so the batch-boundary promotion is in the search space
                // too; `ToolOk`/`ToolErr` keep the shell path covered.
                name: if id % 2 == 0 {
                    "edit_file"
                } else {
                    "read_file"
                }
                .into(),
                args: format!(r#"{{"absolute_path":"src/file_{id}.rs"}}"#),
            })
        }
        Step::ToolSettle(id, ok) => screen.on_event(AgentEvent::ToolResult {
            id: fixture.call_id(*id),
            name: if id % 2 == 0 {
                "edit_file"
            } else {
                "read_file"
            }
            .into(),
            output: if *ok {
                serde_json::json!({
                    "operation": "edit",
                    "path": format!("src/file_{id}.rs"),
                    "lines_added": 2,
                    "lines_removed": 1,
                    "diff": "@@ -1 +1,2 @@\n-old\n+new\n+more"
                })
                .to_string()
            } else {
                "boom".into()
            },
            status: if *ok { ToolStatus::Ok } else { ToolStatus::Err },
        }),
        Step::Cancel => screen.begin_cancel(),
        Step::PromptTurnCancelled => {
            screen.on_event(AgentEvent::PromptTurnCancelled);
            fixture.end_turn();
        }
        Step::PromptTurnComplete => {
            screen.on_event(AgentEvent::PromptTurnComplete {
                response: String::new(),
            });
            fixture.end_turn();
        }
        Step::ChildrenWaitStarted => {
            screen.on_event(AgentEvent::ChildrenWaitStarted);
        }
        Step::ChildrenWaitEnded => {
            screen.on_event(AgentEvent::ChildrenWaitEnded);
        }
        Step::Usage(input_tokens, output_tokens) => screen.on_event(AgentEvent::StreamUsage {
            input_tokens: *input_tokens,
            output_tokens: *output_tokens,
            cached_input_tokens: None,
            cache_write_tokens: 0,
        }),
        Step::Error(message) => screen.on_event(AgentEvent::Error(message.clone())),
        // Deliberately no `fixture.end_turn()`: a progress message is not a
        // turn boundary, and treating it as one here would hide the very
        // confusion this step exists to sweep.
        Step::Progress => screen.on_event(AgentEvent::Progress(
            "elided 2 earlier tool results to fit the context window".to_string(),
        )),
        Step::BudgetExhausted => {
            screen.on_event(AgentEvent::BudgetExhausted {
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
            });
            fixture.end_turn();
        }
        Step::Tick => screen.tick(),
        Step::Expand => {
            screen.expand_latest();
        }
        Step::ExpandChild if fixture.child_spawned => {}
        Step::ExpandChild => {
            let id = SubagentId::try_from(format!("sa_{:032x}", 7))
                .expect("fixture child ID is canonical");
            let issuing_message_id = MessageId::from(77);
            let call_id = ToolCallId::from("repaint-delegate-call");
            screen.on_event(AgentEvent::ToolBatch {
                issuing_message_id,
                calls: vec![ToolBatchCall {
                    id: call_id.as_str().to_string(),
                    name: "delegate".to_string(),
                }],
            });
            let snapshot = SubagentSnapshot {
                id: id.clone(),
                ordinal: 1,
                // Wide characters: the agent name is what a joined
                // `subagent_send` or `subagent_cancel` row renders as its
                // target, so its column accounting belongs under the sweep's
                // width axis rather than at one fixed width.
                agent: "审查 review".to_string(),
                title: "repaint child transcript".to_string(),
                mode: DelegateMode::Spawn,
                status: SubagentStatus::Working,
            };
            screen.on_subagent_event(
                id.clone(),
                1,
                SubagentEvent::Spawned {
                    snapshot,
                    occurrence: ToolCallOccurrence {
                        parent_session_id: "repaint-root".to_string(),
                        issuing_message_id,
                        call_id,
                    },
                    model: "repaint/model".to_string(),
                    child_session_id: "repaint-child-session".to_string(),
                },
            );
            screen.on_subagent_event(
                id.clone(),
                1,
                SubagentEvent::Inner(Box::new(AgentEvent::TextChunk(
                    "child inspection detail remains bounded while root content and the composer stay available"
                        .to_string(),
                ))),
            );
            screen.cycle_subagent_selection(true);
            screen.select_subagent_for_inspection();
            fixture.child_spawned = true;
        }
        Step::Delegate(awaited) => {
            let id = format!("d{seq}");
            screen.on_event(AgentEvent::ToolStarted {
                id: id.clone(),
                name: "delegate".to_string(),
                // A wide-character title and a prompt longer than any row, so
                // the column accounting and the exclusion are both under the
                // width and layout axes rather than asserted once at 80.
                args: serde_json::json!({
                    "agent": "review",
                    "prompt": "界 ".repeat(60),
                    "mode": if *awaited { "await" } else { "spawn" },
                    "title": "汉界 repaint title that outruns the row"
                })
                .to_string(),
            });
            let outcome = awaited.then(|| {
                serde_json::json!({
                    "status": "completed",
                    "summary": "e\u{301}cole 界 summary over\ntwo lines",
                    "changed_files": {
                        "tracked": ["a.rs"], "shared": [],
                        "untracked_writes_possible": false, "truncated": false
                    },
                    "verification": [],
                    "unresolved": [],
                    "truncation": {
                        "summary": false, "verification": false, "unresolved": false
                    }
                })
            });
            let mut output = serde_json::json!({
                "id": format!("sa_{:032x}", 9),
                "ordinal": 2,
                "outcome": outcome
            });
            if *awaited {
                output["reported_input_tokens"] = serde_json::json!(37);
                output["reported_output_tokens"] = serde_json::json!(11);
                output["elapsed_ms"] = serde_json::json!(2_100);
            }
            screen.on_event(AgentEvent::ToolResult {
                id,
                name: "delegate".to_string(),
                output: output.to_string(),
                status: ToolStatus::Ok,
            });
        }
        Step::SubagentReport => {
            let id = format!("report-{seq}");
            screen.on_event(AgentEvent::ToolStarted {
                id: id.clone(),
                name: "subagent_result".to_string(),
                args: r#"{"mode":"all"}"#.to_string(),
            });
            screen.on_event(AgentEvent::ToolResult {
                id,
                name: "subagent_result".to_string(),
                output: serde_json::json!({
                    "finished": [[format!("sa_{:032x}", 11), {
                        "status": "completed",
                        "summary": format!(
                            "界 summary evidence {}\nretained report tail",
                            "界 审查 evidence ".repeat(10)
                        ),
                        "changed_files": {
                            "tracked": [],
                            "shared": [],
                            "untracked_writes_possible": false,
                            "truncated": false
                        },
                        "verification": [],
                        "unresolved": [],
                        "truncation": {
                            "summary": false,
                            "verification": false,
                            "unresolved": false
                        }
                    }]],
                    "pending": [],
                    "failed": [],
                    "timed_out": false
                })
                .to_string(),
                status: ToolStatus::Ok,
            });
        }
        Step::Steer => {
            let id = format!("s{seq}");
            let args = serde_json::json!({
                "id": format!("sa_{:032x}", 7),
                // Longer than any row, like `delegate`'s prompt: `text` is the
                // other unbounded field that must never reach a target.
                "text": "界 ".repeat(60)
            })
            .to_string();
            screen.on_event(AgentEvent::ToolStarted {
                id: id.clone(),
                name: "subagent_send".to_string(),
                args,
            });
            screen.on_event(AgentEvent::ToolResult {
                id,
                name: "subagent_send".to_string(),
                output: r#"{"route":"steered"}"#.to_string(),
                status: ToolStatus::Ok,
            });
        }
        Step::SubagentOccupancy { operation_owned } => {
            screen.update_subagent_occupancy(SubagentOccupancySnapshot {
                capacity: SubagentOccupancySnapshot::default().capacity,
                operation_owned: *operation_owned,
            });
        }
        Step::PaletteUp => screen.palette_up(),
        Step::PaletteDown => screen.palette_down(),
        // Picker chrome is a variable-height live region, so its width failures
        // are repaint invariant failures.
        Step::OpenPicker(surface) => open_picker(screen, *surface),
        // The transcript load is a runtime effect; the sweep keeps the live
        // child transcript, which is the case root cement can race.
        Step::AskForExternalFiles | Step::AskForMcpTools
            if screen.modals().approval().is_some() => {}
        Step::AskForExternalFiles => screen.on_event(AgentEvent::ApprovalRequested {
            issuing_message_id: pluto_engine::history::MessageId::from(1),
            request_id: format!("external-{seq}"),
            calls: crate::ui::profile::external_approval_calls(),
        }),
        Step::AskForMcpTools => {
            let mut calls = crate::ui::profile::external_approval_calls();
            calls.extend(mcp_approval_calls());
            screen.on_event(AgentEvent::ApprovalRequested {
                issuing_message_id: pluto_engine::history::MessageId::from(1),
                request_id: format!("mcp-{seq}"),
                calls,
            });
        }
        Step::AnswerApproval => drop(screen.confirm_approval()),
        Step::OpenChildSession => drop(screen.open_child_session()),
        Step::ChildOutput if !fixture.child_spawned => {}
        Step::ChildOutput => {
            let id = SubagentId::try_from(format!("sa_{:032x}", 7))
                .expect("fixture child ID is canonical");
            let lines = (0..48)
                .map(|line| format!("child line {seq}.{line}\n\n"))
                .collect::<String>();
            screen.on_subagent_event(
                id,
                1,
                SubagentEvent::Inner(Box::new(AgentEvent::TextChunk(lines))),
            );
        }
        Step::ChildSessionKey(key) => {
            if screen
                .modals()
                .overlay()
                .and_then(crate::ui::overlay::OverlayState::child_session_ref)
                .is_some()
            {
                drop(screen.handle_overlay_key(*key));
            }
        }
    }
}

fn open_picker(screen: &mut Screen, surface: PickerSurface) {
    match surface {
        PickerSurface::Palette => screen.set_input("/"),
        PickerSurface::Model => {
            let models = std::collections::BTreeMap::from([(
                "sweep/model".to_string(),
                pluto_engine::config::ModelDescriptor {
                    id: "sweep/model".to_string(),
                    provider: "sweep".to_string(),
                    wire_model: "model".to_string(),
                    display_name: Some("Sweep model".to_string()),
                    ..Default::default()
                },
            )]);
            screen.set_model_catalog(&models);
            screen.open_model_picker();
        }
        PickerSurface::Agent => {
            screen.set_agent_catalog(vec![crate::ui::agent_picker::AgentChoice::new(
                "sweep",
                Some("repaint picker fixture".to_string()),
                "test",
            )]);
            screen.open_agent_picker();
        }
        PickerSurface::Session => {
            screen.open_resume_picker(vec![crate::ui::session_picker::SessionChoice::new(
                "sweep-1",
                "repaint picker fixture",
                1,
            )])
        }
        PickerSurface::Permissions => {
            screen.open_permissions_picker(vec![crate::ui::permissions_picker::GrantChoice::new(
                "sweep-1",
                "bash",
                "cargo test",
                true,
                None,
                "7h",
            )])
        }
    }
}

#[test]
fn picker_steps_open_every_shared_picker_surface() {
    {
        for surface in [
            PickerSurface::Palette,
            PickerSurface::Model,
            PickerSurface::Agent,
            PickerSurface::Session,
            PickerSurface::Permissions,
        ] {
            let mut screen = Screen::new();
            let mut fixture = Fixture::default();
            apply(&mut screen, &Step::OpenPicker(surface), 0, &mut fixture);
            match surface {
                PickerSurface::Palette => assert!(screen.composer().palette().is_some()),
                PickerSurface::Model => assert!(matches!(
                    screen.modals().overlay(),
                    Some(crate::ui::overlay::OverlayState::ModelPicker(_))
                )),
                PickerSurface::Agent => assert!(matches!(
                    screen.modals().overlay(),
                    Some(crate::ui::overlay::OverlayState::AgentPicker(_))
                )),
                PickerSurface::Session => assert!(matches!(
                    screen.modals().overlay(),
                    Some(crate::ui::overlay::OverlayState::SessionPicker(_))
                )),
                PickerSurface::Permissions => assert!(matches!(
                    screen.modals().overlay(),
                    Some(crate::ui::overlay::OverlayState::PermissionsPicker(_))
                )),
            }
        }
    }
}
