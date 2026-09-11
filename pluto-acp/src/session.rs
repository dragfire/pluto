use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::schema::v1::{
    PermissionOption, PermissionOptionKind, ReadTextFileRequest, RequestPermissionOutcome,
    RequestPermissionRequest, ResourceLink, SelectedPermissionOutcome, SessionId, ToolCallStatus,
    ToolCallUpdate, ToolCallUpdateFields,
};
use agent_client_protocol::{ConnectionTo, Error as AcpError, RequestCancellation};
use pluto_engine::agent::{AgentError, AgentRunner, ApprovalCall, ApprovalDecision};
use pluto_engine::runtime::RuntimeParts;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::event_map::EventForwarder;

/// Matches the TUI/headless graceful-shutdown bound. A forwarder parked on a
/// client permission response must not hang server exit forever.
const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_millis(500);

/// Why a prompt stopped. The ACP `PromptResponse` carries a stop reason;
/// engine/provider faults stay text so they can be returned as JSON-RPC errors.
#[derive(Debug)]
pub enum TurnEnd {
    Stop(agent_client_protocol::schema::v1::StopReason),
    Fault(String),
}

#[derive(Debug)]

struct ActiveTurn {
    result_tx: Option<oneshot::Sender<TurnEnd>>,
    cancel: CancellationToken,
    request_cancellation: RequestCancellation,
}

#[derive(Debug)]
pub struct SessionRuntime {
    session_id: String,
    workspace: PathBuf,
    runner: Arc<AgentRunner>,
    connection: ConnectionTo<agent_client_protocol::Client>,
    context_tokens: u32,
    client_can_read_files: bool,
    active: tokio::sync::Mutex<Option<ActiveTurn>>,
    engine_handle: tokio::sync::Mutex<Option<JoinHandle<Result<(), AgentError>>>>,
    forwarder_handle: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    permission_handles: tokio::sync::Mutex<Vec<JoinHandle<()>>>,
    shutdown: CancellationToken,
}

impl SessionRuntime {
    pub async fn start(
        session_id: String,
        workspace: PathBuf,
        parts: RuntimeParts,
        connection: ConnectionTo<agent_client_protocol::Client>,
        client_can_read_files: bool,
    ) -> Arc<Self> {
        let session = Arc::new(Self {
            session_id,
            workspace,
            runner: Arc::clone(&parts.runner),
            connection,
            context_tokens: parts.context_tokens,
            client_can_read_files,
            active: tokio::sync::Mutex::new(None),
            engine_handle: tokio::sync::Mutex::new(None),
            forwarder_handle: tokio::sync::Mutex::new(None),
            permission_handles: tokio::sync::Mutex::new(Vec::new()),
            shutdown: CancellationToken::new(),
        });

        let engine_session = Arc::clone(&session);
        let engine_session_id = session.session_id.clone();
        let engine_runner = Arc::clone(&parts.runner);
        let input_rx = parts.input_rx;
        let engine_handle = tokio::spawn(async move {
            let result = engine_runner.run_loop(&engine_session_id, input_rx).await;
            if let Err(error) = &result {
                engine_session.fail_active_turn(error.to_string()).await;
            }
            result
        });

        let forwarder = EventForwarder::new(Arc::clone(&session));
        let forwarder_handle = tokio::spawn(forwarder.run(parts.event_rx));

        *session.engine_handle.lock().await = Some(engine_handle);
        *session.forwarder_handle.lock().await = Some(forwarder_handle);
        session
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn connection(&self) -> ConnectionTo<agent_client_protocol::Client> {
        self.connection.clone()
    }

    pub fn context_tokens(&self) -> u32 {
        self.context_tokens
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub async fn read_resource_link(
        &self,
        resource: &ResourceLink,
        request_cancellation: &RequestCancellation,
    ) -> Result<String, AcpError> {
        let path = resolve_resource_path(&self.workspace, &resource.uri)?;
        if self.client_can_read_files {
            match self
                .connection
                .send_request(ReadTextFileRequest::new(
                    SessionId::new(self.session_id.clone()),
                    path.clone(),
                ))
                .forward_cancellation_from(request_cancellation.clone())
                .block_task()
                .await
            {
                Ok(response) => return Ok(response.content),
                Err(error) if request_cancellation.is_cancelled() => return Err(error),
                Err(error) => {
                    tracing::warn!(
                        session_id = %self.session_id,
                        path = %path.display(),
                        %error,
                        "ACP client could not read a resource link; falling back to the workspace"
                    );
                }
            }
        }

        tokio::fs::read_to_string(&path).await.map_err(|error| {
            AcpError::invalid_params().data(format!(
                "cannot read resource link {} at {}: {error}",
                resource.name,
                path.display()
            ))
        })
    }

    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    /// Reserve the single prompt slot, enqueue the prompt, and return a
    /// receiver that completes with the turn's terminal event.
    pub async fn begin_prompt(
        &self,
        text: String,
        request_cancellation: RequestCancellation,
    ) -> Result<oneshot::Receiver<TurnEnd>, AcpError> {
        let mut active = self.active.lock().await;
        if active.is_some() {
            return Err(AcpError::invalid_params().data("a prompt is already in progress"));
        }

        let (result_tx, result_rx) = oneshot::channel();
        *active = Some(ActiveTurn {
            result_tx: Some(result_tx),
            cancel: CancellationToken::new(),
            request_cancellation,
        });
        drop(active);

        if let Err(error) = self.runner.prompt(text).await {
            self.active.lock().await.take();
            return Err(AcpError::internal_error()
                .data(format!("agent actor could not accept prompt: {error}")));
        }
        Ok(result_rx)
    }

    pub async fn cancel(&self) -> Result<(), AcpError> {
        if let Some(active) = self.active.lock().await.as_ref() {
            active.cancel.cancel();
        }
        self.runner
            .cancel()
            .await
            .map_err(|error| AcpError::internal_error().data(error.to_string()))
    }

    async fn request_cancellation(&self) -> Option<RequestCancellation> {
        self.active
            .lock()
            .await
            .as_ref()
            .map(|active| active.request_cancellation.clone())
    }

    async fn current_turn_cancel(&self) -> CancellationToken {
        self.active
            .lock()
            .await
            .as_ref()
            .map(|active| active.cancel.clone())
            .unwrap_or_else(CancellationToken::new)
    }

    /// Ask the ACP client to authorize one exact retained engine call.
    ///
    /// The handle is kept by the session so a connection close can abort the
    /// request and let ACP's `SentRequest` drop guard send cancellation to the
    /// client. A denied or malformed response is always fail-closed.
    pub async fn spawn_permission(
        self: &Arc<Self>,
        request_id: String,
        call: ApprovalCall,
    ) -> Result<(), AcpError> {
        let Some(request_cancellation) = self.request_cancellation().await else {
            return Ok(());
        };
        let session = Arc::clone(self);
        let handle = tokio::spawn(async move {
            let (request_id, call_id, decision) = session
                .request_permission(request_id, call, request_cancellation)
                .await;
            if let Err(error) = session
                .runner
                .resolve_approval_call(request_id, call_id, decision)
                .await
            {
                tracing::debug!(
                    session_id = %session.session_id,
                    %error,
                    "permission result could not reach the agent actor"
                );
            }
        });

        let mut handles = self.permission_handles.lock().await;
        let mut pending = Vec::with_capacity(handles.len() + 1);
        for handle in handles.drain(..) {
            if handle.is_finished() {
                if let Err(error) = handle.await
                    && !error.is_cancelled()
                {
                    tracing::debug!(%error, "ACP permission task ended with a join error");
                }
            } else {
                pending.push(handle);
            }
        }
        if self.shutdown.is_cancelled() {
            handle.abort();
            let join_result = handle.await;
            if let Err(error) = join_result
                && !error.is_cancelled()
            {
                tracing::debug!(%error, "permission task failed while ACP session was shutting down");
            }
        } else {
            pending.push(handle);
        }
        *handles = pending;
        Ok(())
    }

    async fn request_permission(
        &self,
        request_id: String,
        call: ApprovalCall,
        request_cancellation: RequestCancellation,
    ) -> (String, String, ApprovalDecision) {
        let input = parse_tool_args(&call.args);
        let title = format!("{} ({})", call.name, call.reason);
        let tool_call = ToolCallUpdate::new(
            call.id.clone(),
            ToolCallUpdateFields::new()
                .title(title)
                .status(ToolCallStatus::Pending)
                .raw_input(input),
        );
        let request = RequestPermissionRequest::new(
            SessionId::new(self.session_id.clone()),
            tool_call,
            vec![
                PermissionOption::new("allow_once", "Allow once", PermissionOptionKind::AllowOnce),
                PermissionOption::new(
                    "allow_session",
                    "Allow for this session",
                    PermissionOptionKind::AllowAlways,
                ),
                // Both durable options map to ACP's `AllowAlways` kind, which
                // is the closest the protocol has; the ids are what actually
                // distinguish the two lifetimes on the way back.
                PermissionOption::new(
                    "allow_workspace",
                    "Allow for this project (8h)",
                    PermissionOptionKind::AllowAlways,
                ),
                PermissionOption::new("deny", "Deny", PermissionOptionKind::RejectOnce),
            ],
        );

        let turn_cancel = self.current_turn_cancel().await;
        let response = tokio::select! {
            response = self
                .connection
                .send_request(request)
                .forward_cancellation_from(request_cancellation)
                .block_task() => response,
            _ = turn_cancel.cancelled() => Err(AcpError::request_cancelled()),
        };
        let decision = match response {
            Ok(response) => permission_decision(response.outcome),
            Err(error) => {
                tracing::debug!(
                    session_id = %self.session_id,
                    tool = %call.name,
                    %error,
                    "permission request failed; denying tool call"
                );
                ApprovalDecision::Deny
            }
        };
        (request_id, call.id, decision)
    }

    pub async fn complete_turn(&self, end: TurnEnd) {
        let mut active = self.active.lock().await;
        if let Some(mut active) = active.take() {
            active.cancel.cancel();
            if let Some(result_tx) = active.result_tx.take()
                && result_tx.send(end).is_err()
            {
                tracing::debug!(
                    session_id = %self.session_id,
                    "prompt waiter dropped before the turn completed"
                );
            }
        }
    }

    pub async fn fail_active_turn(&self, message: impl Into<String>) {
        self.complete_turn(TurnEnd::Fault(message.into())).await;
    }

    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        self.fail_active_turn("ACP connection closed before the turn completed")
            .await;

        let permission_tasks = {
            let mut handles = self.permission_handles.lock().await;
            std::mem::take(&mut *handles)
        };
        for handle in permission_tasks {
            handle.abort();
            let join_result = handle.await;
            if let Err(error) = join_result
                && !error.is_cancelled()
            {
                tracing::debug!(
                    %error,
                    session_id = %self.session_id,
                    "permission task failed during ACP shutdown"
                );
            }
        }

        if let Err(error) = self.runner.shutdown().await {
            tracing::debug!(%error, session_id = %self.session_id, "agent actor was already unavailable during ACP shutdown");
        }

        let engine = self.engine_handle.lock().await.take();
        let forwarder = self.forwarder_handle.lock().await.take();
        join_or_abort("acp-engine", engine).await;
        join_or_abort("acp-forwarder", forwarder).await;
    }
}

fn resolve_resource_path(workspace: &Path, uri: &str) -> Result<PathBuf, AcpError> {
    let parsed = url::Url::parse(uri).map_err(|error| {
        AcpError::invalid_params().data(format!("invalid resource link URI {uri:?}: {error}"))
    })?;
    if parsed.scheme() != "file" {
        return Err(AcpError::invalid_params().data(format!(
            "unsupported resource link URI scheme {:?}",
            parsed.scheme()
        )));
    }
    let path = parsed.to_file_path().map_err(|_| {
        AcpError::invalid_params().data(format!("resource link is not a local file URI: {uri:?}"))
    })?;
    let workspace = std::fs::canonicalize(workspace).map_err(|error| {
        AcpError::internal_error().data(format!(
            "cannot resolve session workspace {}: {error}",
            workspace.display()
        ))
    })?;
    let resolved = match std::fs::canonicalize(&path) {
        Ok(path) => path,
        Err(_) => {
            let parent = path.parent().ok_or_else(|| {
                AcpError::invalid_params().data(format!(
                    "resource link has no readable parent directory: {uri:?}"
                ))
            })?;
            let parent = std::fs::canonicalize(parent).map_err(|error| {
                AcpError::invalid_params().data(format!(
                    "cannot resolve resource link parent {}: {error}",
                    parent.display()
                ))
            })?;
            parent.join(path.file_name().ok_or_else(|| {
                AcpError::invalid_params().data(format!("resource link has no file name: {uri:?}"))
            })?)
        }
    };
    if !resolved.starts_with(&workspace) {
        return Err(AcpError::invalid_params().data(format!(
            "resource link is outside the session workspace: {uri:?}"
        )));
    }
    Ok(resolved)
}

fn permission_decision(outcome: RequestPermissionOutcome) -> ApprovalDecision {
    match outcome {
        RequestPermissionOutcome::Cancelled => ApprovalDecision::Deny,
        RequestPermissionOutcome::Selected(SelectedPermissionOutcome { option_id, .. }) => {
            match option_id.to_string().as_str() {
                "allow_once" => ApprovalDecision::AllowOnce,
                "allow_session" => ApprovalDecision::AllowSession,
                "allow_workspace" => ApprovalDecision::AllowWorkspace,
                "deny" => ApprovalDecision::Deny,
                unknown => {
                    tracing::warn!(
                        option_id = unknown,
                        "ACP client selected an unknown permission option"
                    );
                    ApprovalDecision::Deny
                }
            }
        }
        _ => ApprovalDecision::Deny,
    }
}

fn parse_tool_args(args: &str) -> serde_json::Value {
    match serde_json::from_str(args) {
        Ok(value) => value,
        Err(error) => {
            tracing::debug!(%error, "tool arguments were not valid JSON; preserving them as text");
            serde_json::Value::String(args.to_string())
        }
    }
}

async fn join_or_abort<T>(name: &'static str, handle: Option<JoinHandle<T>>) {
    let Some(mut handle) = handle else {
        return;
    };
    if handle.is_finished() {
        if let Err(error) = handle.await {
            tracing::debug!(task = name, %error, "ACP task ended with a join error");
        }
        return;
    }
    match tokio::time::timeout(SHUTDOWN_JOIN_TIMEOUT, &mut handle).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => {
            tracing::debug!(task = name, %error, "ACP task ended with a join error");
        }
        Err(_elapsed) => {
            handle.abort();
            if let Err(error) = handle.await
                && !error.is_cancelled()
            {
                tracing::debug!(task = name, %error, "ACP task failed after shutdown abort");
            }
            tracing::debug!(task = name, "aborted task after ACP shutdown timeout");
        }
    }
}
