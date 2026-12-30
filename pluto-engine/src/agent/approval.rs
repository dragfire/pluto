//! What the user may answer when a call needs approval.

use super::protocol::ApprovalDecision;
use crate::tools::ApprovalReason;

/// The answers the user may give, in menu order.
///
/// Frontends build their menus from this alone, and the runner checks every
/// answer against it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalOffer(Vec<ApprovalDecision>);

impl ApprovalOffer {
    fn for_reason(reason: ApprovalReason) -> Self {
        let mut choices = vec![ApprovalDecision::AllowOnce];
        if reason.may_found_rule() {
            choices.extend([
                ApprovalDecision::AllowSession,
                ApprovalDecision::AllowWorkspace,
            ]);
        }
        choices.push(ApprovalDecision::Deny);
        Self(choices)
    }

    /// What one answer covering all of `calls` may be: only a choice that
    /// every one of them offers.
    pub fn common<'a>(calls: impl IntoIterator<Item = &'a ApprovalCall>) -> Self {
        calls
            .into_iter()
            .map(|call| call.offer.clone())
            .reduce(|mut common, offer| {
                common.0.retain(|choice| offer.allows(*choice));
                common
            })
            .unwrap_or_else(|| Self(vec![ApprovalDecision::Deny]))
    }

    pub fn choices(&self) -> impl Iterator<Item = ApprovalDecision> + '_ {
        self.0.iter().copied()
    }

    pub fn allows(&self, decision: ApprovalDecision) -> bool {
        self.0.contains(&decision)
    }
}

/// One call waiting for the user's answer, as a frontend shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalCall {
    pub id: String,
    pub name: String,
    pub args: String,
    pub reason: ApprovalReason,
    /// Private so that it can only come from the reason.
    offer: ApprovalOffer,
}

impl ApprovalCall {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        args: impl Into<String>,
        reason: ApprovalReason,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            args: args.into(),
            reason,
            offer: ApprovalOffer::for_reason(reason),
        }
    }

    pub fn offer(&self) -> &ApprovalOffer {
        &self.offer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ALL_APPROVAL_REASONS;

    fn choices(reasons: &[ApprovalReason]) -> Vec<ApprovalDecision> {
        let calls: Vec<_> = reasons
            .iter()
            .map(|reason| ApprovalCall::new("call", "tool", "{}", *reason))
            .collect();
        ApprovalOffer::common(&calls).choices().collect()
    }

    #[test]
    fn each_reason_offers_its_exact_choices_in_order() {
        use ApprovalDecision::{AllowOnce, AllowSession, AllowWorkspace, Deny};

        for reason in ALL_APPROVAL_REASONS {
            let expected: &[ApprovalDecision] = match reason {
                ApprovalReason::ExplicitHostRequest
                | ApprovalReason::SandboxUnavailable
                | ApprovalReason::ExternalNetworkRequest => {
                    &[AllowOnce, AllowSession, AllowWorkspace, Deny]
                }
                ApprovalReason::McpToolCall
                | ApprovalReason::ExternalFileRead
                | ApprovalReason::ExternalFileWrite => &[AllowOnce, Deny],
            };
            assert_eq!(choices(&[*reason]), expected, "{reason:?}");
        }
    }

    #[test]
    fn one_answer_for_several_calls_offers_only_what_every_call_offers() {
        use ApprovalDecision::{AllowOnce, Deny};

        for reasons in [
            [
                ApprovalReason::SandboxUnavailable,
                ApprovalReason::ExternalFileWrite,
            ],
            [
                ApprovalReason::ExternalFileWrite,
                ApprovalReason::SandboxUnavailable,
            ],
        ] {
            assert_eq!(choices(&reasons), [AllowOnce, Deny], "{reasons:?}");
        }
        assert_eq!(choices(&[]), [Deny]);
    }
}
