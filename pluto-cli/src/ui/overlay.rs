//! The small, statically-registered overlay host owned by [`Screen`](crate::ui::model::Screen).
//!
//! An overlay owns its transient state and key behavior. The host only applies
//! the lifecycle action, which keeps modal input ahead of approval, composer,
//! and palette handling without introducing a dynamic component registry.

use crate::ui::agent_picker::AgentPickerState;
use crate::ui::contract::{Key, UiEffect};
use crate::ui::model_picker::ModelPickerState;
use crate::ui::permissions_picker::PermissionsPickerState;
use crate::ui::plan::PlanHandoffState;
use crate::ui::provider_setup::{ProviderSetupState, SetupStep};
use crate::ui::session_picker::SessionPickerState;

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
    PlanHandoff(PlanHandoffState),
}

/// Lifecycle result produced by an overlay key handler.
#[derive(Debug, Clone, PartialEq)]
pub enum OverlayAction {
    Noop,
    Close,
    Emit(UiEffect),
    CloseAndEmit(UiEffect),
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

    pub fn model_picker_ref(&self) -> Option<&ModelPickerState> {
        match self {
            Self::ModelPicker(picker) => Some(picker),
            Self::AgentPicker(_)
            | Self::ProviderSetup(_)
            | Self::SessionPicker(_)
            | Self::PermissionsPicker(_)
            | Self::PlanHandoff(_) => None,
        }
    }

    pub fn agent_picker_ref(&self) -> Option<&AgentPickerState> {
        match self {
            Self::AgentPicker(picker) => Some(picker),
            Self::ModelPicker(_)
            | Self::ProviderSetup(_)
            | Self::SessionPicker(_)
            | Self::PermissionsPicker(_)
            | Self::PlanHandoff(_) => None,
        }
    }

    pub fn provider_setup_ref(&self) -> Option<&ProviderSetupState> {
        match self {
            Self::ProviderSetup(state) => Some(state),
            Self::ModelPicker(_)
            | Self::AgentPicker(_)
            | Self::SessionPicker(_)
            | Self::PermissionsPicker(_)
            | Self::PlanHandoff(_) => None,
        }
    }

    pub fn provider_setup_mut(&mut self) -> Option<&mut ProviderSetupState> {
        match self {
            Self::ProviderSetup(state) => Some(state),
            Self::ModelPicker(_)
            | Self::AgentPicker(_)
            | Self::SessionPicker(_)
            | Self::PermissionsPicker(_)
            | Self::PlanHandoff(_) => None,
        }
    }

    pub fn session_picker_ref(&self) -> Option<&SessionPickerState> {
        match self {
            Self::SessionPicker(picker) => Some(picker),
            Self::ModelPicker(_)
            | Self::AgentPicker(_)
            | Self::ProviderSetup(_)
            | Self::PermissionsPicker(_)
            | Self::PlanHandoff(_) => None,
        }
    }

    pub fn permissions_picker_ref(&self) -> Option<&PermissionsPickerState> {
        match self {
            Self::PermissionsPicker(picker) => Some(picker),
            Self::ModelPicker(_)
            | Self::AgentPicker(_)
            | Self::ProviderSetup(_)
            | Self::SessionPicker(_)
            | Self::PlanHandoff(_) => None,
        }
    }

    pub fn permissions_picker_mut(&mut self) -> Option<&mut PermissionsPickerState> {
        match self {
            Self::PermissionsPicker(picker) => Some(picker),
            Self::ModelPicker(_)
            | Self::AgentPicker(_)
            | Self::ProviderSetup(_)
            | Self::SessionPicker(_)
            | Self::PlanHandoff(_) => None,
        }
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
                // Alt+S *saves*; Enter usually does not. Choosing a model is
                // an experiment far more often than it is a change of default,
                // and the preference writer rewrites `config.toml` wholesale
                // without preserving comments — so making the common key the
                // persisting one meant trying three models cost the user the
                // formatting of a file they hand-authored.
                //
                // The exception is a session that has no model at all, where
                // Enter saves: there is no default to protect, and not saving
                // reopens this picker on every launch forever.
                Key::Alt('s') | Key::Alt('S') => picker
                    .selection(true)
                    .map(model_switch_action)
                    .unwrap_or(OverlayAction::Noop),
                Key::Enter => picker
                    .selection(picker.persists_on_enter())
                    .map(model_switch_action)
                    .unwrap_or(OverlayAction::Noop),
                Key::Ctrl(_) | Key::ShiftUp | Key::ShiftDown | Key::Noop => OverlayAction::Noop,
                Key::Alt(_) => OverlayAction::Noop,
            },
            Self::AgentPicker(picker) => match key {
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
                Key::Enter => picker
                    .selection()
                    .map(|name| {
                        OverlayAction::CloseAndEmit(UiEffect::RequestAgentSwitch {
                            name,
                            persist: true,
                        })
                    })
                    .unwrap_or(OverlayAction::Noop),
                // Agents have no provider tabs and no effort axis, so these
                // keys have nothing to mean here. Enumerated rather than
                // caught, so a new `Key` variant surfaces as a decision.
                Key::Tab
                | Key::BackTab
                | Key::Left
                | Key::Right
                | Key::ShiftUp
                | Key::ShiftDown
                | Key::Ctrl(_)
                | Key::Alt(_)
                | Key::Noop => OverlayAction::Noop,
            },
            Self::SessionPicker(picker) => match key {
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
                // Resuming the currently-open session is allowed: it is a
                // recollect, and refusing it makes every other row's contract
                // harder to state ("all rows before this one are safe to
                // enter"). An empty or fully filtered list selects nothing.
                Key::Enter => picker
                    .selection()
                    .map(|id| OverlayAction::CloseAndEmit(UiEffect::ResumeSession { id }))
                    .unwrap_or(OverlayAction::Noop),
                // Enumerated rather than caught: the session list has no tabs
                // and no effort axis, so these keys have nothing to mean here,
                // and a new `Key` variant should surface as a decision.
                Key::Tab
                | Key::BackTab
                | Key::Left
                | Key::Right
                | Key::ShiftUp
                | Key::ShiftDown
                | Key::Ctrl(_)
                | Key::Alt(_)
                | Key::Noop => OverlayAction::Noop,
            },
            Self::PermissionsPicker(picker) => match key {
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
                // Enter revokes rather than selects, and the overlay stays
                // open: revoking is usually done in a batch, and reopening the
                // list after each one would make the common case the tedious
                // one. The row disappears when the store confirms, so a failed
                // revocation cannot look like a successful one.
                //
                // Enter carries this because search owns every printable
                // character; a `d`-to-delete binding would be swallowed by the
                // filter. The hint line says "revoke" for the same reason.
                Key::Enter => picker
                    .selection()
                    .map(|id| OverlayAction::Emit(UiEffect::RevokeGrant { id }))
                    .unwrap_or(OverlayAction::Noop),
                // Enumerated rather than caught, so a new `Key` variant
                // surfaces as a decision rather than silently becoming a
                // revocation.
                Key::Tab
                | Key::BackTab
                | Key::Left
                | Key::Right
                | Key::ShiftUp
                | Key::ShiftDown
                | Key::Ctrl(_)
                | Key::Alt(_)
                | Key::Noop => OverlayAction::Noop,
            },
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
                | Key::Noop => OverlayAction::Noop,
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
                | Key::Noop
                | Key::Char(_) => OverlayAction::Noop,
            },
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
    use pluto_engine::config::ModelDescriptor;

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

    /// Enter must *consult* the picker's mode, not assume one.
    ///
    /// Asserted through `handle_key` rather than by calling
    /// `selection(persists_on_enter())` directly: a test that passes the flag
    /// in itself proves only that the flag round-trips, and still passes when
    /// the key handler ignores it — which is exactly the defect that shipped
    /// a first run whose model choice was never written to `config.toml`.
    #[test]
    fn enter_persists_the_first_model_and_not_a_later_switch() {
        assert_eq!(
            picker_over("").handle_key(Key::Enter),
            OverlayAction::CloseAndEmit(UiEffect::RequestModelSwitch {
                id: "openrouter/model".to_string(),
                reasoning_effort: None,
                persist: true,
            }),
            "with no model configured there is no default to protect, so Enter saves"
        );
        assert_eq!(
            picker_over("openrouter/model").handle_key(Key::Enter),
            OverlayAction::CloseAndEmit(UiEffect::RequestModelSwitch {
                id: "openrouter/model".to_string(),
                reasoning_effort: None,
                persist: false,
            }),
            "with a model already set, Enter stays session-only"
        );
        // Alt+S saves either way.
        assert_eq!(
            picker_over("openrouter/model").handle_key(Key::Alt('s')),
            OverlayAction::CloseAndEmit(UiEffect::RequestModelSwitch {
                id: "openrouter/model".to_string(),
                reasoning_effort: None,
                persist: true,
            })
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
            GrantChoice::new("7", "bash", "cargo test", true, "no sandbox", "7h 58m"),
            GrantChoice::new("9", "bash", "npm run build", true, "no sandbox", "2h 10m"),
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
