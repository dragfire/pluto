//! The conversation list for delegated children.

use pluto_engine::identity::SubagentId;
use std::fmt;

use crate::ui::contract::{SubagentActionKind, SubagentActionRequestId};

#[derive(Clone, PartialEq, Eq)]
pub struct SubagentPickerState {
    selected_session_id: Option<String>,
    editing: Option<SubagentDraft>,
    pending: Option<PendingSubagentAction>,
    notice: Option<SubagentPickerNotice>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SubagentPickerNotice {
    General(String),
    FollowUpStarted {
        message: String,
        source_id: SubagentId,
    },
}

impl SubagentPickerNotice {
    fn text(&self) -> &str {
        match self {
            Self::General(message) | Self::FollowUpStarted { message, .. } => message,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct SubagentDraft {
    pub(crate) target_id: SubagentId,
    pub(crate) ordinal: u16,
    pub(crate) kind: SubagentActionKind,
    pub(crate) text: String,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PendingSubagentAction {
    pub(crate) request: SubagentActionRequestId,
    pub(crate) target_id: SubagentId,
    pub(crate) ordinal: u16,
    pub(crate) kind: SubagentActionKind,
    pub(crate) draft: String,
}

impl fmt::Debug for SubagentPickerState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SubagentPickerState")
            .field("selected_session_id", &self.selected_session_id)
            .field("editing", &self.editing)
            .field("pending", &self.pending)
            .field("notice", &self.notice)
            .finish()
    }
}

impl fmt::Debug for SubagentDraft {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SubagentDraft")
            .field("target_id", &self.target_id)
            .field("ordinal", &self.ordinal)
            .field("kind", &self.kind)
            .field("text_chars", &self.text.chars().count())
            .finish()
    }
}

impl fmt::Debug for PendingSubagentAction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PendingSubagentAction")
            .field("request", &self.request)
            .field("target_id", &self.target_id)
            .field("ordinal", &self.ordinal)
            .field("kind", &self.kind)
            .field("draft_chars", &self.draft.chars().count())
            .finish()
    }
}

impl SubagentPickerState {
    pub(crate) fn new(selected_session_id: Option<String>) -> Self {
        Self {
            selected_session_id,
            editing: None,
            pending: None,
            notice: None,
        }
    }

    pub(crate) fn selected_session_id(&self) -> Option<&str> {
        self.selected_session_id.as_deref()
    }

    pub(crate) fn select_session(&mut self, session_id: Option<String>) {
        self.selected_session_id = session_id;
        self.notice = None;
    }

    pub(crate) fn editing(&self) -> Option<&SubagentDraft> {
        self.editing.as_ref()
    }

    pub(crate) fn pending(&self) -> Option<&PendingSubagentAction> {
        self.pending.as_ref()
    }

    pub(crate) fn notice(&self) -> Option<&str> {
        self.notice.as_ref().map(SubagentPickerNotice::text)
    }

    pub(crate) fn begin_edit(&mut self, draft: SubagentDraft) {
        self.notice = None;
        self.editing = Some(draft);
    }

    pub(crate) fn cancel_edit(&mut self) {
        self.editing = None;
        self.notice = None;
    }

    pub(crate) fn push_char(&mut self, character: char) {
        let Some(draft) = self.editing.as_mut() else {
            return;
        };
        if character == '\n' || character == '\t' {
            draft.text.push(character);
        } else if character.is_control() {
            return;
        } else {
            draft.text.push(character);
        }
        self.notice = None;
    }

    pub(crate) fn pop_char(&mut self) {
        if let Some(draft) = self.editing.as_mut() {
            draft.text.pop();
            self.notice = None;
        }
    }

    pub(crate) fn take_edit(&mut self) -> Option<SubagentDraft> {
        self.editing.take()
    }

    pub(crate) fn set_pending(&mut self, pending: PendingSubagentAction) {
        self.editing = None;
        self.notice = None;
        self.pending = Some(pending);
    }

    pub(crate) fn finish_action(
        &mut self,
        request: SubagentActionRequestId,
        result: Result<(), String>,
        continuation_finished: bool,
    ) -> bool {
        let Some(pending) = self.pending.as_ref() else {
            return false;
        };
        if pending.request != request {
            return false;
        }
        let Some(pending) = self.pending.take() else {
            return false;
        };
        match result {
            Ok(()) => {
                self.notice = match pending.kind {
                    SubagentActionKind::Message => Some(SubagentPickerNotice::General(format!(
                        "Message sent to #{}.",
                        pending.ordinal
                    ))),
                    SubagentActionKind::Cancel => Some(SubagentPickerNotice::General(format!(
                        "Interrupt requested for #{}.",
                        pending.ordinal
                    ))),
                    SubagentActionKind::FollowUp if continuation_finished => None,
                    SubagentActionKind::FollowUp => Some(SubagentPickerNotice::FollowUpStarted {
                        message: format!("Follow-up started for #{}.", pending.ordinal),
                        source_id: pending.target_id,
                    }),
                };
            }
            Err(reason) => {
                self.notice = Some(SubagentPickerNotice::General(reason));
                if matches!(
                    pending.kind,
                    SubagentActionKind::Message | SubagentActionKind::FollowUp
                ) {
                    self.editing = Some(SubagentDraft {
                        target_id: pending.target_id,
                        ordinal: pending.ordinal,
                        kind: pending.kind,
                        text: pending.draft,
                    });
                }
            }
        }
        true
    }

    pub(crate) fn fail_before_dispatch(
        &mut self,
        draft: Option<SubagentDraft>,
        reason: impl Into<String>,
    ) {
        self.notice = Some(SubagentPickerNotice::General(reason.into()));
        self.editing = draft;
    }

    pub(crate) fn fail_cancel(&mut self, reason: impl Into<String>) {
        self.notice = Some(SubagentPickerNotice::General(reason.into()));
    }

    pub(crate) fn clear_finished_follow_up(&mut self, source_id: &SubagentId) {
        let is_matching_follow_up = matches!(
            self.notice.as_ref(),
            Some(SubagentPickerNotice::FollowUpStarted {
                source_id: notice_source_id,
                ..
            }) if notice_source_id == source_id
        );
        if is_matching_follow_up {
            self.notice = None;
        }
    }

    pub(crate) fn follow_up_source_id(&self) -> Option<&SubagentId> {
        match self.notice.as_ref() {
            Some(SubagentPickerNotice::FollowUpStarted { source_id, .. }) => Some(source_id),
            Some(SubagentPickerNotice::General(_)) | None => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{PendingSubagentAction, SubagentDraft, SubagentPickerState};
    use crate::ui::contract::{SubagentActionKind, SubagentActionRequestId};
    use pluto_engine::identity::SubagentId;

    fn id(value: u8) -> SubagentId {
        SubagentId::try_from(format!("sa_{value:032x}")).expect("valid subagent id")
    }

    #[test]
    fn failed_send_keeps_the_pinned_target_and_draft() {
        let target_id = id(3);
        let mut picker = SubagentPickerState::new(Some("child-session".into()));
        picker.set_pending(PendingSubagentAction {
            request: SubagentActionRequestId::from_raw(4),
            target_id: target_id.clone(),
            ordinal: 3,
            kind: SubagentActionKind::Message,
            draft: "please recheck".into(),
        });

        assert!(picker.finish_action(
            SubagentActionRequestId::from_raw(4),
            Err("child finished".into()),
            false,
        ));
        let draft = picker.editing().expect("failed send preserves the editor");
        assert_eq!(draft.target_id, target_id);
        assert_eq!(draft.text, "please recheck");
        assert_eq!(picker.notice(), Some("child finished"));
    }

    #[test]
    fn a_stale_action_result_does_not_change_the_picker() {
        let mut picker = SubagentPickerState::new(None);
        picker.begin_edit(SubagentDraft {
            target_id: id(1),
            ordinal: 1,
            kind: SubagentActionKind::Message,
            text: "draft".into(),
        });
        picker.set_pending(PendingSubagentAction {
            request: SubagentActionRequestId::from_raw(9),
            target_id: id(1),
            ordinal: 1,
            kind: SubagentActionKind::Message,
            draft: "draft".into(),
        });

        assert!(!picker.finish_action(SubagentActionRequestId::from_raw(8), Ok(()), false));
        assert!(picker.pending().is_some());
    }

    #[test]
    fn finished_follow_up_clears_only_its_matching_start_notice() {
        let mut picker = SubagentPickerState::new(None);
        picker.set_pending(PendingSubagentAction {
            request: SubagentActionRequestId::from_raw(10),
            target_id: id(1),
            ordinal: 1,
            kind: SubagentActionKind::FollowUp,
            draft: "continue the review".into(),
        });
        assert!(picker.finish_action(SubagentActionRequestId::from_raw(10), Ok(()), false));
        assert_eq!(picker.notice(), Some("Follow-up started for #1."));

        picker.clear_finished_follow_up(&id(2));
        assert_eq!(picker.notice(), Some("Follow-up started for #1."));

        picker.clear_finished_follow_up(&id(1));
        assert_eq!(picker.notice(), None);
    }

    #[test]
    fn finishing_a_follow_up_before_its_ack_skips_the_start_notice() {
        let mut picker = SubagentPickerState::new(None);
        picker.set_pending(PendingSubagentAction {
            request: SubagentActionRequestId::from_raw(11),
            target_id: id(2),
            ordinal: 2,
            kind: SubagentActionKind::FollowUp,
            draft: "continue".into(),
        });

        assert!(picker.finish_action(SubagentActionRequestId::from_raw(11), Ok(()), true));
        assert_eq!(picker.notice(), None);
    }

    #[test]
    fn unrelated_notice_survives_terminal_follow_up_events() {
        let mut picker = SubagentPickerState::new(None);
        picker.fail_cancel("A message could not be sent.");

        picker.clear_finished_follow_up(&id(1));

        assert_eq!(picker.notice(), Some("A message could not be sent."));
    }

    #[test]
    fn message_and_cancel_acknowledgements_survive_follow_up_completion() {
        for (kind, expected) in [
            (SubagentActionKind::Message, "Message sent to #1."),
            (SubagentActionKind::Cancel, "Interrupt requested for #1."),
        ] {
            let target_id = id(1);
            let mut picker = SubagentPickerState::new(None);
            picker.set_pending(PendingSubagentAction {
                request: SubagentActionRequestId::from_raw(12),
                target_id: target_id.clone(),
                ordinal: 1,
                kind,
                draft: String::new(),
            });
            assert!(picker.finish_action(SubagentActionRequestId::from_raw(12), Ok(()), false));

            picker.clear_finished_follow_up(&target_id);

            assert_eq!(picker.notice(), Some(expected));
        }
    }
}
