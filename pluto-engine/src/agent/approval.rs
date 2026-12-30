//! What the user may answer when a call needs approval.

use std::path::PathBuf;

use super::protocol::ApprovalDecision;
use crate::access::ReadScopeDisplay;
use crate::providers::ToolCall;
use crate::tools::{
    ApprovalReason, CanonicalTarget, ExecutionRequirement, ExternalAction,
    ExternalFilesystemRequest, ExternalOperation, ExternalReadGrant, PathArgument,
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

    /// An external read may also be allowed for the session, but only if the
    /// user is told what that covers.
    fn for_external_files(files: &ExternalFilesView) -> Self {
        match files.session_scope {
            Some(_) => Self(vec![
                ApprovalDecision::AllowOnce,
                ApprovalDecision::AllowSession,
                ApprovalDecision::Deny,
            ]),
            None => Self::for_reason(files.reason()),
        }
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
    pub action: ExternalAction,
    /// In argument order. Paths that need no approval are not listed.
    pub targets: Vec<ExternalFileView>,
    /// What [`ApprovalDecision::AllowSession`] would cover. The call offers it
    /// only if this is there. A frontend that shows this declares
    /// [`ReadScopeDisplay::Shown`].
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
    /// How many folders on the way to `path` are missing too.
    pub missing_folders: usize,
    /// The path is a credential store or lies in one.
    pub is_credential: bool,
}

impl ExternalFilesView {
    fn new(request: &ExternalFilesystemRequest, display: ReadScopeDisplay) -> Self {
        Self {
            action: request.action(),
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
                    missing_folders: target.missing_folders(),
                    is_credential: target.is_credential(),
                })
                .collect(),
            session_scope: match display {
                ReadScopeDisplay::Shown => request.session_scope().cloned(),
                ReadScopeDisplay::NotShown => None,
            },
        }
    }

    pub fn operation(&self) -> ExternalOperation {
        self.action.into()
    }

    fn reason(&self) -> ApprovalReason {
        self.operation().into()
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

    /// A call that needs approval for `files`.
    ///
    /// Like every other `ApprovalCall`, it only shows a request. The runner
    /// checks an answer against the request it kept.
    pub fn for_external_files(
        id: impl Into<String>,
        name: impl Into<String>,
        args: impl Into<String>,
        files: ExternalFilesView,
    ) -> Self {
        let mut call = Self::new(id, name, args, files.reason());
        call.offer = ApprovalOffer::for_external_files(&files);
        call.external_files = Some(files);
        call
    }

    /// How `call` is shown while it waits, or `None` if it needs no approval.
    pub(super) fn for_requirement(
        call: &ToolCall,
        requirement: &ExecutionRequirement,
        display: ReadScopeDisplay,
    ) -> Option<Self> {
        let (id, name, args) = (call.id.as_str(), call.name.as_str(), call.args.raw());
        match requirement {
            ExecutionRequirement::Sandboxed => None,
            ExecutionRequirement::HostApproval(reason) => {
                Some(Self::new(id, name, args, (*reason).into()))
            }
            ExecutionRequirement::ExternalFilesystem(request) => {
                let files = ExternalFilesView::new(request, display);
                Some(Self::for_external_files(id, name, args, files))
            }
        }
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
