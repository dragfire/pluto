//! What the user may answer when a call needs approval.

use std::path::PathBuf;

use super::protocol::ApprovalDecision;
use crate::access::ReadScopeDisplay;
use crate::providers::ToolCall;
use crate::tools::{
    ApprovalReason, CanonicalTarget, ExecutionRequirement, ExternalFilesystemRequest,
    ExternalOperation, ExternalReadGrant, PathArgument,
};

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

    /// `None` if the call needs no approval.
    ///
    /// An external read may also be allowed for the session, but only if the
    /// request says what that would cover and the user gets to see it.
    fn for_requirement(
        requirement: &ExecutionRequirement,
        display: ReadScopeDisplay,
    ) -> Option<Self> {
        let offers_scope = match requirement {
            ExecutionRequirement::ExternalFilesystem(request) => {
                display == ReadScopeDisplay::Shown && request.session_scope().is_some()
            }
            ExecutionRequirement::Sandboxed | ExecutionRequirement::HostApproval(_) => false,
        };
        if offers_scope {
            return Some(Self(vec![
                ApprovalDecision::AllowOnce,
                ApprovalDecision::AllowSession,
                ApprovalDecision::Deny,
            ]));
        }
        requirement.approval_reason().map(Self::for_reason)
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

/// The files an approval prompt is about.
///
/// For display only: nothing turns this back into the request that the runner
/// keeps and moves into the grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalFilesView {
    pub operation: ExternalOperation,
    /// In argument order. Paths that need no approval are not listed.
    pub targets: Vec<ExternalFileView>,
    /// What [`ApprovalDecision::AllowSession`] would cover, if the call offers
    /// it. A frontend that shows this declares [`ReadScopeDisplay::Shown`].
    pub session_scope: Option<ExternalReadGrant>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalFileView {
    pub argument: PathArgument,
    /// The argument as the model wrote it.
    pub raw: String,
    /// Where it leads once every link is followed.
    pub path: PathBuf,
    pub exists: bool,
}

impl ExternalFilesView {
    fn new(request: &ExternalFilesystemRequest, offer: &ApprovalOffer) -> Self {
        Self {
            operation: request.operation(),
            targets: request
                .targets()
                .iter()
                .map(|target| ExternalFileView {
                    argument: target.argument(),
                    raw: target.raw().to_string(),
                    path: target.canonical().to_path_buf(),
                    exists: match target.canonical() {
                        CanonicalTarget::Existing(_) => true,
                        CanonicalTarget::New { .. } => false,
                    },
                })
                .collect(),
            session_scope: request
                .session_scope()
                .filter(|_| offer.allows(ApprovalDecision::AllowSession))
                .cloned(),
        }
    }
}

/// One call waiting for the user's answer, as a frontend shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalCall {
    pub id: String,
    pub name: String,
    pub args: String,
    pub reason: ApprovalReason,
    /// Private so that it can only come from what the call needs.
    offer: ApprovalOffer,
    /// Private so that it can only come from the request being approved.
    external_files: Option<ExternalFilesView>,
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
            external_files: None,
        }
    }

    /// How `call` is shown while it waits, or `None` if it needs no approval.
    pub(super) fn for_requirement(
        call: &ToolCall,
        requirement: &ExecutionRequirement,
        display: ReadScopeDisplay,
    ) -> Option<Self> {
        let offer = ApprovalOffer::for_requirement(requirement, display)?;
        let external_files = match requirement {
            ExecutionRequirement::Sandboxed | ExecutionRequirement::HostApproval(_) => None,
            ExecutionRequirement::ExternalFilesystem(request) => {
                Some(ExternalFilesView::new(request, &offer))
            }
        };
        Some(Self {
            offer,
            external_files,
            ..Self::new(
                call.id.as_str(),
                call.name.as_str(),
                call.args.raw(),
                requirement.approval_reason()?,
            )
        })
    }

    pub fn offer(&self) -> &ApprovalOffer {
        &self.offer
    }

    /// The files the call would touch, if that is what it needs approval for.
    pub fn external_files(&self) -> Option<&ExternalFilesView> {
        self.external_files.as_ref()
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
