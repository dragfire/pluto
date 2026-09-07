//! Composer and palette transitions that coordinate with the screen.

use crate::ui::command::{
    AGENT_SELECT_COMMAND, CommandRegistry, MODEL_SELECT_COMMAND, PROVIDER_ADD_COMMAND,
    STATUSLINE_COMMAND,
};
use crate::ui::screen::composer::PaletteEnter;
use pluto_engine::agent::{SteerId, SteerRejection, SteerRequest};

use super::Screen;
use super::statusline::UiLayout;
use super::turn::BusyState;
use crate::ui::transcript::LiveContent;

impl Screen {
    pub fn statusline_reorder(&mut self, delta: isize) {
        let Some(selected) = self.composer.palette_selected_mut() else {
            return;
        };
        self.statusline.move_entry(selected, delta);
    }
    pub fn statusline_commit(&mut self) {
        self.statusline.commit();
        self.composer.clear_input_and_dismiss();
    }

    pub fn statusline_cancel(&mut self) {
        self.statusline.cancel_edit();
        self.composer.clear_input_and_dismiss();
    }

    pub fn open_statusline_editor(&mut self) {
        self.statusline.open_edit();
        self.composer.open_statusline_palette();
    }

    /// Close the palette. No-op when already closed.
    pub fn palette_dismiss(&mut self) {
        self.statusline.cancel_edit();
        self.composer.reset_browsing();
        self.composer.dismiss_palette();
    }

    pub fn palette_enter_with_registry(&mut self, registry: &CommandRegistry) -> bool {
        let Some(action) = self.composer.enter_palette(registry) else {
            return false;
        };
        match action {
            PaletteEnter::Opened => true,
            PaletteEnter::Command(command) => {
                if command.as_str() == STATUSLINE_COMMAND {
                    self.statusline.open_edit();
                    self.composer.open_statusline_palette();
                    return true;
                }
                if command.as_str() == MODEL_SELECT_COMMAND {
                    self.open_model_picker();
                    return true;
                }
                if command.as_str() == AGENT_SELECT_COMMAND {
                    self.open_agent_picker();
                    return true;
                }
                if command.as_str() == PROVIDER_ADD_COMMAND {
                    self.open_provider_setup();
                    return true;
                }
                self.composer.open_argument_palette(registry, command)
            }
        }
    }

    pub fn set_layout(&mut self, layout: UiLayout) -> bool {
        if self.statusline.set_layout(layout) {
            self.cement_session_update(format!("Layout changed to {}", layout.label()));
            true
        } else {
            false
        }
    }

    pub fn submit_input(&mut self) -> Option<String> {
        // Refuse outside `Idle`: a submission while `Busy` races the live
        // turn and one while `Cancelling` races the still-live old task
        // (`transition`'s `AwaitingLlm` arm silently drops an unexpected
        // start rather than rejecting it).
        if !matches!(self.turn.busy(), BusyState::Idle) {
            return None;
        }
        let input = self.composer.take_submitted()?;
        self.composer.close_palette();
        self.turn.begin_turn();
        let detail = Some(self.selection.spinner_detail());
        self.transcript.cement(LiveContent::Echo(input.clone()));
        self.transcript.replace_live(LiveContent::Spinner {
            label: "Thinking".to_string(),
            detail,
        });
        Some(input)
    }

    pub(crate) fn submit_steer(&mut self) -> Option<SteerRequest> {
        if !matches!(self.turn.busy(), BusyState::Busy) {
            return None;
        }
        let request = self.composer.accept_steer()?;
        self.composer.close_palette();
        Some(request)
    }

    pub(crate) fn apply_steer(&mut self, id: &SteerId) {
        let Some(text) = self.composer.settle_steer(id) else {
            return;
        };
        self.transcript.settle_and_cement();
        self.transcript.cement(LiveContent::Echo(text));
    }

    pub(crate) fn reject_steer(&mut self, id: &SteerId, reason: SteerRejection) {
        self.composer.reject_steer(id, reason);
    }
}
