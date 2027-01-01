use pluto_tui::program_status::{EncodeError, Kind, Report, State};

use super::overlay::OverlayState;
use super::screen::composer::PromptBlock;
use super::screen::turn::{BusyState, TurnOutcome};
use super::state::UiState;

pub(crate) fn status(state: &UiState) -> State {
    let screen = state.screen();
    if screen.modals().approval().is_some() {
        return State::Blocked(Kind::Permission);
    }
    let provider_form = match screen.modals().overlay() {
        Some(OverlayState::ProviderSetup(_)) => true,
        None
        | Some(
            OverlayState::ModelPicker(_)
            | OverlayState::AgentPicker(_)
            | OverlayState::SessionPicker(_)
            | OverlayState::PermissionsPicker(_)
            | OverlayState::BackgroundJobs(_)
            | OverlayState::PlanHandoff(_)
            | OverlayState::ChildSession(_)
            | OverlayState::SubagentPicker(_),
        ) => false,
    };
    match screen.composer().block() {
        Some(PromptBlock::NoProvider) if provider_form => return State::Blocked(Kind::Auth),
        Some(PromptBlock::NoModel) if screen.modals().overlay().is_some() => {
            return State::Blocked(Kind::Question);
        }
        Some(PromptBlock::NoProvider | PromptBlock::NoModel) | None => {}
    }
    match screen.turn().busy() {
        BusyState::Busy | BusyState::Cancelling => State::Working,
        BusyState::Idle => match screen.turn().outcome() {
            TurnOutcome::Idle => State::Idle,
            TurnOutcome::Done => State::Done,
            TurnOutcome::Error => State::Error,
        },
    }
}

pub(crate) fn report(state: State) -> Result<Report, EncodeError> {
    Report::new(state, "pluto", Some(message(state)))
}

fn message(state: State) -> &'static str {
    match state {
        State::Idle => "Waiting for prompt",
        State::Working => "Working",
        State::Blocked(Kind::Permission) => "Waiting for approval",
        State::Blocked(Kind::Auth) => "Provider setup required",
        State::Blocked(Kind::Question) => "Waiting for selection",
        State::Done => "Turn completed",
        State::Error => "Turn failed",
        State::Clear => "Session closed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::command::test_registry;
    use crate::ui::contract::{Key, PlutoEvent, Reducer, UiCommand, UiEvent};
    use pluto_engine::agent::{AgentEvent, ApprovalCall, BudgetKind, BudgetUsage};
    use pluto_engine::history::{SubagentMode, ToolCallOccurrence};
    use pluto_engine::identity::SubagentId;
    use pluto_engine::tools::ApprovalReason;
    use pluto_engine::tools::subagent::{SubagentEvent, SubagentSnapshot, SubagentStatus};

    fn event(state: &mut UiState, event: AgentEvent) {
        state.reduce(UiEvent::App(PlutoEvent::Agent(event)));
    }

    fn prompt(state: &mut UiState) {
        state.reduce(UiEvent::Paste("private prompt".to_string()));
        state.reduce(UiEvent::Key(Key::Enter));
    }

    fn approval() -> AgentEvent {
        AgentEvent::ApprovalRequested {
            issuing_message_id: 1.into(),
            request_id: "request".into(),
            calls: vec![ApprovalCall::new(
                "call",
                "bash",
                "private command",
                ApprovalReason::ExplicitHostRequest,
            )],
        }
    }

    #[test]
    fn program_status_mapping_covers_turns_and_modal_precedence() {
        type Setup = fn(&mut UiState);
        let cases: &[(&str, Setup, State)] = &[
            ("initial", |_| {}, State::Idle),
            ("submitted", prompt, State::Working),
            (
                "model",
                |s| {
                    prompt(s);
                    event(s, AgentEvent::TextChunk("private answer".into()));
                },
                State::Working,
            ),
            (
                "tool",
                |s| {
                    prompt(s);
                    event(
                        s,
                        AgentEvent::ToolStarted {
                            id: "call".into(),
                            name: "bash".into(),
                            args: "private args".into(),
                        },
                    );
                },
                State::Working,
            ),
            (
                "children",
                |s| {
                    prompt(s);
                    event(s, AgentEvent::ChildrenWaitStarted);
                },
                State::Working,
            ),
            (
                "retry progress",
                |s| {
                    prompt(s);
                    event(s, AgentEvent::Progress("retry".into()));
                },
                State::Working,
            ),
            (
                "compaction",
                |s| {
                    prompt(s);
                    event(s, AgentEvent::ContextCompacting);
                },
                State::Working,
            ),
            (
                "cancel pending",
                |s| {
                    prompt(s);
                    s.reduce(UiEvent::Key(Key::Esc));
                },
                State::Working,
            ),
            (
                "cancel confirmed",
                |s| {
                    prompt(s);
                    s.reduce(UiEvent::Key(Key::Esc));
                    event(s, AgentEvent::PromptTurnCancelled);
                },
                State::Idle,
            ),
            (
                "completed",
                |s| {
                    prompt(s);
                    event(
                        s,
                        AgentEvent::PromptTurnComplete {
                            response: "private response".into(),
                        },
                    );
                },
                State::Done,
            ),
            (
                "failed",
                |s| {
                    prompt(s);
                    event(s, AgentEvent::Error("private error".into()));
                },
                State::Error,
            ),
            (
                "notice",
                |s| {
                    prompt(s);
                    event(s, AgentEvent::Notice("empty response".into()));
                },
                State::Done,
            ),
            (
                "budget",
                |s| {
                    prompt(s);
                    event(
                        s,
                        AgentEvent::BudgetExhausted {
                            kind: BudgetKind::ModelRequests,
                            limit: 1,
                            usage: BudgetUsage::default(),
                        },
                    );
                },
                State::Done,
            ),
            (
                "root approval",
                |s| {
                    prompt(s);
                    event(s, approval());
                },
                State::Blocked(Kind::Permission),
            ),
            (
                "approval over picker",
                |s| {
                    prompt(s);
                    s.reduce(UiEvent::App(PlutoEvent::Command(UiCommand::ResumePicker(
                        Vec::new(),
                    ))));
                    event(s, approval());
                },
                State::Blocked(Kind::Permission),
            ),
            (
                "approval answered",
                |s| {
                    prompt(s);
                    event(s, approval());
                    s.reduce(UiEvent::Key(Key::Char('y')));
                },
                State::Working,
            ),
            (
                "auth",
                |s| s.begin_provider_onboarding(),
                State::Blocked(Kind::Auth),
            ),
            (
                "model selection",
                |s| s.begin_model_selection(),
                State::Blocked(Kind::Question),
            ),
            (
                "optional provider form",
                |s| s.screen_mut().open_provider_setup(),
                State::Idle,
            ),
            (
                "child approval",
                |s| {
                    prompt(s);
                    let id = SubagentId::try_from("sa_00000000000000000000000000000001").unwrap();
                    event(
                        s,
                        AgentEvent::Subagent {
                            id: id.clone(),
                            ordinal: 1,
                            event: Box::new(SubagentEvent::Spawned {
                                snapshot: SubagentSnapshot {
                                    id: id.clone(),
                                    ordinal: 1,
                                    agent: "build".into(),
                                    title: "private title".into(),
                                    mode: SubagentMode::Spawn,
                                    status: SubagentStatus::Working,
                                },
                                occurrence: ToolCallOccurrence {
                                    parent_session_id: "root".into(),
                                    issuing_message_id: 1.into(),
                                    call_id: "delegate".into(),
                                },
                                model: "mock/mock".into(),
                                child_session_id: "child".into(),
                            }),
                        },
                    );
                    event(
                        s,
                        AgentEvent::Subagent {
                            id,
                            ordinal: 1,
                            event: Box::new(SubagentEvent::Inner(Box::new(approval()))),
                        },
                    );
                },
                State::Blocked(Kind::Permission),
            ),
        ];
        for (name, setup, expected) in cases {
            let mut state = UiState::new(test_registry());
            state.start_session("root");
            setup(&mut state);
            assert_eq!(status(&state), *expected, "{name}");
            state.reduce(UiEvent::Tick);
            assert_eq!(status(&state), *expected, "{name} after tick");
            if matches!(expected, State::Done | State::Error) {
                prompt(&mut state);
                assert_eq!(status(&state), State::Working, "{name} next prompt");
            }
        }
    }
}
