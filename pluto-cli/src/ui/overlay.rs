//! The small, statically-registered overlay host owned by [`Screen`](crate::ui::screen::Screen).
//!
//! An overlay owns its transient state and key behavior. The host only applies
//! the lifecycle action, which keeps modal input ahead of approval, composer,
//! and palette handling without introducing a dynamic component registry.

use crate::ui::agent_picker::AgentPickerState;
use crate::ui::background_jobs::BackgroundJobsState;
use crate::ui::child_session::ChildSessionState;
use crate::ui::contract::{Key, SubagentActionKind, UiEffect};
use crate::ui::model_picker::ModelPickerState;
use crate::ui::permissions_picker::PermissionsPickerState;
use crate::ui::plan::PlanHandoffState;
use crate::ui::provider_setup::{ProviderSetupState, SetupStep};
use crate::ui::session_picker::SessionPickerState;
use crate::ui::subagent_picker::SubagentPickerState;

/// The currently active overlay.
///
/// Adding an overlay is intentionally explicit: add its state, view, and key
/// handling here, then register its view in the layout match. That keeps the
/// reducer and renderer independent of the overlay's identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayState {
    ModelPicker(ModelPickerState),
    AgentPicker(AgentPickerState),
    /// `/provider add`. Hosts its own key entry rather than borrowing the
    /// composer, because the composer's contents are cemented to the
    /// transcript and persisted to `pluto.db` — see `ui::provider_setup`.
    ProviderSetup(ProviderSetupState),
    /// `/resume`. Lists past sessions, search-as-you-type, with Enter resuming
    /// the selection. See `ui::session_picker`.
    SessionPicker(SessionPickerState),
    /// `/permissions`. Lists this workspace's persisted grants, with Enter
    /// revoking the selection. See `ui::permissions_picker`.
    PermissionsPicker(PermissionsPickerState),
    /// `/bg`. Lists background shell jobs and shows one job's live detail.
    BackgroundJobs(BackgroundJobsState),
    PlanHandoff(PlanHandoffState),
    /// `Alt+o`. The full session of the selected child.
    ChildSession(ChildSessionState),
    /// `Alt+a`. Lists child conversations and offers direct actions.
    SubagentPicker(SubagentPickerState),
}

/// Lifecycle result produced by an overlay key handler.
#[derive(Debug, Clone, PartialEq)]
pub enum OverlayAction {
    Noop,
    Close,
    ReturnToSubagentPicker,
    Emit(UiEffect),
    CloseAndEmit(UiEffect),
    /// Move the subagent selection the overlay is showing. Only the host
    /// knows the children, so it applies the move.
    CycleSubagent {
        forward: bool,
    },
    /// Expand the latest clipped block of the viewed child, as `ctrl+o` does
    /// for the root transcript.
    ExpandSubagentOutput,
    MoveSubagentPicker {
        forward: bool,
    },
    OpenSelectedSubagent,
    StartSubagentAction(SubagentActionKind),
    SubmitSubagentAction {
        draft: crate::ui::subagent_picker::SubagentDraft,
    },
}

/// The shared key handling for a search-filtered list picker.
///
/// `on_enter` is the only per-picker step: what the highlighted row means. Keys
/// with nothing to mean here are enumerated rather than caught, so a new `Key`
/// variant surfaces as a decision rather than silently becoming a selection.
fn filtered_list_key<P>(
    key: Key,
    picker: &mut P,
    on_enter: impl FnOnce(&P) -> Option<OverlayAction>,
) -> OverlayAction
where
    P: FilteredList,
{
    match key {
        Key::Esc => OverlayAction::Close,
        Key::Up => {
            picker.move_selection(-1);
            OverlayAction::Noop
        }
        Key::Down => {
            picker.move_selection(1);
            OverlayAction::Noop
        }
        Key::Backspace => {
            picker.search_pop();
            OverlayAction::Noop
        }
        Key::Char(character) => {
            picker.search_push(character);
            OverlayAction::Noop
        }
        Key::Enter => on_enter(picker).unwrap_or(OverlayAction::Noop),
        // These pickers have no provider tabs and no effort axis.
        Key::Tab
        | Key::BackTab
        | Key::Left
        | Key::Right
        | Key::ShiftUp
        | Key::ShiftDown
        | Key::Ctrl(_)
        | Key::Alt(_)
        | Key::Home
        | Key::End
        | Key::PageUp
        | Key::PageDown
        | Key::Delete
        | Key::Insert
        | Key::Function(_)
        | Key::ShiftLeft
        | Key::ShiftRight => OverlayAction::Noop,
    }
}

/// The navigation a picker must offer for [`filtered_list_key`] to drive it.
trait FilteredList {
    fn move_selection(&mut self, delta: isize);
    fn search_push(&mut self, character: char);
    fn search_pop(&mut self);
}

macro_rules! filtered_lists {
    ($($state:ty),+ $(,)?) => {
        $(
            impl FilteredList for $state {
                fn move_selection(&mut self, delta: isize) {
                    Self::move_selection(self, delta);
                }
                fn search_push(&mut self, character: char) {
                    Self::search_push(self, character);
                }
                fn search_pop(&mut self) {
                    Self::search_pop(self);
                }
            }
        )+
    };
}

filtered_lists!(AgentPickerState, SessionPickerState, PermissionsPickerState);

/// Generate the per-variant downcast accessors.
///
/// These were written out by hand, and because a `_` arm is banned each one
/// enumerated all five sibling variants in a negative arm returning `None`.
/// That cost nine boilerplate edits per new overlay and grew with the square of
/// the variant count, while catching nothing: for a downcast, a new variant
/// returning `None` is unconditionally correct, so the exhaustive arm can never
/// surface a decision the author needed to make.
///
/// The `_` arm below is therefore confined to exactly the place it is safe —
/// generated downcasts. The matches that *do* encode decisions,
/// `OverlayState::handle_key` and the render dispatch in `view::layout`, stay
/// hand-written and exhaustive, so adding a variant still fails to compile
/// until its keys and its view are chosen.
macro_rules! overlay_accessors {
    ($( $variant:ident => $state:ty { $ref_name:ident $(, mut $mut_name:ident)? } ),+ $(,)?) => {
        impl OverlayState {
            $(
                pub fn $ref_name(&self) -> Option<&$state> {
                    match self {
                        Self::$variant(inner) => Some(inner),
                        _ => None,
                    }
                }
                $(
                    pub fn $mut_name(&mut self) -> Option<&mut $state> {
                        match self {
                            Self::$variant(inner) => Some(inner),
                            _ => None,
                        }
                    }
                )?
            )+
        }
    };
}

overlay_accessors! {
    ModelPicker       => ModelPickerState       { model_picker_ref, mut model_picker_mut },
    AgentPicker       => AgentPickerState       { agent_picker_ref },
    ProviderSetup     => ProviderSetupState     { provider_setup_ref, mut provider_setup_mut },
    SessionPicker     => SessionPickerState     { session_picker_ref },
    PermissionsPicker => PermissionsPickerState { permissions_picker_ref, mut permissions_picker_mut },
    PlanHandoff       => PlanHandoffState       { plan_handoff_ref },
    ChildSession      => ChildSessionState      { child_session_ref, mut child_session_mut },
    SubagentPicker    => SubagentPickerState    { subagent_picker_ref, mut subagent_picker_mut },
    BackgroundJobs    => BackgroundJobsState    { background_jobs_ref, mut background_jobs_mut },
}

impl OverlayState {
    pub fn model_picker(picker: ModelPickerState) -> Self {
        Self::ModelPicker(picker)
    }

    pub fn agent_picker(picker: AgentPickerState) -> Self {
        Self::AgentPicker(picker)
    }

    pub fn provider_setup(state: ProviderSetupState) -> Self {
        Self::ProviderSetup(state)
    }

    pub fn session_picker(picker: SessionPickerState) -> Self {
        Self::SessionPicker(picker)
    }

    pub fn permissions_picker(picker: PermissionsPickerState) -> Self {
        Self::PermissionsPicker(picker)
    }

    pub fn plan_handoff(state: PlanHandoffState) -> Self {
        Self::PlanHandoff(state)
    }

    pub fn child_session(state: ChildSessionState) -> Self {
        Self::ChildSession(state)
    }

    pub fn subagent_picker(state: SubagentPickerState) -> Self {
        Self::SubagentPicker(state)
    }

    pub fn background_jobs(state: BackgroundJobsState) -> Self {
        Self::BackgroundJobs(state)
    }

    /// Handle a key without knowing anything about the surrounding screen.
    pub fn handle_key(&mut self, key: Key) -> OverlayAction {
        match self {
            Self::ModelPicker(picker) => match key {
                Key::Esc => OverlayAction::Close,
                Key::Up => {
                    picker.move_selection(-1);
                    OverlayAction::Noop
                }
                Key::Down => {
                    picker.move_selection(1);
                    OverlayAction::Noop
                }
                Key::Left => {
                    picker.move_effort(-1);
                    OverlayAction::Noop
                }
                Key::Right => {
                    picker.move_effort(1);
                    OverlayAction::Noop
                }
                Key::Tab => {
                    picker.next_provider();
                    OverlayAction::Noop
                }
                Key::BackTab => {
                    picker.previous_provider();
                    OverlayAction::Noop
                }
                Key::Backspace => {
                    picker.search_pop();
                    OverlayAction::Noop
                }
                Key::Char(character) => {
                    picker.search_push(character);
                    OverlayAction::Noop
                }
                // Enter *saves* the selection as the new default; Alt+S
                // applies it for this session only. Choosing a model is a
                // change of default by default, and the session-only scope is
                // the keystroke a user reaches for when they are experimenting
                // rather than committing. The engine acknowledges the switch
                // before the screen or persisted preferences move, and the
                // preference writer rewrites `config.toml` wholesale, so a
                // session-only choice keeps the hand-authored file untouched.
                Key::Enter => match picker.selection_result(true) {
                    Ok(selection) => model_switch_action(selection),
                    Err(error) => OverlayAction::Emit(UiEffect::ModelSelectionRejected {
                        id: error.id,
                        reason: error.reason,
                    }),
                },
                Key::Alt('s') | Key::Alt('S') => match picker.selection_result(false) {
                    Ok(selection) => model_switch_action(selection),
                    Err(error) => OverlayAction::Emit(UiEffect::ModelSelectionRejected {
                        id: error.id,
                        reason: error.reason,
                    }),
                },
                Key::Ctrl('r') | Key::Ctrl('R') => OverlayAction::Emit(UiEffect::RefreshModels {
                    scope: picker.refresh_scope(),
                    reason: pluto_engine::models::RefreshReason::PickerAction,
                }),
                Key::Ctrl(_)
                | Key::ShiftUp
                | Key::ShiftDown
                | Key::Home
                | Key::End
                | Key::PageUp
                | Key::PageDown
                | Key::Delete
                | Key::Insert
                | Key::Function(_)
                | Key::ShiftLeft
                | Key::ShiftRight => OverlayAction::Noop,
                Key::Alt(_) => OverlayAction::Noop,
            },
            // Agent, session and permissions share one interaction: arrows
            // move, printable characters filter, Backspace unfilters, Escape
            // closes, and Enter acts on the highlighted row. Only that last
            // step differs, so only that last step is written out per picker.
            // Spelling the shared thirty-five lines out three times would be
            // three places for a key to be handled in two ways.
            Self::AgentPicker(picker) => filtered_list_key(key, picker, |picker| {
                picker.selection().map(|name| {
                    OverlayAction::CloseAndEmit(UiEffect::RequestAgentSwitch {
                        name,
                        persist: true,
                    })
                })
            }),
            Self::SessionPicker(picker) => {
                filtered_list_key(key, picker, |picker| {
                    // Resuming the currently-open session is allowed: it is a
                    // recollect, and refusing it makes every other row's
                    // contract harder to state ("all rows before this one are
                    // safe to enter"). An empty or fully filtered list selects
                    // nothing.
                    picker
                        .selection()
                        .map(|id| OverlayAction::CloseAndEmit(UiEffect::ResumeSession { id }))
                })
            }
            Self::PermissionsPicker(picker) => {
                filtered_list_key(key, picker, |picker| {
                    // Enter revokes rather than selects, and the overlay stays
                    // open: revoking is usually done in a batch, and reopening
                    // the list after each one would make the common case the
                    // tedious one. The row disappears when the store confirms,
                    // so a failed revocation cannot look like a successful one.
                    //
                    // Enter carries this because search owns every printable
                    // character; a `d`-to-delete binding would be swallowed by
                    // the filter. The hint line says "revoke" for the same
                    // reason.
                    picker
                        .selection()
                        .map(|id| OverlayAction::Emit(UiEffect::RevokeGrant { id }))
                })
            }
            Self::ProviderSetup(setup) => match key {
                Key::Esc => {
                    if setup.back() {
                        OverlayAction::Close
                    } else {
                        OverlayAction::Noop
                    }
                }
                Key::Up if setup.step() == SetupStep::ChooseProvider => {
                    setup.move_selection(-1);
                    OverlayAction::Noop
                }
                Key::Down if setup.step() == SetupStep::ChooseProvider => {
                    setup.move_selection(1);
                    OverlayAction::Noop
                }
                Key::Backspace => {
                    setup.key_pop();
                    OverlayAction::Noop
                }
                // Every printable character goes to the key, including the
                // ones the other overlays reserve for search. There is no
                // filtering here to steal them for, and an API key that
                // silently dropped its `s` would be maddening to debug.
                Key::Char(character) => {
                    setup.key_push(character);
                    OverlayAction::Noop
                }
                Key::Enter => match setup.advance() {
                    // Stays open: the runtime answers with success or a
                    // failure the user corrects in place.
                    Some(submission) => OverlayAction::Emit(UiEffect::AddProvider {
                        name: submission.name,
                        api_key: submission.api_key,
                    }),
                    None => OverlayAction::Noop,
                },
                // Enumerated rather than caught: arrows outside the list step,
                // and every chord, have nothing to mean here, and a new `Key`
                // variant should surface as a decision rather than silently
                // becoming a keystroke in someone's credential.
                Key::Up
                | Key::Down
                | Key::Tab
                | Key::BackTab
                | Key::Left
                | Key::Right
                | Key::ShiftUp
                | Key::ShiftDown
                | Key::Ctrl(_)
                | Key::Alt(_)
                | Key::Home
                | Key::End
                | Key::PageUp
                | Key::PageDown
                | Key::Delete
                | Key::Insert
                | Key::Function(_)
                | Key::ShiftLeft
                | Key::ShiftRight => OverlayAction::Noop,
            },
            Self::PlanHandoff(plan) => match key {
                Key::Esc => OverlayAction::Close,
                Key::Up => {
                    plan.move_selection(-1);
                    OverlayAction::Noop
                }
                Key::Down => {
                    plan.move_selection(1);
                    OverlayAction::Noop
                }
                Key::Char(character @ '1'..='3') => {
                    plan.select(character as usize - '1' as usize);
                    plan_choice(plan.selected()).map_or(OverlayAction::Noop, |choice| {
                        OverlayAction::CloseAndEmit(UiEffect::PlanHandoff {
                            choice,
                            artifact: plan.artifact().clone(),
                        })
                    })
                }
                Key::Enter => plan_choice(plan.selected()).map_or(OverlayAction::Noop, |choice| {
                    OverlayAction::CloseAndEmit(UiEffect::PlanHandoff {
                        choice,
                        artifact: plan.artifact().clone(),
                    })
                }),
                Key::Backspace
                | Key::Tab
                | Key::BackTab
                | Key::Left
                | Key::Right
                | Key::ShiftUp
                | Key::ShiftDown
                | Key::Ctrl(_)
                | Key::Alt(_)
                | Key::Home
                | Key::End
                | Key::PageUp
                | Key::PageDown
                | Key::Delete
                | Key::Insert
                | Key::Function(_)
                | Key::ShiftLeft
                | Key::ShiftRight
                | Key::Char(_) => OverlayAction::Noop,
            },
            // Read-only. Escape leaves the view, and never cancels the child.
            Self::ChildSession(view) => match key {
                Key::Esc if view.returns_to_subagent_picker() => {
                    OverlayAction::ReturnToSubagentPicker
                }
                Key::Esc => OverlayAction::Close,
                Key::Alt('j') => OverlayAction::CycleSubagent { forward: true },
                Key::Alt('k') => OverlayAction::CycleSubagent { forward: false },
                Key::Up => {
                    view.scroll_older(1);
                    OverlayAction::Noop
                }
                Key::Down => {
                    view.scroll_newer(1);
                    OverlayAction::Noop
                }
                Key::PageUp => {
                    view.scroll_older(crate::ui::child_session::PAGE_ROWS);
                    OverlayAction::Noop
                }
                Key::PageDown => {
                    view.scroll_newer(crate::ui::child_session::PAGE_ROWS);
                    OverlayAction::Noop
                }
                Key::End => {
                    view.follow_newest();
                    OverlayAction::Noop
                }
                Key::Ctrl('o') => OverlayAction::ExpandSubagentOutput,
                Key::Enter
                | Key::Backspace
                | Key::Tab
                | Key::BackTab
                | Key::Left
                | Key::Right
                | Key::ShiftUp
                | Key::ShiftDown
                | Key::Ctrl(_)
                | Key::Alt(_)
                | Key::Home
                | Key::Delete
                | Key::Insert
                | Key::Function(_)
                | Key::ShiftLeft
                | Key::ShiftRight
                | Key::Char(_) => OverlayAction::Noop,
            },
            Self::BackgroundJobs(state) => state.handle_key(key),
            Self::SubagentPicker(picker) => {
                if picker.pending().is_some() {
                    return match key {
                        Key::Esc => OverlayAction::Close,
                        Key::Enter
                        | Key::Backspace
                        | Key::Tab
                        | Key::BackTab
                        | Key::Up
                        | Key::Down
                        | Key::Left
                        | Key::Right
                        | Key::ShiftUp
                        | Key::ShiftDown
                        | Key::Ctrl(_)
                        | Key::Alt(_)
                        | Key::Home
                        | Key::End
                        | Key::PageUp
                        | Key::PageDown
                        | Key::Delete
                        | Key::Insert
                        | Key::Function(_)
                        | Key::ShiftLeft
                        | Key::ShiftRight
                        | Key::Char(_) => OverlayAction::Noop,
                    };
                }
                if picker.editing().is_some() {
                    return match key {
                        Key::Esc => {
                            picker.cancel_edit();
                            OverlayAction::Noop
                        }
                        Key::Backspace => {
                            picker.pop_char();
                            OverlayAction::Noop
                        }
                        Key::Char(character) => {
                            picker.push_char(character);
                            OverlayAction::Noop
                        }
                        Key::Enter => {
                            let Some(draft) = picker.take_edit() else {
                                return OverlayAction::Noop;
                            };
                            if draft.text.trim().is_empty() {
                                picker.begin_edit(draft);
                                OverlayAction::Noop
                            } else {
                                OverlayAction::SubmitSubagentAction { draft }
                            }
                        }
                        Key::Tab
                        | Key::BackTab
                        | Key::Up
                        | Key::Down
                        | Key::Left
                        | Key::Right
                        | Key::ShiftUp
                        | Key::ShiftDown
                        | Key::Ctrl(_)
                        | Key::Alt(_)
                        | Key::Home
                        | Key::End
                        | Key::PageUp
                        | Key::PageDown
                        | Key::Delete
                        | Key::Insert
                        | Key::Function(_)
                        | Key::ShiftLeft
                        | Key::ShiftRight => OverlayAction::Noop,
                    };
                }
                match key {
                    Key::Esc => OverlayAction::Close,
                    Key::Up => OverlayAction::MoveSubagentPicker { forward: false },
                    Key::Down => OverlayAction::MoveSubagentPicker { forward: true },
                    Key::Enter => OverlayAction::OpenSelectedSubagent,
                    Key::Char('m' | 'M') => {
                        OverlayAction::StartSubagentAction(SubagentActionKind::Message)
                    }
                    Key::Char('c' | 'C') => {
                        OverlayAction::StartSubagentAction(SubagentActionKind::Cancel)
                    }
                    Key::Char('f' | 'F') => {
                        OverlayAction::StartSubagentAction(SubagentActionKind::FollowUp)
                    }
                    Key::Backspace
                    | Key::Tab
                    | Key::BackTab
                    | Key::Left
                    | Key::Right
                    | Key::ShiftUp
                    | Key::ShiftDown
                    | Key::Ctrl(_)
                    | Key::Alt(_)
                    | Key::Home
                    | Key::End
                    | Key::PageUp
                    | Key::PageDown
                    | Key::Delete
                    | Key::Insert
                    | Key::Function(_)
                    | Key::ShiftLeft
                    | Key::ShiftRight
                    | Key::Char(_) => OverlayAction::Noop,
                }
            }
        }
    }
}

fn plan_choice(selected: usize) -> Option<crate::ui::contract::PlanHandoffChoice> {
    match selected {
        0 => Some(crate::ui::contract::PlanHandoffChoice::ImplementHere),
        1 => Some(crate::ui::contract::PlanHandoffChoice::ImplementInNewSession),
        2 => Some(crate::ui::contract::PlanHandoffChoice::ModifyPlan),
        _ => None,
    }
}

fn model_switch_action(selection: crate::ui::model_picker::ModelSelection) -> OverlayAction {
    OverlayAction::CloseAndEmit(UiEffect::RequestModelSwitch {
        id: selection.id,
        reasoning_effort: selection.reasoning_effort,
        persist: selection.persist,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pluto_engine::config::{CapabilityEvidence, ModelDescriptor};

    fn descriptor(id: &str, provider: &str) -> ModelDescriptor {
        ModelDescriptor {
            id: id.into(),
            provider: provider.into(),
            wire_model: id.into(),
            display_name: None,
            capabilities: Vec::new(),
            support_efforts: Vec::new(),
            max_context_size: None,
            max_output_size: None,
            reasoning_key: None,
            tool_support: CapabilityEvidence::Supported,
            ..Default::default()
        }
    }

    fn picker_over(current_model: &str) -> OverlayState {
        let models = [descriptor("openrouter/model", "openrouter")]
            .iter()
            .map(crate::ui::model_picker::ModelChoice::from_descriptor)
            .collect();
        OverlayState::model_picker(ModelPickerState::new(models, current_model, None))
    }

    /// Enter must always persist, whatever the picker was opened over: with
    /// the default flipped, a selection is a change of default, and the
    /// session-only scope is the explicit Alt+S alternative. Asserted through
    /// `handle_key` rather than by calling `selection` directly, so the key
    /// handler cannot drift from the scope without failing here.
    #[test]
    fn enter_persists_and_alt_s_is_session_only() {
        for current_model in ["", "openrouter/model"] {
            assert_eq!(
                picker_over(current_model).handle_key(Key::Enter),
                OverlayAction::CloseAndEmit(UiEffect::RequestModelSwitch {
                    id: "openrouter/model".to_string(),
                    reasoning_effort: None,
                    persist: true,
                }),
                "Enter saves whether or not a default already exists ({current_model:?})"
            );
        }
        assert_eq!(
            picker_over("openrouter/model").handle_key(Key::Alt('s')),
            OverlayAction::CloseAndEmit(UiEffect::RequestModelSwitch {
                id: "openrouter/model".to_string(),
                reasoning_effort: None,
                persist: false,
            }),
            "Alt+S applies the highlighted model for this session only"
        );
        assert_eq!(
            picker_over("openrouter/model").handle_key(Key::Alt('S')),
            OverlayAction::CloseAndEmit(UiEffect::RequestModelSwitch {
                id: "openrouter/model".to_string(),
                reasoning_effort: None,
                persist: false,
            }),
            "the uppercase chord is the same session-only scope"
        );
    }

    #[test]
    fn backtab_selects_the_previous_model_provider() {
        let models = [
            descriptor("opencode/model", "opencode"),
            descriptor("openrouter/model", "openrouter"),
        ]
        .iter()
        .map(crate::ui::model_picker::ModelChoice::from_descriptor)
        .collect();
        let mut overlay = OverlayState::model_picker(ModelPickerState::new(models, "", None));

        assert_eq!(overlay.handle_key(Key::Tab), OverlayAction::Noop);
        assert_eq!(overlay.handle_key(Key::Tab), OverlayAction::Noop);
        assert_eq!(overlay.handle_key(Key::BackTab), OverlayAction::Noop);

        let picker = overlay.model_picker_ref().expect("model picker");
        assert_eq!(picker.providers()[picker.provider_index()], "opencode");
    }

    #[test]
    fn ctrl_r_refreshes_the_visible_provider_without_closing_the_picker() {
        let models = [
            descriptor("opencode/model", "opencode"),
            descriptor("openrouter/model", "openrouter"),
        ]
        .iter()
        .map(crate::ui::model_picker::ModelChoice::from_descriptor)
        .collect();
        let mut overlay = OverlayState::model_picker(ModelPickerState::with_provider_names(
            models,
            vec!["custom".to_string()],
            "",
            None,
        ));

        assert_eq!(
            overlay.handle_key(Key::Ctrl('r')),
            OverlayAction::Emit(UiEffect::RefreshModels {
                scope: pluto_engine::models::RefreshScope::All,
                reason: pluto_engine::models::RefreshReason::PickerAction,
            })
        );
        assert!(overlay.model_picker_ref().is_some());

        assert_eq!(overlay.handle_key(Key::Tab), OverlayAction::Noop);
        assert_eq!(
            overlay.handle_key(Key::Ctrl('R')),
            OverlayAction::Emit(UiEffect::RefreshModels {
                scope: pluto_engine::models::RefreshScope::Provider(
                    pluto_engine::models::ProviderId::from("custom"),
                ),
                reason: pluto_engine::models::RefreshReason::PickerAction,
            })
        );
        assert!(overlay.model_picker_ref().is_some());
    }

    #[test]
    fn session_picker_enter_resumes_the_selection_and_esc_closes() {
        let choices = vec![crate::ui::session_picker::SessionChoice::new(
            "s-1",
            "fix the build",
            4,
        )];
        let mut overlay = OverlayState::session_picker(
            crate::ui::session_picker::SessionPickerState::new(choices, None),
        );

        assert_eq!(
            overlay.handle_key(Key::Enter),
            OverlayAction::CloseAndEmit(UiEffect::ResumeSession {
                id: "s-1".to_string()
            })
        );
        let mut overlay =
            OverlayState::session_picker(crate::ui::session_picker::SessionPickerState::new(
                vec![crate::ui::session_picker::SessionChoice::new("s-1", "x", 1)],
                None,
            ));
        assert_eq!(overlay.handle_key(Key::Esc), OverlayAction::Close);
    }

    /// Typing narrows the `/resume` list, so Enter resumes the filtered result
    /// rather than the top of the unfiltered one.
    #[test]
    fn session_picker_types_to_filter_then_resumes() {
        let choices = vec![
            crate::ui::session_picker::SessionChoice::new("s-1", "fix the build", 5),
            crate::ui::session_picker::SessionChoice::new("s-2", "git bisect", 9),
        ];
        let mut overlay = OverlayState::session_picker(
            crate::ui::session_picker::SessionPickerState::new(choices, None),
        );
        for character in "bisect".chars() {
            assert_eq!(
                overlay.handle_key(Key::Char(character)),
                OverlayAction::Noop
            );
        }
        assert_eq!(
            overlay.handle_key(Key::Enter),
            OverlayAction::CloseAndEmit(UiEffect::ResumeSession {
                id: "s-2".to_string()
            })
        );
    }

    fn permissions_overlay() -> OverlayState {
        use crate::ui::permissions_picker::{GrantChoice, PermissionsPickerState};
        OverlayState::permissions_picker(PermissionsPickerState::new(vec![
            GrantChoice::new("7", "bash", "cargo test", true, None, "7h 58m"),
            GrantChoice::new("9", "bash", "npm run build", true, None, "2h 10m"),
        ]))
    }

    /// Enter revokes and the overlay stays open — `Emit`, not `CloseAndEmit`.
    /// Revoking is usually a batch, and reopening the list after each one would
    /// make the common case the tedious one.
    #[test]
    fn permissions_enter_revokes_the_selection_without_closing() {
        let mut overlay = permissions_overlay();
        assert_eq!(
            overlay.handle_key(Key::Enter),
            OverlayAction::Emit(UiEffect::RevokeGrant {
                id: "7".to_string()
            })
        );

        assert_eq!(overlay.handle_key(Key::Down), OverlayAction::Noop);
        assert_eq!(
            overlay.handle_key(Key::Enter),
            OverlayAction::Emit(UiEffect::RevokeGrant {
                id: "9".to_string()
            })
        );
    }

    /// Typing filters, so Enter revokes the row the user can see rather than
    /// the top of the unfiltered list. Driven through `handle_key` because the
    /// question is what the key handler does with the filter, not whether the
    /// picker can filter.
    #[test]
    fn permissions_types_to_filter_then_revokes_the_visible_row() {
        let mut overlay = permissions_overlay();
        for character in "npm".chars() {
            assert_eq!(
                overlay.handle_key(Key::Char(character)),
                OverlayAction::Noop
            );
        }
        assert_eq!(
            overlay.handle_key(Key::Enter),
            OverlayAction::Emit(UiEffect::RevokeGrant {
                id: "9".to_string()
            })
        );
    }

    /// A filter that matches nothing must revoke nothing, rather than falling
    /// back to a row the user cannot see.
    #[test]
    fn permissions_enter_with_no_match_revokes_nothing() {
        let mut overlay = permissions_overlay();
        for character in "zzz".chars() {
            overlay.handle_key(Key::Char(character));
        }
        assert_eq!(overlay.handle_key(Key::Enter), OverlayAction::Noop);
    }

    #[test]
    fn permissions_esc_closes_without_revoking() {
        assert_eq!(
            permissions_overlay().handle_key(Key::Esc),
            OverlayAction::Close
        );
    }

    #[test]
    fn session_picker_enter_with_no_match_navigates_but_selects_nothing() {
        let mut overlay =
            OverlayState::session_picker(crate::ui::session_picker::SessionPickerState::new(
                vec![crate::ui::session_picker::SessionChoice::new("s-1", "x", 1)],
                None,
            ));
        // Move off the only row, then filter it away entirely.
        assert_eq!(overlay.handle_key(Key::Down), OverlayAction::Noop);
        for character in "zzz".chars() {
            overlay.handle_key(Key::Char(character));
        }
        assert_eq!(overlay.handle_key(Key::Enter), OverlayAction::Noop);
    }
}
