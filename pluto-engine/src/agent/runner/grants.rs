use std::time::SystemTime;

use super::AgentRunner;
use crate::tools::{
    ApprovalPolicy, ApprovalReason, ExecutionPolicy, GrantKey, GrantResolution, PermissionRule,
};

/// Decide whether a call that needs host approval already has it.
///
/// `rules` are consulted, never mutated: a rule that has outlived its scope is
/// skipped here rather than being removed, so resolution stays a pure function
/// of (policy, rules, call) and can be tested without a clock the caller
/// controls indirectly.
pub(super) fn resolve_grant(
    policy: &ExecutionPolicy,
    rules: &[PermissionRule],
    now: SystemTime,
    tool_name: &str,
    reason: ApprovalReason,
    key: &GrantKey,
) -> GrantResolution {
    if policy.approval() == ApprovalPolicy::AutoApprove {
        return GrantResolution::AutoApproved(reason);
    }
    let covered = rules
        .iter()
        .filter(|rule| !rule.is_expired(now))
        .any(|rule| rule.matches(tool_name, reason, key));
    if covered {
        GrantResolution::AutoApproved(reason)
    } else {
        GrantResolution::NeedsAsk(reason)
    }
}

impl AgentRunner {
    /// Every rule that could authorize a call right now, both scopes together.
    ///
    /// Copied out rather than held under the locks, because resolution runs
    /// per call inside a loop that also touches the store; holding two read
    /// guards across it would put the approval path in the way of every write.
    pub(super) fn live_rules(&self) -> Vec<PermissionRule> {
        let session = self
            .session_grants
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let workspace = self
            .workspace_grants
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        session.iter().chain(workspace.iter()).cloned().collect()
    }

    /// Load this workspace's persisted grants into the in-memory mirror.
    ///
    /// A failure here is logged, not fatal: grants are an optimization over
    /// asking, so a session that cannot read them prompts more than it should
    /// rather than refusing to start. Silence would be worse than either —
    /// the user would see re-prompts with nothing to explain them.
    pub(super) async fn load_workspace_grants(&self) {
        match self
            .history_store
            .load_grants(&self.workspace, SystemTime::now())
            .await
        {
            Ok(stored) => {
                let rules: Vec<_> = stored.into_iter().map(|grant| grant.rule).collect();
                tracing::debug!(
                    count = rules.len(),
                    workspace = %self.workspace,
                    "loaded persisted permission grants"
                );
                *self
                    .workspace_grants
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = rules;
            }
            Err(error) => tracing::warn!(
                %error,
                workspace = %self.workspace,
                "could not load persisted permission grants; this session will ask again"
            ),
        }
    }

    /// Persist a workspace grant and mirror it, or explain why it did not stick.
    ///
    /// The mirror is only updated after the write succeeds, so a session can
    /// never act on a grant the user believes is saved but is not.
    pub(super) async fn record_workspace_grant(&self, rule: PermissionRule) {
        match self.history_store.save_grant(&self.workspace, &rule).await {
            Ok(_) => self
                .workspace_grants
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(rule),
            Err(error) => tracing::warn!(
                %error,
                workspace = %self.workspace,
                "could not persist a workspace grant; it will not survive this session"
            ),
        }
    }

    /// This workspace's live persisted grants, for `/permissions`.
    ///
    /// Reads the store rather than the in-memory mirror, so the list a user is
    /// about to revoke from reflects what is actually saved — including grants
    /// another process added since this session started.
    pub async fn list_grants(&self) -> crate::history::Result<Vec<crate::history::StoredGrant>> {
        self.history_store
            .load_grants(&self.workspace, SystemTime::now())
            .await
    }

    /// Revoke one persisted grant and drop it from the in-memory mirror.
    ///
    /// The mirror is only updated after the delete succeeds, so a revocation
    /// the store refused cannot leave the session behaving as though it
    /// worked. Re-reading is how the mirror is rebuilt: filtering it locally
    /// would need the rule the id refers to, which the caller does not have.
    pub async fn revoke_grant(&self, id: crate::history::GrantId) -> crate::history::Result<()> {
        self.history_store.revoke_grant(id).await?;
        self.load_workspace_grants().await;
        Ok(())
    }
}
