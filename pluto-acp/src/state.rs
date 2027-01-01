use std::collections::{HashMap, hash_map::Entry};
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use agent_client_protocol::schema::v1::ClientCapabilities;
use agent_client_protocol::{ConnectionTo, Error as AcpError};
use pluto_engine::access::{ApprovalPrompts, ReadScopeDisplay};
pub(crate) use pluto_engine::history::SubagentPageEntry as SubagentReplayEntry;
use pluto_engine::history::{
    IdentifiedHistoryEntry, MAX_SUBAGENT_PAGE_SIZE, SessionSelector, WorkspaceKey,
};
use pluto_engine::mcp::{McpLiteralServer, McpProjectConfig, McpRuntimeInput};
use pluto_engine::runtime::{self, RuntimeOptions};
use pluto_engine::tools::subagent::{DelegationCapability, DelegationSupport};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::AcpServeOptions;
use crate::session::SessionRuntime;

#[derive(Debug)]
pub(crate) struct SessionReplay {
    pub(crate) entries: Vec<IdentifiedHistoryEntry>,
    pub(crate) subagents: Vec<SubagentReplayEntry>,
}

/// A session id is reserved before any asynchronous history or runtime work
/// begins. Keeping the reservation in the same map as ready sessions makes
/// concurrent `new_session`/`load_session` requests share one ownership
/// boundary, while the `Loading` state prevents a shutdown or failed load from
/// accidentally publishing an orphaned runtime.
#[derive(Debug)]
enum SessionSlot {
    Loading,
    Ready(Arc<SessionRuntime>),
}

/// Owns one `Loading` entry until the runtime is published. The guard uses a
/// short synchronous lock only in `Drop`, so an aborted request cannot strand
/// an id in the reservation map and make every later load look like a
/// duplicate.
#[derive(Debug)]
struct SessionReservation {
    session_id: String,
    sessions: Arc<std::sync::Mutex<HashMap<String, SessionSlot>>>,
    committed: bool,
}

impl SessionReservation {
    fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for SessionReservation {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(sessions.get(&self.session_id), Some(SessionSlot::Loading)) {
            sessions.remove(&self.session_id);
        }
    }
}

#[derive(Debug)]
pub struct AcpState {
    options: AcpServeOptions,
    sessions: Arc<std::sync::Mutex<HashMap<String, SessionSlot>>>,
    client_capabilities: tokio::sync::Mutex<Option<ClientCapabilities>>,
    /// The starts that run beside the connection, and the shutdowns.
    session_tasks: TaskTracker,
    shutdown: CancellationToken,
}

impl AcpState {
    pub fn new(options: AcpServeOptions) -> Self {
        Self {
            options,
            sessions: Arc::new(std::sync::Mutex::new(HashMap::new())),
            client_capabilities: tokio::sync::Mutex::new(None),
            session_tasks: TaskTracker::new(),
            shutdown: CancellationToken::new(),
        }
    }

    pub async fn record_client_capabilities(&self, capabilities: ClientCapabilities) {
        *self.client_capabilities.lock().await = Some(capabilities);
    }

    pub async fn get_session(&self, session_id: &str) -> Option<Arc<SessionRuntime>> {
        let sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match sessions.get(session_id) {
            Some(SessionSlot::Ready(session)) => Some(Arc::clone(session)),
            Some(SessionSlot::Loading) | None => None,
        }
    }

    pub(crate) async fn create_session(
        &self,
        session_id: String,
        cwd: PathBuf,
        session_mcp: Vec<McpLiteralServer>,
        extra_read_roots: Vec<PathBuf>,
        connection: ConnectionTo<agent_client_protocol::Client>,
    ) -> Result<Arc<SessionRuntime>, AcpError> {
        let mut reservation = self.reserve_session(&session_id)?;
        // ACP takes the workspace from the client's request rather than the
        // process cwd, so the binding is recorded from `cwd` here for the same
        // reason it is recorded from `current_dir` in the TUI: a session must
        // carry the directory it ran in.
        self.options
            .history
            .register_session(&session_id, &WorkspaceKey::new(&cwd))
            .await
            .map_err(internal_error)?;
        let client_can_read_files = self.client_can_read_files().await;
        let parts = self
            .build_runtime(cwd.clone(), session_mcp, extra_read_roots.clone())
            .await?;
        let session = SessionRuntime::start(
            session_id.clone(),
            cwd,
            extra_read_roots,
            parts,
            connection,
            client_can_read_files,
        )
        .await;

        if let Err(error) = self.publish_session(&mut reservation, Arc::clone(&session)) {
            session.shutdown().await;
            return Err(error);
        }
        Ok(session)
    }

    pub(crate) async fn load_session(
        &self,
        session_id: String,
        cwd: PathBuf,
        session_mcp: Vec<McpLiteralServer>,
        extra_read_roots: Vec<PathBuf>,
        connection: ConnectionTo<agent_client_protocol::Client>,
    ) -> Result<(Arc<SessionRuntime>, SessionReplay), AcpError> {
        // Reserve first. `History::resume` reconciles stale active state, so
        // performing it before this check lets a rejected duplicate load write
        // cancellation records into the live session it was trying to load.
        let mut reservation = self.reserve_session(&session_id)?;
        let resumed = self
            .options
            .history
            .resume(SessionSelector::Id(session_id.clone()))
            .await
            .map_err(internal_error)?;
        if resumed.id != session_id {
            return Err(
                AcpError::internal_error().data("history returned an unexpected session id")
            );
        }
        let entries = self
            .options
            .history
            .load_identified_entries(&session_id)
            .await
            .map_err(internal_error)?;
        let mut subagents = Vec::new();
        let mut after_ordinal = None;
        let mut high_water_ordinal = None;
        loop {
            let page = self
                .options
                .history
                .list_subagents_page(
                    &session_id,
                    after_ordinal,
                    high_water_ordinal,
                    MAX_SUBAGENT_PAGE_SIZE,
                )
                .await
                .map_err(internal_error)?;
            high_water_ordinal.get_or_insert(page.high_water_ordinal);
            let has_entries = !page.entries.is_empty();
            for entry in page.entries {
                after_ordinal = Some(entry.ordinal());
                subagents.push(entry);
            }
            if !page.has_more {
                break;
            }
            if !has_entries {
                return Err(AcpError::internal_error()
                    .data("history returned an empty subagent page with more rows"));
            }
        }

        // Building and starting a runtime does not hold the session-map lock:
        // provider discovery and context lookup can await, and one slow load
        // must not prevent another session from accepting a prompt.
        let client_can_read_files = self.client_can_read_files().await;
        let parts = self
            .build_runtime(cwd.clone(), session_mcp, extra_read_roots.clone())
            .await?;
        let session = SessionRuntime::start(
            session_id.clone(),
            cwd,
            extra_read_roots,
            parts,
            connection,
            client_can_read_files,
        )
        .await;

        if let Err(error) = self.publish_session(&mut reservation, Arc::clone(&session)) {
            session.shutdown().await;
            return Err(error);
        }
        Ok((session, SessionReplay { entries, subagents }))
    }

    /// Ends all sessions. If a call is dropped, another one waits for the rest.
    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        let sessions: Vec<Arc<SessionRuntime>> = {
            let mut guard = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Removing the reservation of a session that is still starting
            // ensures it cannot publish a runtime after shutdown. Its caller
            // will shut that runtime down when `publish_session` rejects it.
            guard
                .drain()
                .filter_map(|(_, slot)| match slot {
                    SessionSlot::Ready(session) => Some(session),
                    SessionSlot::Loading => None,
                })
                .collect()
        };
        for session in sessions {
            self.session_tasks
                .spawn(async move { session.shutdown().await });
        }
        self.session_tasks.close();
        self.session_tasks.wait().await;
    }

    /// Runs the request that starts a session.
    ///
    /// With MCP servers that can take as long as their startup timeout. The
    /// connection handles nothing else until a handler returns, so the start
    /// then runs beside it.
    pub(crate) async fn run_session_start<F, Fut>(
        &self,
        session_servers: Vec<McpLiteralServer>,
        start: F,
    ) -> Result<(), AcpError>
    where
        F: FnOnce(Vec<McpLiteralServer>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), AcpError>> + Send + 'static,
    {
        let has_client_servers = !session_servers.is_empty();
        let start = start(session_servers);
        if !McpRuntimeInput::from(&self.options.config.mcp).starts_servers()
            && !self.options.trust_project_mcp
            && !has_client_servers
        {
            return start.await;
        }
        self.session_tasks.spawn(async move {
            if let Err(error) = start.await {
                tracing::debug!(%error, "the client did not get the outcome of a session start");
            }
        });
        Ok(())
    }

    fn ensure_open(&self) -> Result<(), AcpError> {
        if self.shutdown.is_cancelled() {
            return Err(shutting_down_error());
        }
        Ok(())
    }

    /// Claims `session_id` before any history or runtime work runs.
    ///
    /// The shutdown check happens under the same lock as the claim: checking it
    /// first and inserting afterwards is a window in which `shutdown` drains
    /// the map and the reservation reappears behind it.
    fn reserve_session(&self, session_id: &str) -> Result<SessionReservation, AcpError> {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.ensure_open()?;
        match sessions.entry(session_id.to_owned()) {
            Entry::Vacant(entry) => {
                entry.insert(SessionSlot::Loading);
                Ok(SessionReservation {
                    session_id: session_id.to_owned(),
                    sessions: Arc::clone(&self.sessions),
                    committed: false,
                })
            }
            Entry::Occupied(_) => Err(duplicate_session_error(session_id)),
        }
    }

    /// Turns a reservation into a session other requests can find.
    ///
    /// Rejecting here rather than committing blindly is what lets `shutdown`
    /// drain a `Loading` slot: the caller learns its runtime is unwanted and
    /// shuts it down instead of leaking an actor no one can reach.
    fn publish_session(
        &self,
        reservation: &mut SessionReservation,
        session: Arc<SessionRuntime>,
    ) -> Result<(), AcpError> {
        let session_id = reservation.session_id.clone();
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Err(error) = self.ensure_open() {
            sessions.remove(&session_id);
            return Err(error);
        }
        match sessions.get_mut(&session_id) {
            Some(slot) => match slot {
                SessionSlot::Loading => {
                    *slot = SessionSlot::Ready(session);
                    reservation.commit();
                    Ok(())
                }
                // Only reachable if something published over this id without
                // holding the reservation, which the map is meant to prevent.
                // The live session wins; do not let the guard remove it.
                SessionSlot::Ready(_) => Err(duplicate_session_error(&session_id)),
            },
            None => Err(AcpError::internal_error()
                .data("session reservation was lost before runtime startup completed")),
        }
    }

    async fn build_runtime(
        &self,
        workspace: PathBuf,
        session_mcp: Vec<McpLiteralServer>,
        extra_read_roots: Vec<PathBuf>,
    ) -> Result<pluto_engine::runtime::RuntimeParts, AcpError> {
        let project = McpProjectConfig::read(&workspace, &self.options.config.mcp);
        let approved = if self.options.trust_project_mcp {
            project
                .servers()
                .iter()
                .map(|server| {
                    server
                        .trust_fingerprint()
                        .map(|fingerprint| (server.key().to_string(), fingerprint))
                })
                .collect::<Result<Vec<_>, _>>()
                .map_err(internal_error)?
        } else {
            Vec::new()
        };
        let mcp = McpRuntimeInput::builder(&self.options.config.mcp, approved)
            .with_project(project)
            .with_session_servers(session_mcp)
            .build()
            .map_err(internal_error)?;
        let options = RuntimeOptions::new(
            Arc::clone(&self.options.history),
            workspace,
            Arc::clone(&self.options.catalog),
            self.options.active_agent.clone(),
            self.options.active_model.clone(),
        )
        .with_context_limit(self.options.context_limit)
        .with_auto_approve(self.options.auto_approve)
        .with_models(self.options.models.clone())
        .with_credentials(self.options.credentials.clone())
        .with_protected_roots(self.options.protected_roots.clone())
        .with_extra_read_roots(extra_read_roots)
        .with_prompt_sources(self.options.prompt_sources.clone())
        // The option names carry the scope: see `external_files`.
        .with_approval_prompts(ApprovalPrompts::Interactive {
            read_scope: ReadScopeDisplay::Shown,
        })
        .with_delegation_capability(DelegationCapability {
            approvals: DelegationSupport::Full,
        })
        .with_mcp(mcp.clone());
        // The client cannot be told: it learns the session id only afterwards.
        if let Some(notice) = mcp.startup_notice() {
            tracing::info!("{notice}");
        }

        tokio::select! {
            parts = runtime::build(&self.options.config, options) => parts.map_err(internal_error),
            () = self.shutdown.cancelled() => Err(shutting_down_error()),
        }
    }

    async fn client_can_read_files(&self) -> bool {
        self.client_capabilities
            .lock()
            .await
            .as_ref()
            .is_some_and(|capabilities| capabilities.fs.read_text_file)
    }
}

fn internal_error(error: impl std::fmt::Display) -> AcpError {
    AcpError::internal_error().data(error.to_string())
}

fn shutting_down_error() -> AcpError {
    AcpError::internal_error().data("ACP server is shutting down")
}

fn duplicate_session_error(session_id: &str) -> AcpError {
    AcpError::invalid_params().data(format!("session {session_id:?} is already loaded"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pluto_engine::access::ExternalAccessMode;

    async fn state(config: pluto_engine::config::EngineConfig, auto_approve: bool) -> AcpState {
        AcpState::new(AcpServeOptions {
            config,
            catalog: Arc::new(
                pluto_engine::agent::AgentCatalog::builder()
                    .with_builtins()
                    .build(),
            ),
            history: Arc::new(
                pluto_engine::history::History::in_memory()
                    .await
                    .expect("history"),
            ),
            active_agent: "build".to_string(),
            active_model: String::new(),
            context_limit: Some(32_000),
            auto_approve,
            trust_project_mcp: false,
            models: std::collections::BTreeMap::new(),
            credentials: pluto_engine::credentials::Credentials::default(),
            protected_roots: Vec::new(),
            prompt_sources: Default::default(),
        })
    }

    #[tokio::test]
    async fn the_config_alone_decides_whether_a_session_asks_for_external_files() {
        let workspace = tempfile::tempdir().expect("workspace");
        for (enabled, auto_approve) in [(true, true), (true, false), (false, true), (false, false)]
        {
            let mut config = pluto_engine::config::EngineConfig::default();
            config.access.enabled_external_approvals = enabled;
            let runtime = state(config, auto_approve)
                .await
                .build_runtime(workspace.path().to_path_buf(), Vec::new(), Vec::new())
                .await
                .expect("ACP runtime");
            let expected = if enabled {
                ExternalAccessMode::ScopedApprovalInteractive
            } else {
                ExternalAccessMode::RejectOutsideConfiguredRoots
            };
            assert_eq!(
                runtime.runner.execution_context().external_access(),
                expected,
                "enabled {enabled}, auto_approve {auto_approve}"
            );
        }
    }

    #[tokio::test]
    async fn runtime_enables_full_approval_mediation_but_omits_detached_mode() {
        let workspace = tempfile::tempdir().expect("workspace");
        let state = state(pluto_engine::config::EngineConfig::default(), false).await;
        let runtime = state
            .build_runtime(workspace.path().to_path_buf(), Vec::new(), Vec::new())
            .await
            .expect("ACP runtime");
        assert_eq!(
            runtime.delegation_capability,
            DelegationCapability {
                approvals: DelegationSupport::Full,
            }
        );
        assert!(runtime.subagents.is_some());
    }

    #[tokio::test]
    async fn a_client_server_uses_background_startup_without_configured_servers() {
        let state = state(pluto_engine::config::EngineConfig::default(), false).await;
        let (release, waiting) = tokio::sync::oneshot::channel();
        let completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mark_completed = Arc::clone(&completed);
        let start = async move {
            waiting
                .await
                .map_err(|error| AcpError::internal_error().data(error.to_string()))?;
            mark_completed.store(true, std::sync::atomic::Ordering::Release);
            Ok(())
        };
        let server = McpLiteralServer::stdio("session", "/bin/true", Vec::new(), Vec::new());

        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            state.run_session_start(vec![server], move |_| start),
        )
        .await
        .expect("client MCP startup must run in the background")
        .expect("session start dispatch");
        assert!(!completed.load(std::sync::atomic::Ordering::Acquire));
        release.send(()).expect("startup receiver is still waiting");
        state.shutdown().await;
        assert!(completed.load(std::sync::atomic::Ordering::Acquire));
    }
}
