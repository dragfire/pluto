//! Turn-sensitive command admission used by palette selection and pickers.
//!
//! The registry owns command descriptions; this module owns the small policy
//! that classifies a description against the current turn phase. Keeping the
//! identity matching here prevents the palette and dispatch surfaces from
//! growing separate lists of commands with special admission rules.

use super::{
    AGENT_SELECT_COMMAND, CLEAR_COMMAND, CommandAvailability, PROVIDER_ADD_COMMAND, RESUME_COMMAND,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AvailabilityFacts {
    busy: bool,
    cancelling: bool,
}

impl AvailabilityFacts {
    pub(crate) const fn new(busy: bool, cancelling: bool) -> Self {
        Self { busy, cancelling }
    }
}

pub(crate) fn classify(command_id: &str, facts: AvailabilityFacts) -> CommandAvailability {
    // Only commands that would tear the turn out from under an in-flight
    // cancellation are refused while it finishes. Other commands remain
    // usable so the UI does not look frozen during cancellation.
    let turn_destructive = matches!(
        command_id,
        CLEAR_COMMAND | PROVIDER_ADD_COMMAND | RESUME_COMMAND
    );
    if facts.cancelling && turn_destructive {
        return CommandAvailability::Refused(super::AvailabilityReason::CancellationInProgress);
    }
    if !facts.busy {
        return CommandAvailability::Available;
    }
    match command_id {
        AGENT_SELECT_COMMAND => {
            CommandAvailability::Deferred(super::AvailabilityReason::AgentSwitchWaitsForTurn)
        }
        CLEAR_COMMAND | PROVIDER_ADD_COMMAND | RESUME_COMMAND => {
            CommandAvailability::Refused(super::AvailabilityReason::TurnInProgress)
        }
        _ => CommandAvailability::Available,
    }
}
