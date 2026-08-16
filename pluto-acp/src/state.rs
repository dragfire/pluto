use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use agent_client_protocol::schema::v1::ClientCapabilities;
use agent_client_protocol::{ConnectionTo, Error as AcpError};
use futures::future::join_all;
use tokio_util::sync::CancellationToken;
use pluto_engine::history::{HistoryEntry, SessionSelector, WorkspaceKey};
use pluto_engine::runtime::{self, RuntimeOptions};

use crate::AcpServeOptions;
use crate::session::SessionRuntime;

#[derive(Debug)]
pub struct AcpState {
    options: AcpServeOptions,
    sessions: tokio::sync::Mutex<HashMap<String, Arc<SessionRuntime>>>,
    client_capabilities: tokio::sync::Mutex<Option<ClientCapabilities>>,
    shutdown: CancellationToken,
}

impl AcpState {
    pub fn new(options: AcpServeOptions) -> Self {
        Self {
            options,
            sessions: tokio::sync::Mutex::new(HashMap::new()),
            client_capabilities: tokio::sync::Mutex::new(None),
            shutdown: CancellationToken::new(),
        }
    }

    pub async fn record_client_capabilities(&self, capabilities: ClientCapabilities) {
        *self.client_capabilities.lock().await = Some(capabilities);
    }

    pub async fn get_session(&self, session_id: &str) -> Option<Arc<SessionRuntime>> {
        self.sessions.lock().await.get(session_id).cloned()
    }

    pub async fn create_session(
        &self,
        session_id: String,
        cwd: PathBuf,
        connection: ConnectionTo<agent_client_protocol::Client>,
    ) -> Result<Arc<SessionRuntime>, AcpError> {
        self.ensure_open()?;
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
        let parts = self.build_runtime(cwd.clone()).await?;
        let session = SessionRuntime::start(
            session_id.clone(),
            cwd,
            parts,
            connection,
            client_can_read_files,
        )
        .await;

        let mut sessions = self.sessions.lock().await;
        if sessions.contains_key(&session_id) {
            drop(sessions);
            session.shutdown().await;
            return Err(duplicate_session_error(&session_id));
        }
        sessions.insert(session_id, Arc::clone(&session));
        Ok(session)
    }

    pub async fn load_session(
        &self,
        session_id: String,
        cwd: PathBuf,
        connection: ConnectionTo<agent_client_protocol::Client>,
    ) -> Result<(Arc<SessionRuntime>, Vec<HistoryEntry>), AcpError> {
        self.ensure_open()?;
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

        // Building and starting a runtime does not hold the session-map lock:
        // provider discovery and context lookup can await, and one slow load
        // must not prevent another session from accepting a prompt.
        let client_can_read_files = self.client_can_read_files().await;
        let parts = self.build_runtime(cwd.clone()).await?;
        let session = SessionRuntime::start(
            session_id.clone(),
            cwd,
            parts,
            connection,
            client_can_read_files,
        )
        .await;

        let mut sessions = self.sessions.lock().await;
        if sessions.contains_key(&session_id) {
            drop(sessions);
            session.shutdown().await;
            return Err(duplicate_session_error(&session_id));
        }
        sessions.insert(session_id, Arc::clone(&session));
        Ok((session, resumed.entries))
    }

    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        let sessions: Vec<Arc<SessionRuntime>> = {
            let mut guard = self.sessions.lock().await;
            guard.drain().map(|(_, session)| session).collect()
        };
        join_all(sessions.into_iter().map(|session| async move {
            session.shutdown().await;
        }))
        .await;
    }

    fn ensure_open(&self) -> Result<(), AcpError> {
        if self.shutdown.is_cancelled() {
            return Err(AcpError::internal_error().data("ACP server is shutting down"));
        }
        Ok(())
    }

    async fn build_runtime(
        &self,
        workspace: PathBuf,
    ) -> Result<pluto_engine::runtime::RuntimeParts, AcpError> {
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
        .with_credentials(self.options.credentials.clone());

        runtime::build(&self.options.config, options)
            .await
            .map_err(internal_error)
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

fn duplicate_session_error(session_id: &str) -> AcpError {
    AcpError::invalid_params().data(format!("session {session_id:?} is already loaded"))
}
