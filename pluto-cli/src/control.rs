//! Neutral driver -> UI intent contract.
//!
//! A driver (the real engine's `run_loop` or a mock engine) sends these
//! intents into the UI loop. Owning the type here — outside both the mock
//! module and the UI module — keeps `main.rs`'s event loop from naming any
//! mock-specific type.

use crate::ui::contract;
use crate::ui::contract::PromptDispatch;
use crate::ui::permissions_picker::GrantChoice;
use crate::ui::session_picker::SessionChoice;

/// An intent a driver sends into the UI loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiCommand {
    /// Submit a prompt. `dispatch` declares whether the driver already sent it
    /// to the agent runner (mock engines pre-submit) or delegates submission to
    /// the UI effect executor.
    Prompt {
        text: String,
        dispatch: PromptDispatch,
    },
    Cancel,
    Quit,
    /// A `/provider add` flow finished. `Ok` carries the transcript summary,
    /// `Err` the reason the overlay should show so the user can correct it.
    ///
    /// Routed as a command rather than mutating the screen from the effect
    /// executor: effects take `&Screen` and may not write to the model. The
    /// engine`s model-switch acknowledgement takes the same path, for the same
    /// reason. Neither variant carries the key.
    ProviderSetupFinished(Result<String, String>),
    /// The `/resume` flow: the runner's history listing, flattened to
    /// UI-facing session rows. See `contract::UiCommand::ResumePicker`.
    ResumePicker(Vec<SessionChoice>),
    /// The `/permissions` flow: this workspace's persisted grants, flattened to
    /// UI-facing rows. See `contract::UiCommand::PermissionsPicker`.
    PermissionsPicker(Vec<GrantChoice>),
    /// One grant was revoked in the store. See `contract::UiCommand::GrantRevoked`.
    GrantRevoked(String),
}

impl From<UiCommand> for contract::UiCommand {
    fn from(command: UiCommand) -> Self {
        match command {
            UiCommand::Prompt { text, dispatch } => Self::Prompt { text, dispatch },
            UiCommand::Cancel => Self::Cancel,
            UiCommand::Quit => Self::Quit,
            UiCommand::ProviderSetupFinished(outcome) => Self::ProviderSetupFinished(outcome),
            UiCommand::ResumePicker(sessions) => Self::ResumePicker(sessions),
            UiCommand::PermissionsPicker(grants) => Self::PermissionsPicker(grants),
            UiCommand::GrantRevoked(id) => Self::GrantRevoked(id),
        }
    }
}
