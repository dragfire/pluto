//! Keeps keys that were meant for something else from answering an approval.

use std::time::{Duration, Instant};

use crate::ui::contract::{Key, UiEvent};
use crate::ui::modal::approval::ApprovalState;
use crate::ui::modal::{Modal, ModalStack};
use pluto_engine::identity::SubagentId;

/// How long an approval prompt is on the screen before it takes keys.
pub(super) const HOLD: Duration = Duration::from_millis(500);

/// Since when the prompt in front has been on the screen.
#[derive(Debug, Default)]
pub(super) struct ApprovalKeys {
    shown: Option<Shown>,
}

#[derive(Debug)]
struct Shown {
    requester: Option<SubagentId>,
    request_id: String,
    /// The steps of a request look alike and follow each other at once.
    step: (usize, usize),
    since: Instant,
}

impl Shown {
    fn is(&self, approval: &ApprovalState) -> bool {
        self.requester.as_ref() == approval.subagent_id()
            && self.request_id == approval.request_id()
            && self.step == approval.step()
    }
}

impl ApprovalKeys {
    /// Call after every frame that reached the terminal.
    pub(super) fn drawn(&mut self, modals: &ModalStack, now: Instant) {
        let Some(Modal::Approval(approval)) = modals.top() else {
            self.shown = None;
            return;
        };
        if !self.shown.as_ref().is_some_and(|shown| shown.is(approval)) {
            self.shown = Some(Shown {
                requester: approval.subagent_id().cloned(),
                request_id: approval.request_id().to_string(),
                step: approval.step(),
                since: now,
            });
        }
    }

    /// Whether `event` comes too early to be an answer to the prompt in front.
    ///
    /// Esc and Ctrl+C always pass: neither can allow anything.
    pub(super) fn holds_back(&self, event: &UiEvent, modals: &ModalStack, now: Instant) -> bool {
        let Some(Modal::Approval(approval)) = modals.top() else {
            return false;
        };
        let UiEvent::Key(key) = event else {
            return false;
        };
        if matches!(key, Key::Esc | Key::Ctrl('c')) {
            return false;
        }
        !self.shown.as_ref().is_some_and(|shown| {
            shown.is(approval) && now.saturating_duration_since(shown.since) >= HOLD
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::modal::approval::{ApprovalProgress, ApprovalSource};
    use pluto_engine::agent::ApprovalCall;
    use pluto_engine::history::MessageId;
    use pluto_engine::tools::ApprovalReason;

    fn root() -> ApprovalSource {
        ApprovalSource::Root {
            issuing_message_id: MessageId::from(1),
        }
    }

    fn prompt(source: ApprovalSource, request_id: &str) -> ModalStack {
        let call = ApprovalCall::new("call", "bash", "{}", ApprovalReason::ExplicitHostRequest);
        let mut modals = ModalStack::default();
        modals.set_approval(ApprovalState::new(
            source,
            request_id.to_string(),
            vec![call],
        ));
        modals
    }

    fn held(keys: &ApprovalKeys, key: Key, modals: &ModalStack, now: Instant) -> bool {
        keys.holds_back(&UiEvent::Key(key), modals, now)
    }

    #[test]
    fn a_prompt_takes_keys_once_it_was_on_the_screen_long_enough() {
        let start = Instant::now();
        let modals = prompt(root(), "a");
        let mut keys = ApprovalKeys::default();
        assert!(held(&keys, Key::Enter, &modals, start + HOLD * 9), "unseen");

        keys.drawn(&modals, start);
        // A redraw of the same prompt does not start the wait again.
        keys.drawn(&modals, start + HOLD / 2);
        let early = start + HOLD - Duration::from_millis(1);
        for key in [Key::Enter, Key::Char('1'), Key::Char('y'), Key::Down] {
            assert!(held(&keys, key, &modals, early), "{key:?}");
            assert!(!held(&keys, key, &modals, start + HOLD), "{key:?}");
        }
        for key in [Key::Esc, Key::Ctrl('c')] {
            assert!(!held(&keys, key, &modals, start), "{key:?}");
        }
    }

    #[test]
    fn each_prompt_that_comes_to_the_front_waits_for_itself() {
        let child = ApprovalSource::Subagent(SubagentId::generate().unwrap());
        let first = prompt(root(), "a");
        let start = Instant::now();
        let later = start + HOLD;
        for next in [prompt(root(), "b"), prompt(child, "a")] {
            let mut keys = ApprovalKeys::default();
            keys.drawn(&first, start);
            assert!(held(&keys, Key::Enter, &next, later), "not drawn yet");
            keys.drawn(&next, later);
            assert!(held(&keys, Key::Enter, &next, later));
            assert!(!held(&keys, Key::Enter, &next, later + HOLD));

            keys.drawn(&first, later + HOLD);
            assert!(held(&keys, Key::Enter, &first, later + HOLD), "covered");
        }
    }

    #[test]
    fn the_next_step_of_a_request_waits_for_itself() {
        let calls = ["one", "two"]
            .map(|id| ApprovalCall::new(id, "mcp__docs__find", "{}", ApprovalReason::McpToolCall));
        let first = ApprovalState::new(root(), "a".to_string(), calls.into());
        let ApprovalProgress::NextStep(second) = first.clone().resolve() else {
            panic!("the second call has no step of its own");
        };
        let [first, second] = [first, second].map(|approval| {
            let mut modals = ModalStack::default();
            modals.set_approval(approval);
            modals
        });
        let start = Instant::now();
        let later = start + HOLD;
        let mut keys = ApprovalKeys::default();
        keys.drawn(&first, start);
        assert!(!held(&keys, Key::Enter, &first, later));
        assert!(held(&keys, Key::Enter, &second, later), "not drawn yet");
        keys.drawn(&second, later);
        assert!(held(&keys, Key::Enter, &second, later));
        assert!(!held(&keys, Key::Enter, &second, later + HOLD));
    }

    #[test]
    fn nothing_is_held_back_without_a_prompt() {
        let now = Instant::now();
        let keys = ApprovalKeys::default();
        assert!(!held(&keys, Key::Enter, &ModalStack::default(), now));
        let paste = UiEvent::Paste("1".to_string());
        assert!(!keys.holds_back(&paste, &prompt(root(), "a"), now));
    }
}
