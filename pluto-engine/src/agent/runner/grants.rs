use std::time::SystemTime;

use super::AgentRunner;
use crate::tools::{
    ApprovalPolicy, ApprovalReason, ExecutionPolicy, GrantKey, GrantResolution, PermissionRule,
};
use std::sync::Arc;
use std::sync::RwLock;
use tokio::sync::Mutex as AsyncMutex;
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
    if policy.approval() == ApprovalPolicy::AutoApprove && !reason.requires_explicit_answer() {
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
        self.grants.live_rules()
    }

    /// Load this workspace's persisted grants into the in-memory mirror.
    ///
    /// A failure here is logged, not fatal: grants are an optimization over
    /// asking, so a session that cannot read them prompts more than it should
    /// rather than refusing to start. Silence would be worse than either —
    /// the user would see re-prompts with nothing to explain them.
    pub(super) async fn load_workspace_grants(&self) {
        let _update = self.grants.workspace_update_guard().await;
        if self.grants.workspace_loaded() {
            return;
        }
        self.refresh_workspace_grants_locked().await;
    }

    /// Persist a workspace grant and mirror it, or explain why it did not stick.
    ///
    /// The mirror is only updated after the write succeeds, so a session can
    /// never act on a grant the user believes is saved but is not.
    pub(super) async fn record_workspace_grant(&self, rule: PermissionRule) {
        let _update = self.grants.workspace_update_guard().await;
        match self.history_store.save_grant(&self.workspace, &rule).await {
            Ok(_) => self.grants.add_workspace(rule),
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
        let _update = self.grants.workspace_update_guard().await;
        self.history_store.revoke_grant(id).await?;
        self.refresh_workspace_grants_locked().await;
        Ok(())
    }
}

#[derive(Debug, Default)]
struct ApprovalGrantState {
    session: Vec<PermissionRule>,
    workspace: Vec<PermissionRule>,
    workspace_loaded: bool,
}

#[derive(Debug, Default)]
struct SharedApprovalGrantState {
    grants: RwLock<ApprovalGrantState>,
    workspace_updates: AsyncMutex<()>,
}

/// One grant view shared by the root runner and its child runners.
#[derive(Debug, Clone, Default)]
pub(crate) struct SharedApprovalGrants(Arc<SharedApprovalGrantState>);

impl SharedApprovalGrants {
    pub(super) fn live_rules(&self) -> Vec<PermissionRule> {
        let state = self
            .0
            .grants
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .session
            .iter()
            .chain(&state.workspace)
            .cloned()
            .collect()
    }

    pub(super) fn add_session(&self, rule: PermissionRule) {
        self.0
            .grants
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session
            .push(rule);
    }

    pub(super) fn add_workspace(&self, rule: PermissionRule) {
        self.0
            .grants
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .workspace
            .push(rule);
    }

    pub(super) async fn workspace_update_guard(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.0.workspace_updates.lock().await
    }

    pub(super) fn workspace_loaded(&self) -> bool {
        self.0
            .grants
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .workspace_loaded
    }

    pub(super) fn replace_workspace(&self, rules: Vec<PermissionRule>) {
        let mut state = self
            .0
            .grants
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.workspace = rules;
        state.workspace_loaded = true;
    }
}

impl AgentRunner {
    async fn refresh_workspace_grants_locked(&self) {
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
                self.grants.replace_workspace(rules);
            }
            Err(error) => {
                self.grants.replace_workspace(Vec::new());
                tracing::warn!(
                    %error,
                    workspace = %self.workspace,
                    "could not load persisted permission grants; this session will ask again"
                );
            }
        }
    }
}
