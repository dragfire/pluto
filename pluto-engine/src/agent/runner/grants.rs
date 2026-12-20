//! Loading and recording a workspace's persisted permission grants.
//!
//! Both are best-effort by design and both are reasoned about here: grants are
//! an optimization over asking, so a store failure costs re-prompts rather than
//! a refused start.

use super::*;

impl AgentRunner {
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
}
