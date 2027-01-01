use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::schema::v1::{
    Meta, PermissionOption, PermissionOptionKind, ReadTextFileRequest, RequestPermissionOutcome,
    RequestPermissionRequest, ResourceLink, SelectedPermissionOutcome, SessionId,
    ToolCallId as AcpToolCallId, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
};
use agent_client_protocol::{ConnectionTo, Error as AcpError, RequestCancellation};
use futures::future::join_all;
use pluto_engine::agent::{
    AgentError, AgentRunner, ApprovalCall, ApprovalDecision, ExternalFilesView,
    SUBAGENT_DRAIN_TIMEOUT, SUBAGENT_JOIN_TIMEOUT,
};
use pluto_engine::history::MessageId;
use pluto_engine::identity::SubagentId;
use pluto_engine::mcp::McpManager;
use pluto_engine::providers::ToolCallId;
use pluto_engine::runtime::RuntimeParts;
use pluto_engine::tools::subagent::ApprovalRouteOutcome;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::call_fields::CallFields;
use crate::event_map::EventForwarder;
use crate::external_files::{ALLOW_ONCE_NAME, ALLOW_SESSION_NAME, once_name, session_name};

/// Matches the TUI/headless graceful-shutdown bound. A forwarder parked on a
/// client permission response must not hang server exit forever.
const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_millis(500);

/// ACP has no in-session model switch, so the remedy is in the configuration.
const OVERSIZED_SELECTION_HINT: &str =
    "Set a model with a larger context window in Pluto's configuration and restart the agent.";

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
    extra_read_roots: Vec<PathBuf>,
    runner: Arc<AgentRunner>,
    subagents: Option<pluto_engine::agent::SubagentRuntimeHandle>,
    mcp: McpManager,
    connection: ConnectionTo<agent_client_protocol::Client>,
    context_tokens: u32,
    client_can_read_files: bool,
    active: tokio::sync::Mutex<Option<ActiveTurn>>,
    engine_handle: tokio::sync::Mutex<Option<JoinHandle<Result<(), AgentError>>>>,
    forwarder_handle: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    permission_handles: tokio::sync::Mutex<Vec<JoinHandle<()>>>,
    child_permissions: tokio::sync::Mutex<HashMap<(SubagentId, String), CancellationToken>>,
    shutdown: CancellationToken,
    forwarder_stop: CancellationToken,
}

impl SessionRuntime {
    pub async fn start(
        session_id: String,
        workspace: PathBuf,
        extra_read_roots: Vec<PathBuf>,
        parts: RuntimeParts,
        connection: ConnectionTo<agent_client_protocol::Client>,
        client_can_read_files: bool,
    ) -> Arc<Self> {
        let session = Arc::new(Self {
            session_id,
            workspace,
            extra_read_roots,
            runner: Arc::clone(&parts.runner),
            subagents: parts.subagents,
            mcp: parts.mcp.manager,
            connection,
            context_tokens: parts.context_tokens,
            client_can_read_files,
            active: tokio::sync::Mutex::new(None),
            engine_handle: tokio::sync::Mutex::new(None),
            forwarder_handle: tokio::sync::Mutex::new(None),
            permission_handles: tokio::sync::Mutex::new(Vec::new()),
            child_permissions: tokio::sync::Mutex::new(HashMap::new()),
            shutdown: CancellationToken::new(),
            forwarder_stop: CancellationToken::new(),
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
        let mut warnings = parts.capability_report.warning_lines();
        if parts.capability_report.request_budget.is_some() {
            warnings.insert(1, OVERSIZED_SELECTION_HINT.to_string());
        }
        if !warnings.is_empty()
            && let Err(error) = forwarder
                .send_fresh_progress_notice(warnings.join("\n"))
                .await
        {
            tracing::warn!(
                session_id = %session.session_id,
                %error,
                "could not send the capability warnings to the ACP client"
            );
        }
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
        let path = self.readable_resource_path(&resource.uri)?;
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

        // Resolved again: the link may have been retargeted while the client
        // was being asked.
        let path = self.readable_resource_path(&resource.uri)?;
        tokio::fs::read_to_string(&path).await.map_err(|error| {
            AcpError::invalid_params().data(format!(
                "cannot read resource link {} at {}: {error}",
                resource.name,
                path.display()
            ))
        })
    }

    fn readable_resource_path(&self, uri: &str) -> Result<PathBuf, AcpError> {
        let path = resolve_resource_path(&self.workspace, &self.extra_read_roots, uri)?;
        if self.runner.execution_context().is_protected(&path) {
            return Err(AcpError::invalid_params()
                .data(format!("resource link is inside a protected path: {uri:?}")));
        }
        Ok(path)
    }

    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    pub(crate) fn forwarder_stop_token(&self) -> CancellationToken {
        self.forwarder_stop.clone()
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
        // Stop local permission requests before the runner closes operation-
        // owned children. The supervisor owns child approval withdrawal.
        self.cancel_all_child_permissions().await;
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
    pub(crate) async fn spawn_permission(
        self: &Arc<Self>,
        issuing_message_id: MessageId,
        request_id: String,
        call: ApprovalCall,
        identity: crate::event_map::AcpCallIdentity,
    ) -> Result<(), AcpError> {
        let Some(request_cancellation) = self.request_cancellation().await else {
            return Ok(());
        };
        let session = Arc::clone(self);
        let handle = tokio::spawn(async move {
            if let Some(decision) = session
                .ask_permission(
                    &call,
                    identity.id,
                    identity.meta,
                    session.current_turn_cancel().await,
                    Some(request_cancellation),
                )
                .await
                && let Err(error) = session
                    .runner
                    .resolve_approval_call(issuing_message_id, request_id, call.id, decision)
                    .await
            {
                tracing::debug!(
                    session_id = %session.session_id,
                    %error,
                    "permission result could not reach the agent actor"
                );
            }
        });
        self.retain_permission_handle(handle).await;
        Ok(())
    }

    /// Ask every member of one immutable child approval batch, then route the
    /// complete decision vector to the owning child in a single call.
    pub async fn spawn_child_permission(
        self: &Arc<Self>,
        id: SubagentId,
        request_id: String,
        calls: Vec<(ApprovalCall, String, Meta)>,
    ) -> Result<(), AcpError> {
        let Some(subagents) = self.subagents.as_ref() else {
            return Err(AcpError::internal_error()
                .data("subagent approval arrived without an ACP delegation handle"));
        };
        let key = (id.clone(), request_id.clone());
        let cancellation = CancellationToken::new();
        {
            let mut pending = self.child_permissions.lock().await;
            if pending.contains_key(&key) {
                return Err(
                    AcpError::internal_error().data("duplicate pending subagent approval request")
                );
            }
            pending.insert(key.clone(), cancellation.clone());
        }

        let subagents = subagents.clone();
        let session = Arc::clone(self);
        let task_cancellation = cancellation.clone();
        let request_cancellation = self.request_cancellation().await;
        let handle = tokio::spawn(async move {
            let requests = calls.into_iter().map(|(call, acp_id, meta)| {
                let session = Arc::clone(&session);
                let cancellation = task_cancellation.clone();
                let request_cancellation = request_cancellation.clone();
                async move {
                    let decision = session
                        .ask_permission(&call, acp_id, meta, cancellation, request_cancellation)
                        .await?;
                    Some((ToolCallId::new(call.id), decision))
                }
            });
            let decisions = join_all(requests).await;
            if !task_cancellation.is_cancelled() && decisions.iter().all(Option::is_some) {
                let decisions = decisions.into_iter().flatten().collect();
                match subagents
                    .resolve_child_approval(&id, &ToolCallId::new(request_id.clone()), decisions)
                    .await
                {
                    Ok(ApprovalRouteOutcome::Applied) => {}
                    Ok(ApprovalRouteOutcome::Withdrawn | ApprovalRouteOutcome::AlreadyResolved) => {
                        tracing::debug!(subagent_id = %id, "child approval was already withdrawn or resolved");
                    }
                    Err(error) => tracing::debug!(
                        subagent_id = %id,
                        %error,
                        "complete ACP approval batch could not reach its child"
                    ),
                }
            }
            let mut pending = session.child_permissions.lock().await;
            pending.remove(&key);
        });
        self.retain_permission_handle(handle).await;
        Ok(())
    }

    async fn ask_permission(
        &self,
        call: &ApprovalCall,
        acp_call_id: String,
        meta: Meta,
        cancellation: CancellationToken,
        request_cancellation: Option<RequestCancellation>,
    ) -> Option<ApprovalDecision> {
        let input = parse_tool_args(&call.args);
        let fields = ToolCallUpdateFields::new()
            .status(ToolCallStatus::Pending)
            .raw_input(input);
        let fields = match CallFields::of(call) {
            Some(shown) => fields
                .title(shown.title)
                .kind(shown.kind)
                .content(shown.content)
                .locations(shown.locations),
            None => fields.title(format!("{} ({})", call.name, call.reason)),
        };
        let tool_call =
            ToolCallUpdate::new(AcpToolCallId::new(acp_call_id), fields).meta(Some(meta));
        let request = RequestPermissionRequest::new(
            SessionId::new(self.session_id.clone()),
            tool_call,
            permission_options(call),
        );
        let sent = self.connection.send_request(request);
        let request_id = sent.id().clone();
        let response_future = sent.block_task();
        tokio::pin!(response_future);
        let parent_cancellation = async {
            match request_cancellation.as_ref() {
                Some(request_cancellation) => request_cancellation.cancelled().await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(parent_cancellation);
        let response = tokio::select! {
            response = &mut response_future => Some(response),
            _ = cancellation.cancelled() => None,
            _ = self.shutdown.cancelled() => None,
            _ = &mut parent_cancellation => None,
        };
        let Some(response) = response else {
            if let Err(error) = self.connection.send_cancel_request(request_id) {
                tracing::debug!(
                    session_id = %self.session_id,
                    tool = %call.name,
                    %error,
                    "ACP permission request cancellation could not reach the client"
                );
            }
            return None;
        };
        Some(match response {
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
        })
    }

    async fn retain_permission_handle(&self, handle: JoinHandle<()>) {
        let mut handles = self.permission_handles.lock().await;
        let mut pending = Vec::with_capacity(handles.len() + 1);
        for previous in handles.drain(..) {
            if previous.is_finished() {
                if let Err(error) = previous.await
                    && !error.is_cancelled()
                {
                    tracing::debug!(%error, "ACP permission task ended with a join error");
                }
            } else {
                pending.push(previous);
            }
        }
        if self.shutdown.is_cancelled() {
            handle.abort();
            if let Err(error) = handle.await
                && !error.is_cancelled()
            {
                tracing::debug!(%error, "permission task failed while ACP session was shutting down");
            }
        } else {
            pending.push(handle);
        }
        *handles = pending;
    }

    pub async fn withdraw_child_permission(&self, id: &SubagentId, request_id: &str) {
        if let Some(cancellation) = self
            .child_permissions
            .lock()
            .await
            .remove(&(id.clone(), request_id.to_string()))
        {
            cancellation.cancel();
        }
    }

    pub async fn cancel_child_permissions(&self, id: &SubagentId) {
        let request_ids: Vec<String> = self
            .child_permissions
            .lock()
            .await
            .keys()
            .filter(|&(child_id, _)| child_id == id)
            .map(|(_, request_id)| request_id.clone())
            .collect();
        for request_id in request_ids {
            self.withdraw_child_permission(id, &request_id).await;
        }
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
        self.runner
            .execution_context()
            .background_commands()
            .close_admission();
        self.shutdown.cancel();
        self.cancel_all_child_permissions().await;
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

        if let Some(subagents) = self.subagents.as_ref() {
            let report = subagents.shutdown_all(SUBAGENT_JOIN_TIMEOUT).await;
            for child in report.children {
                tracing::warn!(
                    session_id = %self.session_id,
                    subagent_id = %child.id,
                    outcome = ?child.outcome,
                    "ACP shutdown child outcome"
                );
            }
        }

        if let Err(error) = self.runner.shutdown().await {
            tracing::debug!(%error, session_id = %self.session_id, "agent actor was already unavailable during ACP shutdown");
        }

        let engine = self.engine_handle.lock().await.take();
        join_or_abort("acp-engine", engine).await;

        if self
            .runner
            .execution_context()
            .background_commands()
            .drain_within(SUBAGENT_DRAIN_TIMEOUT)
            .await
            != pluto_engine::tools::BackgroundDrain::Settled
        {
            tracing::warn!(
                session_id = %self.session_id,
                "ACP shutdown background commands did not drain"
            );
        }

        if let Some(subagents) = self.subagents.as_ref() {
            let report = subagents.drain_retained(SUBAGENT_DRAIN_TIMEOUT).await;
            for child in report.children {
                tracing::warn!(
                    session_id = %self.session_id,
                    subagent_id = %child.id,
                    outcome = ?child.outcome,
                    "ACP shutdown retained child owner"
                );
            }
            for (id, mutation) in report.mutations {
                if mutation != pluto_engine::tools::context::MutationDrain::Settled {
                    tracing::warn!(
                        session_id = %self.session_id,
                        subagent_id = %id,
                        mutation = ?mutation,
                        "ACP shutdown retained child mutation"
                    );
                }
            }
        }

        // Keep the forwarder draining while child owners and the root actor
        // publish their final relay events. The transport may already be
        // closed, but EventForwarder continues consuming in that case.
        self.forwarder_stop.cancel();
        let forwarder = self.forwarder_handle.lock().await.take();
        join_or_abort("acp-forwarder", forwarder).await;

        // Last, because the actor and its children use their tools. The manager
        // logs the servers that did not stop.
        self.mcp.shutdown().await;
    }

    async fn cancel_all_child_permissions(&self) {
        let pending = {
            let mut pending = self.child_permissions.lock().await;
            std::mem::take(&mut *pending)
        };
        for cancellation in pending.into_values() {
            cancellation.cancel();
        }
    }
}

fn resolve_resource_path(
    workspace: &Path,
    extra_read_roots: &[PathBuf],
    uri: &str,
) -> Result<PathBuf, AcpError> {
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
            // The client would follow a dangling link to a target nothing checked.
            if std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_symlink()) {
                return Err(AcpError::invalid_params().data(format!(
                    "resource link is a symlink that does not resolve: {uri:?}"
                )));
            }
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
    if !std::iter::once(&workspace)
        .chain(extra_read_roots.iter())
        .any(|root| resolved.starts_with(root))
    {
        return Err(AcpError::invalid_params().data(format!(
            "resource link is outside the session read roots: {uri:?}"
        )));
    }
    Ok(resolved)
}

const ALLOW_ONCE: &str = "allow_once";
const ALLOW_SESSION: &str = "allow_session";
const ALLOW_WORKSPACE: &str = "allow_workspace";
const DENY: &str = "deny";

/// Decodes any known option id, offered or not: the engine checks the choice
/// against its offer and refuses the call when they disagree.
fn permission_decision(outcome: RequestPermissionOutcome) -> ApprovalDecision {
    match outcome {
        RequestPermissionOutcome::Cancelled => ApprovalDecision::Deny,
        RequestPermissionOutcome::Selected(SelectedPermissionOutcome { option_id, .. }) => {
            match option_id.to_string().as_str() {
                ALLOW_ONCE => ApprovalDecision::AllowOnce,
                ALLOW_SESSION => ApprovalDecision::AllowSession,
                ALLOW_WORKSPACE => ApprovalDecision::AllowWorkspace,
                DENY => ApprovalDecision::Deny,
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

fn permission_options(call: &ApprovalCall) -> Vec<PermissionOption> {
    call.offer()
        .choices()
        .map(|choice| permission_option(choice, call.external_files()))
        .collect()
}

fn permission_option(
    choice: ApprovalDecision,
    files: Option<&ExternalFilesView>,
) -> PermissionOption {
    // Both reusable choices are `AllowAlways` to ACP; the ids keep their
    // process and workspace lifetimes apart when the result is decoded.
    let (id, name, kind) = match choice {
        ApprovalDecision::AllowOnce => (
            ALLOW_ONCE,
            files.map_or_else(|| ALLOW_ONCE_NAME.to_string(), once_name),
            PermissionOptionKind::AllowOnce,
        ),
        ApprovalDecision::AllowSession => (
            ALLOW_SESSION,
            files
                .and_then(session_name)
                .unwrap_or_else(|| ALLOW_SESSION_NAME.to_string()),
            PermissionOptionKind::AllowAlways,
        ),
        ApprovalDecision::AllowWorkspace => (
            ALLOW_WORKSPACE,
            "Allow for this project (8h)".to_string(),
            PermissionOptionKind::AllowAlways,
        ),
        ApprovalDecision::Deny => (DENY, "Deny".to_string(), PermissionOptionKind::RejectOnce),
    };
    PermissionOption::new(id, name, kind)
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

#[cfg(test)]
mod resource_path_tests {
    use super::resolve_resource_path;
    use std::path::PathBuf;

    #[test]
    fn resource_links_accept_additional_roots_and_reject_symlink_escapes() {
        let base = tempfile::tempdir().expect("base directory");
        let workspace = base.path().join("workspace");
        let extra = base.path().join("extra");
        let outside = base.path().join("outside");
        std::fs::create_dir_all(&workspace).expect("workspace directory");
        std::fs::create_dir_all(&extra).expect("additional directory");
        std::fs::create_dir_all(&outside).expect("outside directory");
        std::fs::write(extra.join("inside.txt"), "inside").expect("additional file");
        std::fs::write(outside.join("secret.txt"), "outside").expect("outside file");
        let extra = std::fs::canonicalize(extra).expect("canonical additional directory");
        let workspace = std::fs::canonicalize(workspace).expect("canonical workspace");
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.join("secret.txt"), extra.join("escape.txt"))
            .expect("symlink outside the root");

        let link = url::Url::from_file_path(extra.join("inside.txt")).expect("file URI");
        let resolved =
            resolve_resource_path(&workspace, std::slice::from_ref(&extra), link.as_str())
                .expect("file link in an additional root");
        assert_eq!(resolved, extra.join("inside.txt"));

        #[cfg(unix)]
        {
            let link = url::Url::from_file_path(extra.join("escape.txt")).expect("file URI");
            let error = resolve_resource_path(&workspace, &[PathBuf::from(&extra)], link.as_str())
                .expect_err("symlink outside every root");
            assert!(format!("{error:?}").contains("outside the session read roots"));
        }
    }
}
