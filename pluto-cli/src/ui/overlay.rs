//! The small, statically-registered overlay host owned by [`Screen`](crate::ui::model::Screen).
//!
//! An overlay owns its transient state and key behavior. The host only applies
//! the lifecycle action, which keeps modal input ahead of approval, composer,
//! and palette handling without introducing a dynamic component registry.

use crate::ui::agent_picker::AgentPickerState;
use crate::ui::contract::{Key, UiEffect};
use crate::ui::model_picker::ModelPickerState;
use crate::ui::render::FramePresentation;

/// The currently active overlay.
///
/// Adding an overlay is intentionally explicit: add its state, view, and key
/// handling here, then register its view in the layout match. That keeps the
/// reducer and renderer independent of the overlay's identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayState {
    ModelPicker(ModelPickerState),
    AgentPicker(AgentPickerState),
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

    pub fn model_picker_ref(&self) -> Option<&ModelPickerState> {
        match self {
            Self::ModelPicker(picker) => Some(picker),
            Self::AgentPicker(_) => None,
        }
    }

    pub fn agent_picker_ref(&self) -> Option<&AgentPickerState> {
        match self {
            Self::AgentPicker(picker) => Some(picker),
            Self::ModelPicker(_) => None,
        }
    }

    /// Describe how this overlay participates in the terminal frame.
    ///
    /// The model picker is a volatile live-region panel. Future overlays that
    /// genuinely own the viewport can return `Fullscreen` here without making
    /// the renderer aware of their identity.
    pub fn presentation(&self) -> FramePresentation {
        match self {
            Self::ModelPicker(_) | Self::AgentPicker(_) => FramePresentation::Inline,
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
                Key::Alt('s') | Key::Alt('S') => picker
                    .selection(false)
                    .map(model_switch_action)
                    .unwrap_or(OverlayAction::Noop),
                Key::Enter => picker
                    .selection(true)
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
        }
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
        }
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
}
