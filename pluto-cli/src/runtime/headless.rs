use std::collections::BTreeMap;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{SecondsFormat, Utc};
use pluto_engine::agent::{
    AgentEvent, ApprovalDecision, BudgetUsage, CompactionFailure, PromptTurnBudget, ToolStatus,
};
use pluto_engine::config::{EngineConfig, ModelDescriptor};
use pluto_engine::history::SubagentMode;
use pluto_engine::history::{History, WorkspaceKey};
use pluto_engine::identity::SubagentId;
use pluto_engine::mcp::McpRuntimeInput;
use pluto_engine::providers;
use pluto_engine::providers::ToolCallId;
use pluto_engine::runtime::HeadlessOptions;
use pluto_engine::tools::subagent::{
    ApprovalRouteOutcome, CleanupEventOutcome, CleanupIncompleteReason, SubagentEvent,
    SubagentStatus,
};
use pluto_engine::tools::{ALL_APPROVAL_REASONS, ApprovalPolicy, ApprovalReason, MutationDrain};

use crate::paths::HostPaths;
use serde::Serialize;

use super::interrupt::interrupted;
use super::session;
use crate::config::ensure_config_file;
use crate::paths::StateLayout;

/// The approval reasons are a closed enum in the schema, so a new reason needs
/// a new version. Older schema files stay on disk unchanged as historical
/// contracts; the binary emits the newest only.
///
/// `progress` and `session_diff` are listed from v3. Some v2 streams carry
/// `session_diff`, which the v2 enum does not list, so they do not validate
/// against v2.
const EVENT_SCHEMA: &str = "pluto.events/v6";

/// One rendered `/diff` file in a `SessionDone` payload: the workspace-relative
/// path, what the session did to it, and the unified diff against the session
/// floor. This is the headless surface over the same engine query the TUI
/// `/diff` block renders.
#[derive(Serialize)]
struct DiffBlock {
    path: String,
    operation: String,
    lines_added: usize,
    lines_removed: usize,
    diff: String,
}

#[derive(Debug, Default)]
struct RunArgs {
    prompt_file: Option<PathBuf>,
    workspace: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    events: Option<PathBuf>,
    model: Option<String>,
    base_url: Option<String>,
    api_key_env: Option<String>,
    provider_id: Option<String>,
    // Each budget dimension overrides independently: a caller raising the
    // model-request ceiling must not silently reset the others to their defaults.
    max_model_requests: Option<NonZeroUsize>,
    max_active_secs: Option<NonZeroU64>,
    max_model_silence_secs: Option<NonZeroU64>,
    max_total_tokens: Option<NonZeroU64>,
    command_timeout_secs: Option<u64>,
    max_output_bytes: Option<usize>,
    max_file_bytes: Option<usize>,
    yolo: bool,
    /// Run commands unconfined, restoring pre-sandbox behavior. A sandboxed
    /// call then requires host approval, which headless has no channel for and
    /// therefore denies.
    no_sandbox: bool,
    /// Narrows the recorded session diff to one path (`--diff <path>`); the
    /// whole workspace's changes are recorded when absent.
    diff: Option<String>,
    /// Context window to size the history budget against, overriding the
    /// catalog.
    ///
    /// The interactive frontend has `[ui] context_limit`; headless had no
    /// equivalent and took the catalog's word, which left the compaction
    /// threshold unreachable without a conversation the size of a real
    /// window. Same precedence as the interactive setting: a stated intent
    /// outranks the catalog.
    context_limit: Option<u32>,
}

#[derive(Debug, Clone)]
struct ResolvedRuntime {
    provider_id: String,
    /// The wire model name the endpoint is called with.
    model: String,
    /// The catalog key `model` was resolved from, when it came from the shared
    /// model selection rather than from endpoint flags.
    ///
    /// Kept separate because only this one indexes `[models]`: the wire name is
    /// what the provider answers to, and looking the descriptor up by it finds
    /// nothing, which is how a run silently falls back to the default window.
    catalog_id: Option<String>,
    /// Validated `[providers.*.extra_body]` of the endpoint `model` resolved
    /// through, if any.
    extra_body: Option<pluto_engine::providers::openai::ExtraBody>,
    base_url: String,
    api_key_env: String,
    budget: PromptTurnBudget,
    command_timeout_secs: u64,
    max_output_bytes: usize,
    max_file_bytes: usize,
    sandbox_runner: Option<pluto_engine::config::SandboxRunnerConfig>,
    no_sandbox: bool,
}

#[derive(Serialize)]
struct EventRecord<'a> {
    schema_version: &'static str,
    sequence: u64,
    timestamp: String,
    session_id: &'a str,
    pluto_version: &'static str,
    provider_id: &'a str,
    model_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    subagent_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_session_id: Option<&'a str>,
    #[serde(flatten)]
    event: EventData,
}

/// `EnumDiscriminants` exists for the schema conformance test, which needs the
/// *complete* variant set rather than whatever a hand-written sample list
/// happens to contain. Matching on an instance forces a new variant to be
/// named; only iterating the discriminants forces it to be sampled and
/// published as well.
#[derive(Serialize, strum::EnumDiscriminants)]
#[strum_discriminants(name(EventKind), derive(strum::EnumIter))]
#[serde(tag = "kind", rename_all = "snake_case")]
enum EventData {
    SessionStarted,
    UserPrompt {
        content: String,
    },
    AssistantDelta {
        content: String,
    },
    ToolStarted {
        id: String,
        name: String,
        args: String,
    },
    ToolResult {
        id: String,
        name: String,
        output: String,
        status: &'static str,
    },
    ApprovalDenied {
        request_id: String,
        calls: usize,
        reasons: Vec<ApprovalReason>,
    },
    Usage {
        input_tokens: u64,
        output_tokens: u64,
        /// The share of `input_tokens` the provider served from cache. Emitted
        /// as its own field rather than subtracted from `input_tokens`, which
        /// stays the full billed count — a consumer that wants the uncached
        /// share can subtract, but one that wanted the total could not have
        /// recovered it.
        cached_input_tokens: u64,
        /// Input tokens written to cache on this request. A run showing writes
        /// on every request and reads on none is a caching failure, and that is
        /// only visible with both numbers.
        cache_write_tokens: u64,
    },
    AuxiliaryUsage {
        input_tokens: u64,
        output_tokens: u64,
        cached_input_tokens: u64,
        cache_write_tokens: u64,
    },
    Error {
        message: String,
    },
    Progress {
        message: String,
    },
    /// A summarizing compaction started. Recorded as its own event rather than
    /// a `Progress` string so a consumer can bracket the interval and tell a
    /// summarization that never completed from one that failed.
    ContextCompacting,
    ContextCompacted {
        reclaimed_bytes: usize,
        covered_entries: usize,
    },
    ContextCompactionFailed {
        reason: CompactionFailure,
        message: String,
        elided: usize,
        dropped: usize,
    },
    SessionDiff {
        path: Option<String>,
        files: Vec<DiffBlock>,
    },
    /// A budget could not be enforced as configured. Nonterminal — the run
    /// continues and still reaches one of the terminal statuses below.
    Warning {
        warning: &'static str,
        message: &'static str,
    },
    BudgetExhausted {
        budget: &'static str,
        limit: u64,
        usage: BudgetUsage,
    },
    SubagentSpawned {
        ordinal: u16,
        agent: String,
        title: String,
        mode: &'static str,
        child_session_id: String,
        parent_issuing_message_id: i64,
        parent_call_id: String,
    },
    SubagentState {
        ordinal: u16,
        agent: String,
        title: String,
        status: &'static str,
        terminal_status: Option<pluto_engine::history::SubagentTerminalStatus>,
    },
    SubagentTerminal {
        status: pluto_engine::history::SubagentTerminalStatus,
        tracked_file_count: usize,
        shared_file_count: usize,
        verification_count: usize,
        unresolved_count: usize,
        outcome_truncated: bool,
        usage: BudgetUsage,
    },
    SubagentCleanup {
        id: String,
        outcome: &'static str,
        reason: Option<&'static str>,
    },
    SubagentMessage {
        request_id: String,
        disposition: &'static str,
        reason: Option<&'static str>,
        text_bytes: usize,
    },
    SubagentApproval {
        request_id: String,
        decision: &'static str,
        route: &'static str,
        route_error: Option<String>,
        calls: usize,
        reasons: Vec<ApprovalReason>,
    },
    SubagentTurnStatus {
        status: &'static str,
    },
    SubagentNotice {
        message: String,
    },
    SubagentError {
        message: String,
    },
    SubagentBudgetExhausted {
        budget: &'static str,
        limit: u64,
        usage: BudgetUsage,
    },
    SubagentUnscoped {
        id: String,
        ordinal: u16,
        event: &'static str,
        reason: &'static str,
    },
    Terminal {
        status: &'static str,
    },
}

struct Recorder {
    writer: BufWriter<File>,
    sequence: u64,
    session_id: String,
    runtime: ResolvedRuntime,
}

#[derive(Debug, Clone)]
struct ChildEventScope {
    subagent_id: String,
    parent_session_id: String,
    session_id: String,
    model_id: String,
}

impl ChildEventScope {
    fn event_scope(&self) -> EventScope<'_> {
        EventScope {
            subagent_id: &self.subagent_id,
            parent_session_id: &self.parent_session_id,
            session_id: &self.session_id,
            model_id: &self.model_id,
        }
    }
}

#[derive(Clone, Copy)]
struct EventScope<'a> {
    subagent_id: &'a str,
    parent_session_id: &'a str,
    session_id: &'a str,
    model_id: &'a str,
}

struct SubagentMessageRecord<'a> {
    scope: Option<&'a ChildEventScope>,
    id: &'a str,
    ordinal: u16,
    request_id: String,
    disposition: &'static str,
    reason: Option<&'static str>,
    text_bytes: usize,
}

impl Recorder {
    fn create(path: &Path, session_id: String, runtime: ResolvedRuntime) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        Ok(Self {
            writer: BufWriter::new(
                File::create(path)
                    .with_context(|| format!("unable to create event file {}", path.display()))?,
            ),
            sequence: 0,
            session_id,
            runtime,
        })
    }

    fn record(&mut self, event: EventData) -> Result<()> {
        self.record_scoped(event, None)
    }

    fn record_scoped(&mut self, event: EventData, scope: Option<EventScope<'_>>) -> Result<()> {
        self.sequence += 1;
        serde_json::to_writer(
            &mut self.writer,
            &EventRecord {
                schema_version: EVENT_SCHEMA,
                sequence: self.sequence,
                timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
                session_id: scope.map_or(&self.session_id, |scope| scope.session_id),
                pluto_version: env!("CARGO_PKG_VERSION"),
                provider_id: &self.runtime.provider_id,
                model_id: scope.map_or(&self.runtime.model, |scope| scope.model_id),
                subagent_id: scope.map(|scope| scope.subagent_id),
                parent_session_id: scope.map(|scope| scope.parent_session_id),
                event,
            },
        )?;
        self.writer.write_all(b"\n")?;
        self.writer.flush()?;
        Ok(())
    }
}

pub async fn run(raw_args: &[String]) -> i32 {
    match run_inner(raw_args, McpRuntimeInput::default()).await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("pluto run: {error:#}");
            1
        }
    }
}

async fn run_inner(raw_args: &[String], mcp: McpRuntimeInput) -> Result<i32> {
    let args = parse_args(raw_args)?;
    // The global root supplies config, credentials and the model cache.
    // `--state-dir` overrides only where this run's database lives.
    let global = StateLayout::from_home()?;
    let config = load_optional_config(&global)?;
    let sandbox_runner = config.tools.sandbox_runner.clone();
    let no_sandbox = args.no_sandbox;
    let credentials = pluto_engine::credentials::load(global.credentials());
    let model_descriptors =
        config.model_descriptors_with(&pluto_engine::models::load(global.models()));
    let mut runtime = resolve_runtime(&args, &config, &model_descriptors)?;
    runtime.sandbox_runner = sandbox_runner;
    runtime.no_sandbox = no_sandbox;
    let prompt_file = required_path(args.prompt_file, "--prompt-file")?;
    let workspace = required_path(args.workspace, "--workspace")?;
    let state_dir = required_path(args.state_dir, "--state-dir")?;
    let events_path = required_path(args.events, "--events")?;
    let workspace = fs::canonicalize(&workspace)
        .with_context(|| format!("invalid workspace {}", workspace.display()))?;
    ensure_external_path(&workspace, &state_dir, "state directory")?;
    ensure_external_path(&workspace, &events_path, "event file")?;
    fs::create_dir_all(&state_dir)?;

    let configured_key = config
        .providers
        .get(&runtime.provider_id)
        .and_then(|endpoint| endpoint.api_key.as_ref());
    let api_key = providers::resolve_credential_for_endpoint(
        &runtime.provider_id,
        &runtime.api_key_env,
        configured_key,
        &credentials,
    )?;
    let prompt = fs::read_to_string(&prompt_file)
        .with_context(|| format!("unable to read prompt file {}", prompt_file.display()))?;
    if prompt.trim().is_empty() {
        bail!("prompt file is empty");
    }

    // `pluto.db` inside the override directory. A `visor.db` there is not
    // opened and not merged.
    let db_path = StateLayout::at(&state_dir).db();
    let store = Arc::new(History::connect(&db_path).await?);
    let history = Arc::clone(&store);
    let workspace_key = WorkspaceKey::new(&workspace);
    let approval = if args.yolo {
        ApprovalPolicy::AutoApprove
    } else {
        config.tools.approval
    };
    let host_paths = HostPaths::from_home()?;
    let mut runtime_options = HeadlessOptions::new(
        store,
        workspace,
        runtime.provider_id.clone(),
        runtime.model.clone(),
        runtime.base_url.clone(),
        api_key.expose().to_owned(),
        runtime.api_key_env.clone(),
    )
    .with_prompt_turn_budget(runtime.budget)
    .with_tool_limits(
        Duration::from_secs(runtime.command_timeout_secs),
        runtime.max_output_bytes,
        runtime.max_file_bytes,
    )
    .with_approval(approval)
    .with_access(config.access.clone())
    .with_instructions(config.instructions.clone())
    .with_protected_roots(host_paths.protected_roots)
    .with_prompt_sources(host_paths.prompt_sources)
    .with_extra_body(runtime.extra_body.clone())
    .with_retry_policy(
        config
            .runtime
            .as_ref()
            .map(|runtime| runtime.retry)
            .unwrap_or_default(),
    )
    // `[ui] context_limit` is interactive-frontend configuration that headless
    // does not load, so `--context-limit` is the explicit equivalent and the
    // catalog is the fallback.
    .with_model_context(pluto_engine::runtime::ModelContext::for_model(
        args.context_limit,
        runtime
            .catalog_id
            .as_deref()
            .and_then(|id| model_descriptors.get(id)),
    ))
    .with_mcp(mcp);
    if let Some(web_search) = &config.tools.web_search {
        runtime_options = runtime_options.with_web_search(web_search.clone(), credentials.clone());
    }
    if runtime.no_sandbox {
        runtime_options = runtime_options.without_sandbox();
    }
    if let Some(sandbox_runner) = &runtime.sandbox_runner {
        runtime_options = runtime_options.with_sandbox_runner(
            sandbox_runner.executable.clone(),
            sandbox_runner.args.clone(),
        )?;
    }
    let starts_mcp_servers = runtime_options.starts_mcp_servers();
    let parts = tokio::select! {
        parts = pluto_engine::runtime::build_headless(runtime_options) => parts?,
        () = interrupted(starts_mcp_servers) => return Ok(130),
    };
    // Straight to stderr: a `Notice` event is terminal here and would end the
    // run before the first model turn.
    for line in parts.capability_report.warning_lines() {
        eprintln!("pluto run: {line}");
    }
    let mut runtime_session = session::RuntimeSession::new(parts);
    let outcome = run_session(
        &mut runtime_session,
        &history,
        &workspace_key,
        &events_path,
        runtime,
        prompt,
        args.diff,
    )
    .await;
    runtime_session.shutdown_mcp().await;
    outcome
}

/// Runs the prompt and stops the actor and its children, but not the MCP
/// servers.
async fn run_session(
    runtime_session: &mut session::RuntimeSession,
    history: &History,
    workspace_key: &WorkspaceKey,
    events_path: &Path,
    runtime: ResolvedRuntime,
    prompt: String,
    diff: Option<String>,
) -> Result<i32> {
    let runner = Arc::clone(runtime_session.runner());
    let subagents = runtime_session.subagents().cloned();
    let mut event_rx = runtime_session.take_event_rx()?;
    let input_rx = runtime_session.take_input_rx()?;
    let session_id = uuid::Uuid::new_v4().to_string();
    history.register_session(&session_id, workspace_key).await?;
    let mut recorder = Recorder::create(events_path, session_id.clone(), runtime)?;
    recorder.record(EventData::SessionStarted)?;
    recorder.record(EventData::UserPrompt {
        content: prompt.clone(),
    })?;

    let loop_runner = Arc::clone(&runner);
    let loop_session = session_id.clone();
    let mut loop_handle =
        tokio::spawn(async move { loop_runner.run_loop(&loop_session, input_rx).await });
    runner.prompt(prompt).await?;
    let mut final_text = String::new();
    let mut child_scopes = HashMap::new();
    let mut terminal_status = None;
    let mut record_final_diff = false;

    let run_result = async {
        loop {
            tokio::select! {
                result = &mut loop_handle => {
                    let message = match result {
                        Ok(Ok(())) => "agent loop stopped before a terminal event".to_string(),
                        Ok(Err(error)) => format!("agent loop failed: {error:#}"),
                        Err(error) => format!("agent loop task failed: {error}"),
                    };
                    eprintln!("pluto infrastructure: {message}");
                    recorder.record(EventData::Error { message })?;
                    terminal_status = Some("infrastructure_failure");
                    return Ok(1);
                }
                signal = tokio::signal::ctrl_c() => {
                    signal.context("unable to install cancellation handler")?;
                    runner.cancel().await?;
                }
                event = event_rx.recv() => {
                    let Some(event) = event else {
                        bail!("agent event channel closed before a terminal event");
                    };
                    match event {
                        AgentEvent::TextChunk(content) => {
                            final_text.push_str(&content);
                            recorder.record(EventData::AssistantDelta { content })?;
                        }
                        AgentEvent::ReasoningChunk(_) => {}
                        // This is a volatile UI liveness receipt while the model
                        // assembles hidden tool arguments. Recording it would add
                        // a non-executable pseudo-call to the stable JSONL schema;
                        // the real call remains `ToolStarted` below.
                        AgentEvent::ToolCallPreparing { .. } => {}
                        AgentEvent::ApprovalRequested {
                            issuing_message_id,
                            request_id,
                            calls,
                        } => {
                            // Headless mode has no authenticated human interaction
                            // channel. Fail closed and return tool errors to the
                            // model instead of inventing an implicit approval flag.
                            recorder.record(EventData::ApprovalDenied {
                                request_id: request_id.clone(),
                                calls: calls.len(),
                                reasons: calls.iter().map(|call| call.reason).collect(),
                            })?;
                            runner
                                .resolve_approval(
                                    issuing_message_id,
                                    request_id,
                                    ApprovalDecision::Deny,
                                )
                                .await?;
                        }
                        // The roster only exists to let the TUI group calls it has
                        // not seen start yet. The JSONL already carries every call
                        // individually as `ToolStarted`, so recording it would add
                        // a redundant event to a stable schema.
                        AgentEvent::ToolBatch { .. } => {}
                        AgentEvent::ToolStarted { id, name, args } => {
                            recorder.record(EventData::ToolStarted { id, name, args })?;
                        }
                        AgentEvent::ToolResult { id, name, output, status } => {
                            recorder.record(EventData::ToolResult {
                                id,
                                name,
                                output,
                                status: match status {
                                    ToolStatus::Ok => "ok",
                                    ToolStatus::Err => "error",
                                    ToolStatus::Cancelled => "cancelled",
                                },
                            })?;
                        }
                        AgentEvent::StreamUsage {
                            input_tokens,
                            output_tokens,
                            cached_input_tokens,
                            cache_write_tokens,
                        } => {
                            recorder.record(EventData::Usage {
                                input_tokens,
                                output_tokens,
                                cached_input_tokens: cached_input_tokens.unwrap_or(0),
                                cache_write_tokens,
                            })?;
                        }
                        AgentEvent::AuxiliaryUsage { usage: Some(usage) } => {
                            recorder.record(EventData::AuxiliaryUsage {
                                input_tokens: usage.input_tokens,
                                output_tokens: usage.output_tokens,
                                cached_input_tokens: usage.cached_input_tokens.unwrap_or(0),
                                cache_write_tokens: usage.cache_write_tokens,
                            })?;
                        }
                        AgentEvent::AuxiliaryUsage { usage: None }
                        | AgentEvent::RequestUsageUnreported
                        | AgentEvent::ContextSnapshot(_) => {}
                        AgentEvent::Subagent { id, ordinal, event } => {
                            record_subagent_event(
                                &mut recorder,
                                &mut child_scopes,
                                &session_id,
                                subagents.as_ref(),
                                id,
                                ordinal,
                                *event,
                            )
                            .await?;
                        }
                        AgentEvent::BudgetWarning(warning) => {
                            eprintln!("pluto: {}", warning.message());
                            recorder.record(EventData::Warning {
                                warning: warning.as_str(),
                                message: warning.message(),
                            })?;
                        }
                        // Terminal, but not a failure: the run stopped because it
                        // used its allowance. Distinct from both `completed` and
                        // `faulted` so a caller can tell "the task is done" from
                        // "the task needs more budget" without parsing prose, and
                        // exit code 3 says the same thing to a shell.
                        AgentEvent::BudgetExhausted { kind, limit, usage } => {
                            eprintln!(
                                "pluto: stopped after exhausting its {} budget ({limit})",
                                kind.label()
                            );
                            recorder.record(EventData::BudgetExhausted {
                                budget: kind.as_str(),
                                limit,
                                usage,
                            })?;
                            terminal_status = Some("budget_exhausted");
                            return Ok(3);
                        }
                        AgentEvent::PromptTurnComplete { response: _ } => {
                            // Record the request-end diff (when `--diff` was given)
                            // before the terminal event, so a consumer sees the
                            // final state this run produced.
                            record_final_diff = true;
                            terminal_status = Some("completed");
                            return Ok(0);
                        }
                        AgentEvent::PromptTurnCancelled => {
                            terminal_status = Some("cancelled");
                            return Ok(130);
                        }
                        // Headless is launched with one agent on one model and
                        // never switches, so these cannot occur here.
                        AgentEvent::ModelSwitchAccepted { .. }
                        | AgentEvent::ModelSwitchRejected { .. }
                        | AgentEvent::AgentSwitchAccepted { .. }
                        | AgentEvent::AgentSwitchQueued { .. }
                        | AgentEvent::AgentSwitchRejected { .. }
                        | AgentEvent::SteerQueued { .. }
                        | AgentEvent::SteerApplied { .. }
                        | AgentEvent::SteerRejected { .. } => {}
                        // A terminal, reply-less outcome is still a completed turn
                        // in headless terms — there is simply nothing to write to
                        // stdout. The reason goes to stderr so the run does not
                        // exit 0 with no explanation anywhere.
                        AgentEvent::Notice(message) => {
                            eprintln!("pluto: {message}");
                            terminal_status = Some("completed");
                            return Ok(0);
                        }
                        // Context trimming and similar diagnostics are progress
                        // from an active turn. They must not terminate a
                        // headless run before the model's actual response.
                        AgentEvent::Progress(message) => {
                            eprintln!("pluto: {message}");
                            recorder.record(EventData::Progress { message })?;
                        }
                        // Waiting for owned children and ending that wait are
                        // lifecycle progress inside one prompt, not turn
                        // boundaries in the headless event log.
                        AgentEvent::ChildrenWaitStarted => {
                            let message = "Waiting for subagents".to_string();
                            eprintln!("pluto: {message}");
                            recorder.record(EventData::Progress { message })?;
                        }
                        AgentEvent::ChildrenWaitEnded => {
                            let message = "Finished waiting for subagents".to_string();
                            eprintln!("pluto: {message}");
                            recorder.record(EventData::Progress { message })?;
                        }
                        // Nonterminal, exactly like `Progress`: compaction happens
                        // inside a turn that is still waiting for the model.
                        AgentEvent::ContextCompacting => {
                            eprintln!("pluto: Summarizing context…");
                            recorder.record(EventData::ContextCompacting)?;
                        }
                        AgentEvent::ContextCompacted {
                            reclaimed_bytes,
                            covered_entries,
                        } => {
                            eprintln!(
                                "pluto: Context summarized ({covered_entries} entries, \
                                 {} KB reclaimed)",
                                reclaimed_bytes / 1024
                            );
                            recorder.record(EventData::ContextCompacted {
                                reclaimed_bytes,
                                covered_entries,
                            })?;
                        }
                        AgentEvent::ContextCompactionFailed {
                            reason,
                            elided,
                            dropped,
                        } => {
                            let message = reason.message();
                            eprintln!(
                                "pluto: context summarization failed — {message}; trimmed instead \
                                 (elided {elided}, dropped {dropped})"
                            );
                            recorder.record(EventData::ContextCompactionFailed {
                                reason,
                                message,
                                elided,
                                dropped,
                            })?;
                        }
                        AgentEvent::Error(message) => {
                            eprintln!("pluto agent: {message}");
                            recorder.record(EventData::Error { message })?;
                            terminal_status = Some("faulted");
                            return Ok(2);
                        }
                    }
                }
            }
        }
    }
    .await;
    shutdown_actor(
        &runner,
        &mut loop_handle,
        &mut event_rx,
        &mut recorder,
        &mut child_scopes,
        &session_id,
        subagents.as_ref(),
    )
    .await;
    if let Ok(code) = &run_result {
        if record_final_diff {
            record_diff(diff, &runner, &mut recorder).await?;
        }
        if let Some(status) = terminal_status {
            recorder.record(EventData::Terminal { status })?;
        }
        if matches!(*code, 0 | 3) {
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(final_text.as_bytes())?;
            stdout.flush()?;
        }
    }
    run_result
}

/// Render the session's cumulative diff into the event stream when `--diff`
/// asked for it. A no-op otherwise, so the flag and the default stay coupled.
/// Rendered files only; the headless stream has no surface for per-file errors.
/// A failure to render is logged and skipped, never fatal.
async fn record_diff(
    path: Option<String>,
    runner: &Arc<pluto_engine::agent::AgentRunner>,
    recorder: &mut Recorder,
) -> Result<()> {
    let Some(path) = path else {
        return Ok(());
    };
    let outcomes = match runner.workspace_diff(Some(&path)).await {
        Ok(outcomes) => outcomes,
        Err(error) => {
            tracing::warn!(%error, "could not render --diff session changes");
            return Ok(());
        }
    };
    let files: Vec<DiffBlock> = outcomes
        .iter()
        .filter_map(|outcome| match outcome {
            pluto_engine::tools::DiffOutcome::Rendered {
                path,
                operation,
                diff,
            } => Some(DiffBlock {
                path: path.clone(),
                operation: operation.report_operation().to_string(),
                lines_added: diff.lines_added,
                lines_removed: diff.lines_removed,
                diff: diff.text.clone(),
            }),
            pluto_engine::tools::DiffOutcome::Error { .. } => None,
        })
        .collect();
    recorder.record(EventData::SessionDiff {
        path: Some(path),
        files,
    })?;
    Ok(())
}

async fn record_subagent_event(
    recorder: &mut Recorder,
    scopes: &mut HashMap<String, ChildEventScope>,
    root_session_id: &str,
    runtime: Option<&pluto_engine::agent::SubagentRuntimeHandle>,
    id: SubagentId,
    ordinal: u16,
    event: SubagentEvent,
) -> Result<()> {
    let id_string = id.to_string();
    match event {
        SubagentEvent::Spawned {
            snapshot,
            occurrence,
            model,
            child_session_id,
        } => {
            if snapshot.id != id
                || snapshot.ordinal != ordinal
                || occurrence.parent_session_id != root_session_id
            {
                return record_unscoped_subagent(
                    recorder,
                    &id_string,
                    ordinal,
                    "spawned",
                    "spawn_scope_mismatch",
                );
            }
            let scope = ChildEventScope {
                subagent_id: id_string,
                parent_session_id: occurrence.parent_session_id,
                session_id: child_session_id.clone(),
                model_id: model,
            };
            recorder.record_scoped(
                EventData::SubagentSpawned {
                    ordinal,
                    agent: bounded_event_text(&snapshot.agent, 160),
                    title: bounded_event_text(&snapshot.title, 120),
                    mode: delegate_mode_label(snapshot.mode),
                    child_session_id,
                    parent_issuing_message_id: occurrence.issuing_message_id.as_i64(),
                    parent_call_id: bounded_event_text(occurrence.call_id.as_str(), 512),
                },
                Some(scope.event_scope()),
            )?;
            scopes.insert(scope.subagent_id.clone(), scope);
        }
        SubagentEvent::State(snapshot) => {
            if snapshot.id != id || snapshot.ordinal != ordinal {
                return record_unscoped_subagent(
                    recorder,
                    &id_string,
                    ordinal,
                    "state",
                    "child_identity_mismatch",
                );
            }
            let Some(scope) = scopes.get(&id_string) else {
                return record_unscoped_subagent(
                    recorder,
                    &id_string,
                    ordinal,
                    "state",
                    "spawn_metadata_missing",
                );
            };
            let (status, terminal_status) = child_status(&snapshot.status);
            recorder.record_scoped(
                EventData::SubagentState {
                    ordinal,
                    agent: bounded_event_text(&snapshot.agent, 160),
                    title: bounded_event_text(&snapshot.title, 120),
                    status,
                    terminal_status,
                },
                Some(scope.event_scope()),
            )?;
        }
        SubagentEvent::Inner(inner) => {
            let Some(scope) = scopes.get(&id_string) else {
                return record_unscoped_subagent(
                    recorder,
                    &id_string,
                    ordinal,
                    "inner",
                    "spawn_metadata_missing",
                );
            };
            record_subagent_inner_event(recorder, scope, runtime, &id, *inner).await?;
        }
        SubagentEvent::Terminal {
            snapshot,
            outcome,
            usage,
        } => {
            if snapshot.id != id || snapshot.ordinal != ordinal {
                return record_unscoped_subagent(
                    recorder,
                    &id_string,
                    ordinal,
                    "terminal",
                    "child_identity_mismatch",
                );
            }
            let Some(scope) = scopes.get(&id_string) else {
                return record_unscoped_subagent(
                    recorder,
                    &id_string,
                    ordinal,
                    "terminal",
                    "spawn_metadata_missing",
                );
            };
            recorder.record_scoped(
                EventData::SubagentTerminal {
                    status: outcome.status,
                    tracked_file_count: outcome.changed_files.tracked.len(),
                    shared_file_count: outcome.changed_files.shared.len(),
                    verification_count: outcome.verification.len(),
                    unresolved_count: outcome.unresolved.len(),
                    outcome_truncated: outcome.truncation.summary
                        || outcome.truncation.verification
                        || outcome.truncation.unresolved
                        || outcome.changed_files.truncated,
                    usage,
                },
                Some(scope.event_scope()),
            )?;
        }
        SubagentEvent::Cleanup(children) => {
            for child in children {
                let child_id = child.id.to_string();
                if child_id != id_string {
                    record_unscoped_subagent(
                        recorder,
                        &id_string,
                        ordinal,
                        "cleanup",
                        "child_identity_mismatch",
                    )?;
                    continue;
                }
                let Some(scope) = scopes.get(&child_id) else {
                    record_unscoped_subagent(
                        recorder,
                        &child_id,
                        ordinal,
                        "cleanup",
                        "spawn_metadata_missing",
                    )?;
                    continue;
                };
                let (outcome, reason) = cleanup_label(&child.outcome);
                recorder.record_scoped(
                    EventData::SubagentCleanup {
                        id: child_id,
                        outcome,
                        reason,
                    },
                    Some(scope.event_scope()),
                )?;
            }
        }
        SubagentEvent::ApprovalWithdrawn { request_id } => {
            let Some(scope) = scopes.get(&id_string) else {
                return record_unscoped_subagent(
                    recorder,
                    &id_string,
                    ordinal,
                    "approval_withdrawn",
                    "spawn_metadata_missing",
                );
            };
            let request = ToolCallId::from(request_id.as_str());
            let route = match runtime {
                Some(runtime) => match runtime.withdraw_child_approval(&id, &request).await {
                    Ok(outcome) => approval_route_label(outcome),
                    Err(error) => {
                        tracing::warn!(subagent_id = %id, %error, "failed to withdraw headless child approval");
                        "route_failed"
                    }
                },
                None => "handle_unavailable",
            };
            recorder.record_scoped(
                EventData::SubagentApproval {
                    request_id: bounded_event_text(&request_id, 256),
                    decision: "withdraw",
                    route,
                    route_error: None,
                    calls: 0,
                    reasons: Vec::new(),
                },
                Some(scope.event_scope()),
            )?;
        }
        SubagentEvent::MessageRouted { request_id, text } => {
            record_subagent_message(
                recorder,
                SubagentMessageRecord {
                    scope: scopes.get(&id_string),
                    id: &id_string,
                    ordinal,
                    request_id,
                    disposition: "routed",
                    reason: None,
                    text_bytes: text.len(),
                },
            )?;
        }
        SubagentEvent::MessageRejected {
            request_id,
            text,
            reason,
        } => {
            record_subagent_message(
                recorder,
                SubagentMessageRecord {
                    scope: scopes.get(&id_string),
                    id: &id_string,
                    ordinal,
                    request_id,
                    disposition: "rejected",
                    reason: Some(message_rejection_label(reason)),
                    text_bytes: text.len(),
                },
            )?;
        }
    }
    Ok(())
}

async fn record_subagent_inner_event(
    recorder: &mut Recorder,
    scope: &ChildEventScope,
    runtime: Option<&pluto_engine::agent::SubagentRuntimeHandle>,
    id: &SubagentId,
    event: AgentEvent,
) -> Result<()> {
    let event_scope = Some(scope.event_scope());
    let data = match event {
        AgentEvent::TextChunk(content) => Some(EventData::AssistantDelta {
            content: bounded_event_text(&content, 8 * 1024),
        }),
        AgentEvent::ReasoningChunk(_)
        | AgentEvent::ToolCallPreparing { .. }
        | AgentEvent::ToolBatch { .. }
        | AgentEvent::AuxiliaryUsage { usage: None }
        | AgentEvent::RequestUsageUnreported
        | AgentEvent::ContextSnapshot(_) => None,
        AgentEvent::ApprovalRequested {
            request_id, calls, ..
        } => {
            let reasons = approval_reason_categories(calls.iter().map(|call| call.reason));
            let decisions = calls
                .iter()
                .map(|call| (ToolCallId::from(call.id.as_str()), ApprovalDecision::Deny))
                .collect();
            let request = ToolCallId::from(request_id.as_str());
            let (route, route_error) = match runtime {
                Some(runtime) => match runtime
                    .resolve_child_approval(id, &request, decisions)
                    .await
                {
                    Ok(outcome) => (approval_route_label(outcome), None),
                    Err(error) => {
                        tracing::warn!(subagent_id = %id, %error, "failed to route headless child approval");
                        ("route_failed", Some("approval_route_failed".to_string()))
                    }
                },
                None => (
                    "handle_unavailable",
                    Some("subagent_handle_unavailable".to_string()),
                ),
            };
            Some(EventData::SubagentApproval {
                request_id: bounded_event_text(&request_id, 256),
                decision: "deny",
                route,
                route_error,
                calls: calls.len(),
                reasons,
            })
        }
        AgentEvent::ToolStarted { id, name, args } => Some(EventData::ToolStarted {
            id: bounded_event_text(&id, 256),
            name: bounded_event_text(&name, 128),
            args: bounded_event_text(&args, 8 * 1024),
        }),
        AgentEvent::ToolResult {
            id,
            name,
            output,
            status,
        } => Some(EventData::ToolResult {
            id: bounded_event_text(&id, 256),
            name: bounded_event_text(&name, 128),
            output: bounded_event_text(&output, 8 * 1024),
            status: match status {
                ToolStatus::Ok => "ok",
                ToolStatus::Err => "error",
                ToolStatus::Cancelled => "cancelled",
            },
        }),
        AgentEvent::StreamUsage {
            input_tokens,
            output_tokens,
            cached_input_tokens,
            cache_write_tokens,
        } => Some(EventData::Usage {
            input_tokens,
            output_tokens,
            cached_input_tokens: cached_input_tokens.unwrap_or(0),
            cache_write_tokens,
        }),
        AgentEvent::AuxiliaryUsage { usage: Some(usage) } => Some(EventData::AuxiliaryUsage {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cached_input_tokens: usage.cached_input_tokens.unwrap_or(0),
            cache_write_tokens: usage.cache_write_tokens,
        }),
        AgentEvent::BudgetWarning(warning) => Some(EventData::Warning {
            warning: warning.as_str(),
            message: warning.message(),
        }),
        AgentEvent::BudgetExhausted { kind, limit, usage } => {
            Some(EventData::SubagentBudgetExhausted {
                budget: kind.as_str(),
                limit,
                usage,
            })
        }
        AgentEvent::PromptTurnComplete { .. } => Some(EventData::SubagentTurnStatus {
            status: "completed",
        }),
        AgentEvent::PromptTurnCancelled => Some(EventData::SubagentTurnStatus {
            status: "cancelled",
        }),
        AgentEvent::Notice(message) => Some(EventData::SubagentNotice {
            message: bounded_event_text(&message, 4 * 1024),
        }),
        AgentEvent::Progress(message) => Some(EventData::Progress {
            message: bounded_event_text(&message, 4 * 1024),
        }),
        AgentEvent::ChildrenWaitStarted => Some(EventData::Progress {
            message: "Waiting for subagents".to_string(),
        }),
        AgentEvent::ChildrenWaitEnded => Some(EventData::Progress {
            message: "Finished waiting for subagents".to_string(),
        }),
        AgentEvent::ContextCompacting => Some(EventData::ContextCompacting),
        AgentEvent::ContextCompacted {
            reclaimed_bytes,
            covered_entries,
        } => Some(EventData::ContextCompacted {
            reclaimed_bytes,
            covered_entries,
        }),
        AgentEvent::ContextCompactionFailed {
            reason,
            elided,
            dropped,
        } => {
            let message = reason.message();
            Some(EventData::ContextCompactionFailed {
                reason,
                message,
                elided,
                dropped,
            })
        }
        AgentEvent::Subagent { .. } => Some(EventData::SubagentTurnStatus {
            status: "nested_subagent_unsupported",
        }),
        AgentEvent::ModelSwitchAccepted { .. }
        | AgentEvent::ModelSwitchRejected { .. }
        | AgentEvent::AgentSwitchAccepted { .. }
        | AgentEvent::AgentSwitchQueued { .. }
        | AgentEvent::AgentSwitchRejected { .. }
        | AgentEvent::SteerQueued { .. }
        | AgentEvent::SteerApplied { .. }
        | AgentEvent::SteerRejected { .. } => None,
        AgentEvent::Error(message) => Some(EventData::SubagentError {
            message: bounded_event_text(&message, 4 * 1024),
        }),
    };
    if let Some(data) = data {
        recorder.record_scoped(data, event_scope)?;
    }
    Ok(())
}

fn record_subagent_message(
    recorder: &mut Recorder,
    message: SubagentMessageRecord<'_>,
) -> Result<()> {
    if let Some(scope) = message.scope {
        recorder.record_scoped(
            EventData::SubagentMessage {
                request_id: bounded_event_text(&message.request_id, 256),
                disposition: message.disposition,
                reason: message.reason,
                text_bytes: message.text_bytes,
            },
            Some(scope.event_scope()),
        )
    } else {
        record_unscoped_subagent(
            recorder,
            message.id,
            message.ordinal,
            "message",
            "spawn_metadata_missing",
        )
    }
}

fn record_unscoped_subagent(
    recorder: &mut Recorder,
    id: &str,
    ordinal: u16,
    event: &'static str,
    reason: &'static str,
) -> Result<()> {
    recorder.record(EventData::SubagentUnscoped {
        id: id.to_string(),
        ordinal,
        event,
        reason,
    })
}

fn delegate_mode_label(mode: SubagentMode) -> &'static str {
    match mode {
        SubagentMode::Await => "await",
        SubagentMode::Spawn => "spawn",
        SubagentMode::Detached => "detached",
    }
}

fn child_status(
    status: &SubagentStatus,
) -> (
    &'static str,
    Option<pluto_engine::history::SubagentTerminalStatus>,
) {
    match status {
        SubagentStatus::Working => ("working", None),
        SubagentStatus::WaitingApproval => ("waiting_approval", None),
        SubagentStatus::WaitingWriter { .. } => ("waiting_writer", None),
        SubagentStatus::Cancelling => ("cancelling", None),
        SubagentStatus::RecoveryPending => ("recovery_pending", None),
        SubagentStatus::Finished(status) => ("finished", Some(*status)),
    }
}

fn cleanup_label(outcome: &CleanupEventOutcome) -> (&'static str, Option<&'static str>) {
    use pluto_engine::tools::subagent::CleanupEventOutcome as Outcome;
    match outcome {
        Outcome::Finalized => ("finalized", None),
        Outcome::FinalizationFailed => ("finalization_failed", None),
        Outcome::Aborted => ("aborted", None),
        Outcome::Panicked { .. } => ("panicked", None),
        Outcome::Incomplete(reason) => (
            "incomplete",
            Some(match reason {
                CleanupIncompleteReason::ProducerStopPending => "producer_stop_pending",
                CleanupIncompleteReason::MutationsStillRunning => "mutations_still_running",
                CleanupIncompleteReason::FinalizationPending => "finalization_pending",
                CleanupIncompleteReason::EventRelayPending => "event_relay_pending",
            }),
        ),
    }
}

fn message_rejection_label(
    reason: pluto_engine::tools::subagent::MessageRejectionReason,
) -> &'static str {
    use pluto_engine::tools::subagent::MessageRejectionReason as Reason;
    match reason {
        Reason::QueueFull => "queue_full",
        Reason::PayloadTooLarge => "payload_too_large",
        Reason::DuplicatePending => "duplicate_pending",
        Reason::AdmissionClosed => "admission_closed",
        Reason::PersistenceFailed => "persistence_failed",
    }
}

fn approval_route_label(outcome: ApprovalRouteOutcome) -> &'static str {
    match outcome {
        ApprovalRouteOutcome::Applied => "applied",
        ApprovalRouteOutcome::Withdrawn => "withdrawn",
        ApprovalRouteOutcome::AlreadyResolved => "already_resolved",
    }
}

fn approval_reason_categories(
    reasons: impl IntoIterator<Item = ApprovalReason>,
) -> Vec<ApprovalReason> {
    let present: HashSet<ApprovalReason> = reasons.into_iter().collect();
    ALL_APPROVAL_REASONS
        .iter()
        .copied()
        .filter(|reason| present.contains(reason))
        .collect()
}

fn bounded_event_text(text: &str, max_bytes: usize) -> String {
    const MARKER: &str = "…[truncated]";
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes.saturating_sub(MARKER.len());
    while !text.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    format!("{}{}", &text[..end], MARKER)
}

/// Stop the headless actor, then drain its file mutations.
///
/// The drain is here and not left to the actor for the same reason as in
/// `RuntimeSession::shutdown`: the abort below cancels the actor's future, and
/// with it the actor's own `settle()` await, but a tracked `spawn_blocking`
/// commit cannot be aborted and keeps going. An actor that exited with an
/// error never reached its settle at all. Draining after the join/abort is
/// what makes "the run is over" true of the filesystem too.
async fn shutdown_actor(
    runner: &Arc<pluto_engine::agent::AgentRunner>,
    handle: &mut tokio::task::JoinHandle<Result<(), pluto_engine::agent::AgentError>>,
    event_rx: &mut tokio::sync::mpsc::Receiver<AgentEvent>,
    recorder: &mut Recorder,
    scopes: &mut HashMap<String, ChildEventScope>,
    root_session_id: &str,
    subagents: Option<&pluto_engine::agent::SubagentRuntimeHandle>,
) {
    runner
        .execution_context()
        .background_commands()
        .close_admission();
    if let Some(subagents) = subagents {
        let shutdown = subagents.shutdown_all(pluto_engine::agent::SUBAGENT_JOIN_TIMEOUT);
        tokio::pin!(shutdown);
        let report = loop {
            tokio::select! {
                report = &mut shutdown => break report,
                event = event_rx.recv() => match event {
                    Some(AgentEvent::Subagent { id, ordinal, event }) => {
                        if let Err(error) = record_subagent_event(
                            recorder,
                            scopes,
                            root_session_id,
                            Some(subagents),
                            id,
                            ordinal,
                            *event,
                        ).await {
                            tracing::error!(%error, "could not record child event during headless shutdown");
                        }
                    }
                    Some(_) => {}
                    None => break shutdown.await,
                }
            }
        };
        for child in &report.children {
            match &child.outcome {
                pluto_engine::tools::subagent::ChildCleanupOutcome::Finalized => {}
                pluto_engine::tools::subagent::ChildCleanupOutcome::FinalizationFailed(_) => {
                    tracing::warn!(subagent_id = %child.id, "headless child result persistence is pending recovery");
                }
                pluto_engine::tools::subagent::ChildCleanupOutcome::Incomplete(reason) => {
                    match reason {
                        CleanupIncompleteReason::ProducerStopPending => {
                            tracing::warn!(subagent_id = %child.id, "headless child producer shutdown is still pending");
                        }
                        CleanupIncompleteReason::MutationsStillRunning => {
                            tracing::warn!(subagent_id = %child.id, "headless child mutations are still running");
                        }
                        CleanupIncompleteReason::FinalizationPending => {
                            tracing::warn!(subagent_id = %child.id, "headless child result persistence is pending");
                        }
                        CleanupIncompleteReason::EventRelayPending => {
                            tracing::warn!(subagent_id = %child.id, "headless child event relay did not drain before shutdown");
                        }
                    }
                }
                pluto_engine::tools::subagent::ChildCleanupOutcome::Aborted => {
                    tracing::warn!(subagent_id = %child.id, "headless child task was aborted");
                }
                pluto_engine::tools::subagent::ChildCleanupOutcome::Panicked(_) => {
                    tracing::warn!(subagent_id = %child.id, "headless child task panicked");
                }
            }
        }
    }
    if let Err(error) = runner.shutdown().await {
        tracing::debug!(%error, "headless actor was already unavailable during shutdown");
    }
    if tokio::time::timeout(session::SHUTDOWN_JOIN_TIMEOUT, &mut *handle)
        .await
        .is_err()
    {
        handle.abort();
    }
    if runner
        .execution_context()
        .background_commands()
        .drain_within(session::MUTATION_DRAIN_TIMEOUT)
        .await
        != pluto_engine::tools::BackgroundDrain::Settled
    {
        tracing::warn!("background commands did not drain before headless run ended");
    }
    if let Some(subagents) = subagents {
        let report = subagents
            .drain_retained(pluto_engine::agent::SUBAGENT_DRAIN_TIMEOUT)
            .await;
        for child in report.children.iter().filter(|child| {
            !matches!(
                &child.outcome,
                pluto_engine::tools::subagent::ChildCleanupOutcome::Finalized
            )
        }) {
            tracing::warn!(
                subagent_id = %child.id,
                outcome = ?child.outcome,
                "headless child cleanup remains pending"
            );
        }
        for (id, drain) in &report.mutations {
            if *drain == MutationDrain::StillRunning {
                tracing::warn!(subagent_id = %id, "headless child file mutations are still running");
            }
        }
    }
    drain_pending_subagent_events(event_rx, recorder, scopes, root_session_id, subagents).await;
    if runner
        .execution_context()
        .mutations()
        .settle_within(session::MUTATION_DRAIN_TIMEOUT)
        .await
        == MutationDrain::StillRunning
    {
        tracing::warn!(
            timeout_ms = session::MUTATION_DRAIN_TIMEOUT.as_millis(),
            "a file mutation was still running when the headless run ended"
        );
    }
}

async fn drain_pending_subagent_events(
    event_rx: &mut tokio::sync::mpsc::Receiver<AgentEvent>,
    recorder: &mut Recorder,
    scopes: &mut HashMap<String, ChildEventScope>,
    root_session_id: &str,
    subagents: Option<&pluto_engine::agent::SubagentRuntimeHandle>,
) {
    while let Ok(event) = event_rx.try_recv() {
        if let AgentEvent::Subagent { id, ordinal, event } = event
            && let Err(error) = record_subagent_event(
                recorder,
                scopes,
                root_session_id,
                subagents,
                id,
                ordinal,
                *event,
            )
            .await
        {
            tracing::error!(%error, "could not record child event after headless shutdown");
        }
    }
}

fn parse_args(args: &[String]) -> Result<RunArgs> {
    let mut parsed = RunArgs::default();
    let mut index = 0;
    while index < args.len() {
        let flag = &args[index];
        if flag == "--yolo" {
            parsed.yolo = true;
            index += 1;
            continue;
        }
        // Valueless, like `--yolo`: handled before the value lookup below so it
        // cannot swallow the next flag.
        if flag == "--no-sandbox" {
            parsed.no_sandbox = true;
            index += 1;
            continue;
        }
        let value = args
            .get(index + 1)
            .with_context(|| format!("missing value for {flag}"))?;
        match flag.as_str() {
            "--prompt-file" => parsed.prompt_file = Some(value.into()),
            "--workspace" => parsed.workspace = Some(value.into()),
            "--state-dir" => parsed.state_dir = Some(value.into()),
            "--events" => parsed.events = Some(value.into()),
            "--model" => parsed.model = Some(value.clone()),
            "--base-url" => parsed.base_url = Some(value.clone()),
            "--api-key-env" => parsed.api_key_env = Some(value.clone()),
            "--provider-id" => parsed.provider_id = Some(value.clone()),
            // `--max-turns` is gone rather than aliased; the fallthrough
            // below rejects it by name so a stale wrapper script fails loudly
            // instead of running under a default budget it never chose.
            "--max-model-requests" | "--max-round-trips" => {
                parsed.max_model_requests =
                    Some(value.parse().context("invalid --max-model-requests")?)
            }
            "--max-active-secs" => {
                parsed.max_active_secs = Some(value.parse().context("invalid --max-active-secs")?)
            }
            "--max-model-silence-secs" => {
                parsed.max_model_silence_secs =
                    Some(value.parse().context("invalid --max-model-silence-secs")?)
            }
            "--max-total-tokens" => {
                parsed.max_total_tokens = Some(value.parse().context("invalid --max-total-tokens")?)
            }
            "--command-timeout-secs" => {
                parsed.command_timeout_secs =
                    Some(value.parse().context("invalid --command-timeout-secs")?)
            }
            "--max-output-bytes" => {
                parsed.max_output_bytes = Some(value.parse().context("invalid --max-output-bytes")?)
            }
            "--max-file-bytes" => {
                parsed.max_file_bytes = Some(value.parse().context("invalid --max-file-bytes")?)
            }
            "--diff" => parsed.diff = Some(value.clone()),
            "--context-limit" => {
                parsed.context_limit = Some(value.parse().context("invalid --context-limit")?)
            }
            _ => bail!("unknown pluto run argument: {flag}"),
        }
        index += 2;
    }
    Ok(parsed)
}

fn resolve_runtime(
    args: &RunArgs,
    config: &EngineConfig,
    models: &BTreeMap<String, ModelDescriptor>,
) -> Result<ResolvedRuntime> {
    let runtime_config = config.runtime.clone().unwrap_or_default();
    // A direct endpoint flag is an explicit headless invocation and keeps the
    // historical `pluto run --model ...` contract. With no such flag, the
    // shared TUI model selection is authoritative; this is what prevents a
    // stale `[runtime].model` from silently winning after the picker changed
    // `default_model`.
    let direct_runtime = args.model.is_some()
        || args.base_url.is_some()
        || args.provider_id.is_some()
        || args.api_key_env.is_some();
    // `extra_body` exists only for an endpoint resolved from the shared
    // configuration. A direct `--base-url` run names an arbitrary endpoint with
    // no `[providers.*]` section to carry one.
    let (provider_id, model, base_url, api_key_env, catalog_id, extra_body) = if !direct_runtime {
        if let Some(model_id) = configured_model(config, models) {
            let endpoint = providers::resolve_configured_endpoint(config, models, &model_id)?;
            (
                endpoint.provider_id,
                endpoint.model,
                endpoint.base_url,
                endpoint.api_key_env,
                Some(model_id),
                endpoint.extra_body,
            )
        } else {
            (
                args.provider_id
                    .clone()
                    .unwrap_or(runtime_config.provider_id.clone()),
                args.model.clone().unwrap_or(runtime_config.model.clone()),
                args.base_url
                    .clone()
                    .unwrap_or(runtime_config.base_url.clone()),
                args.api_key_env
                    .clone()
                    .unwrap_or(runtime_config.api_key_env.clone()),
                None,
                None,
            )
        }
    } else {
        (
            args.provider_id
                .clone()
                .unwrap_or(runtime_config.provider_id.clone()),
            args.model.clone().unwrap_or(runtime_config.model.clone()),
            args.base_url
                .clone()
                .unwrap_or(runtime_config.base_url.clone()),
            args.api_key_env
                .clone()
                .unwrap_or(runtime_config.api_key_env.clone()),
            None,
            None,
        )
    };
    let resolved = ResolvedRuntime {
        provider_id,
        model,
        catalog_id,
        extra_body,
        base_url,
        api_key_env,
        budget: PromptTurnBudget {
            max_model_requests: args
                .max_model_requests
                .unwrap_or(runtime_config.budget.max_model_requests),
            max_active_secs: args
                .max_active_secs
                .unwrap_or(runtime_config.budget.max_active_secs),
            max_model_silence_secs: args
                .max_model_silence_secs
                .unwrap_or(runtime_config.budget.max_model_silence_secs),
            // `or` rather than `unwrap_or`: an absent flag must leave a
            // configured cap alone, and there is no flag spelling that means
            // "remove the cap".
            max_total_tokens: args
                .max_total_tokens
                .or(runtime_config.budget.max_total_tokens),
            // No flag: this dimension is not a spend allowance a caller tunes
            // per invocation, and a headless run is exactly where nobody is
            // watching for a stall. Configuration can still disable it.
            max_no_progress_model_requests: runtime_config.budget.max_no_progress_model_requests,
        },
        command_timeout_secs: args
            .command_timeout_secs
            .unwrap_or(runtime_config.command_timeout_secs),
        max_output_bytes: args
            .max_output_bytes
            .unwrap_or(runtime_config.max_output_bytes),
        max_file_bytes: args.max_file_bytes.unwrap_or(runtime_config.max_file_bytes),
        sandbox_runner: None,
        // Both are overwritten by `run_inner` from config and flags.
        no_sandbox: false,
    };
    if resolved.model.is_empty() {
        bail!("model is required via --model, default_model/[providers.*], or [runtime].model");
    }
    if resolved.provider_id.is_empty() || resolved.api_key_env.is_empty() {
        bail!("provider id and API-key environment-variable name cannot be empty");
    }
    Ok(resolved)
}

/// Pick the shared model selection when the caller did not provide a direct
/// headless endpoint. A configured `default_model` is intentionally returned
/// even when its descriptor is missing so the endpoint resolver reports a
/// typed configuration error instead of silently falling back to stale
/// `[runtime]` values.
fn configured_model(
    config: &EngineConfig,
    models: &BTreeMap<String, ModelDescriptor>,
) -> Option<String> {
    if let Some(model) = config
        .default_model
        .as_deref()
        .filter(|model| !model.is_empty())
    {
        return Some(model.to_string());
    }
    let active_provider = config.agent.active_provider.as_str();
    (!active_provider.is_empty() && models.contains_key(active_provider))
        .then(|| active_provider.to_string())
}

fn load_optional_config(layout: &StateLayout) -> Result<EngineConfig> {
    // Owner-only, and explicitly: the state root holds credentials, transcripts
    // and logs. Narrowing it as a side effect of `ensure_config_file` writing
    // into it is not an option — writing a file is not authority over the
    // directory it lands in (see `persist::ensure_directory`) — so the code that
    // owns this root has to provision it. Interactive startup does the same in
    // `bootstrap`; a headless run reaches none of that.
    layout.ensure_root()?;
    let config_path = layout.config();
    ensure_config_file(&config_path)?;
    Ok(EngineConfig::load(&config_path)?)
}

fn required_path(path: Option<PathBuf>, flag: &str) -> Result<PathBuf> {
    path.with_context(|| format!("{flag} is required"))
}

fn ensure_external_path(workspace: &Path, path: &Path, label: &str) -> Result<()> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let parent = absolute.parent().context("path has no parent")?;
    fs::create_dir_all(parent)?;
    let parent = fs::canonicalize(parent)?;
    let candidate = parent.join(absolute.file_name().context("path has no file name")?);
    if candidate.starts_with(workspace) {
        bail!("{label} must be outside the task workspace");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pluto_engine::config::OpenAiRuntimeConfig;
    use pluto_engine::providers::chat_completions_url;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    static HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// The in-process headless tests exercise the real config-path resolver,
    /// so each one needs the same isolated HOME guarantee as the spawned
    /// harness. A lock prevents the process-global environment change from
    /// overlapping another headless unit test; the child-process tests use
    /// `Command::env` and do not touch this lock.
    struct IsolatedHome {
        _lock: std::sync::MutexGuard<'static, ()>,
        previous: Option<std::ffi::OsString>,
        directory: tempfile::TempDir,
    }

    impl IsolatedHome {
        fn new() -> Self {
            let lock = HOME_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let directory = tempfile::tempdir().expect("isolated HOME");
            let previous = std::env::var_os("HOME");
            // SAFETY: HOME is held behind HOME_LOCK for the duration of the
            // test, and this test module is the only in-process headless code
            // that changes it.
            unsafe { std::env::set_var("HOME", directory.path()) };
            Self {
                _lock: lock,
                previous,
                directory,
            }
        }

        fn path(&self) -> &Path {
            self.directory.path()
        }
    }

    impl Drop for IsolatedHome {
        fn drop(&mut self) {
            // SAFETY: HOME is still protected by `_lock` until this value is
            // fully dropped.
            match &self.previous {
                Some(previous) => unsafe { std::env::set_var("HOME", previous) },
                None => unsafe { std::env::remove_var("HOME") },
            }
        }
    }

    fn isolated_home() -> IsolatedHome {
        IsolatedHome::new()
    }

    fn test_runtime() -> ResolvedRuntime {
        ResolvedRuntime {
            provider_id: "openai-compatible".to_string(),
            model: "provider/model".to_string(),
            catalog_id: None,
            extra_body: None,
            base_url: "https://example.test/v1".to_string(),
            api_key_env: "OPENAI_API_KEY".to_string(),
            budget: PromptTurnBudget::default(),
            command_timeout_secs: 120,
            max_output_bytes: 1_024,
            max_file_bytes: 1_024,
            sandbox_runner: None,
            no_sandbox: false,
        }
    }

    fn test_recorder(path: &Path) -> Recorder {
        Recorder::create(path, "root-session".to_string(), test_runtime())
            .expect("create test recorder")
    }

    /// The published schema is a contract with consumers who never compile
    /// against these types, so it has to be checked against real emitted
    /// records rather than reviewed by eye.
    ///
    /// Records are produced through the same production `Recorder` writes, and
    /// every payload is built from the engine's own types
    /// (`BudgetKind::as_str`, `BudgetUsage`, `BudgetWarning`), so a renamed
    /// field or a new terminal status fails here instead of silently shipping
    /// a stream the schema rejects.
    ///
    /// The sample list below is checked against the schema's `kind` enum in
    /// both directions, and `kind_of` matches `EventData` exhaustively. A
    /// hand-maintained list alone can emit a kind whose enum never lists it.
    #[test]
    fn every_emitted_event_kind_conforms_to_the_published_schema() {
        let schema_source = fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .expect("workspace root")
                .join("docs/pluto.events.v6.schema.json"),
        )
        .expect("read the published v6 schema");
        let schema: serde_json::Value =
            serde_json::from_str(&schema_source).expect("the published schema is valid JSON");
        assert_eq!(
            schema["properties"]["schema_version"]["const"], EVENT_SCHEMA,
            "the schema file and the emitted discriminator disagree"
        );
        let validator = jsonschema::validator_for(&schema).expect("compile the v6 schema");

        let usage = pluto_engine::agent::BudgetUsage {
            model_requests: 800,
            active_millis: 1_234,
            tool_calls: 42,
            reported_input_tokens: 1_000,
            reported_output_tokens: 200,
            cached_input_tokens: 750,
            cache_write_tokens: 250,
        };
        let warning = pluto_engine::agent::BudgetWarning::TokenUsageUnavailable;
        let compaction_failures = vec![
            CompactionFailure::Provider("connection refused".to_string()),
            CompactionFailure::Unusable("the summary was empty".to_string()),
            CompactionFailure::Ineffective {
                reclaimed_bytes: 128,
                required_bytes: 512,
            },
            CompactionFailure::Abandoned,
        ];

        fn compaction_failure_variant(failure: &CompactionFailure) -> &'static str {
            match failure {
                CompactionFailure::Provider(_) => "provider",
                CompactionFailure::Unusable(_) => "unusable",
                CompactionFailure::Ineffective { .. } => "ineffective",
                CompactionFailure::Abandoned => "abandoned",
            }
        }

        let sampled_compaction_failures: std::collections::BTreeSet<String> = compaction_failures
            .iter()
            .map(|failure| {
                let serialized = serde_json::to_value(failure)
                    .expect("CompactionFailure serializes as a JSON enum");
                let serialized_variant = match serialized {
                    serde_json::Value::String(variant) => variant,
                    serde_json::Value::Object(fields) => {
                        fields
                            .into_iter()
                            .next()
                            .expect("externally tagged variant has a field")
                            .0
                    }
                    other => panic!("unexpected CompactionFailure serialization: {other}"),
                };
                assert_eq!(
                    serialized_variant,
                    compaction_failure_variant(failure),
                    "serde's enum tag and Rust variant must stay aligned"
                );
                serialized_variant
            })
            .collect();
        let published_compaction_failures: std::collections::BTreeSet<String> =
            schema["allOf"]
                .as_array()
                .expect("schema has conditional record contracts")
                .iter()
                .find(|condition| {
                    condition["if"]["properties"]["kind"]["const"] == "context_compaction_failed"
                })
                .expect("schema has a failed-compaction contract")["then"]["properties"]["reason"]
                ["oneOf"]
                .as_array()
                .expect("reason is a closed set of variants")
                .iter()
                .map(|variant| {
                    if variant["type"] == "string" {
                        variant["const"]
                            .as_str()
                            .expect("unit variant has a string tag")
                            .to_string()
                    } else {
                        variant["properties"]
                            .as_object()
                            .and_then(|properties| properties.keys().next())
                            .map(String::as_str)
                            .unwrap_or("<untagged object>")
                            .to_string()
                    }
                })
                .collect();
        assert_eq!(
            sampled_compaction_failures, published_compaction_failures,
            "serialized CompactionFailure variants and schema variants must match exactly"
        );

        // One of every kind the binary can write, including each terminal
        // status: the schema closes both `kind` and `terminal.status`, so an
        // unlisted value is a hard failure for a validating consumer.
        let mut events = vec![
            EventData::SessionStarted,
            EventData::UserPrompt {
                content: "fix it".to_string(),
            },
            EventData::AssistantDelta {
                content: "working".to_string(),
            },
            EventData::ToolStarted {
                id: "c1".to_string(),
                name: "bash".to_string(),
                args: "{}".to_string(),
            },
            EventData::ToolResult {
                id: "c1".to_string(),
                name: "bash".to_string(),
                output: "ok".to_string(),
                status: "ok",
            },
            EventData::ApprovalDenied {
                request_id: "r1".to_string(),
                calls: 1,
                reasons: vec![ApprovalReason::SandboxUnavailable],
            },
            EventData::Usage {
                input_tokens: 10,
                output_tokens: 4,
                cached_input_tokens: 6,
                cache_write_tokens: 2,
            },
            EventData::AuxiliaryUsage {
                input_tokens: 120,
                output_tokens: 48,
                cached_input_tokens: 24,
                cache_write_tokens: 6,
            },
            EventData::Warning {
                warning: warning.as_str(),
                message: warning.message(),
            },
            EventData::BudgetExhausted {
                budget: pluto_engine::agent::BudgetKind::ModelRequests.as_str(),
                limit: 800,
                usage,
            },
            EventData::Error {
                message: "boom".to_string(),
            },
            EventData::Progress {
                message: "elided 2 earlier tool results".to_string(),
            },
            EventData::ContextCompacting,
            EventData::ContextCompacted {
                reclaimed_bytes: 48_000,
                covered_entries: 26,
            },
            EventData::SessionDiff {
                path: Some("src/main.rs".to_string()),
                files: vec![DiffBlock {
                    path: "src/main.rs".to_string(),
                    operation: "modified".to_string(),
                    lines_added: 3,
                    lines_removed: 1,
                    diff: "@@ -1 +1 @@\n-a\n+b\n".to_string(),
                }],
            },
            EventData::SubagentSpawned {
                ordinal: 1,
                agent: "review".to_string(),
                title: "Inspect the patch".to_string(),
                mode: "spawn",
                child_session_id: "child-session-1".to_string(),
                parent_issuing_message_id: 17,
                parent_call_id: "delegate-call-1".to_string(),
            },
            EventData::SubagentState {
                ordinal: 1,
                agent: "review".to_string(),
                title: "Inspect the patch".to_string(),
                status: "waiting_approval",
                terminal_status: None,
            },
            EventData::SubagentTerminal {
                status: pluto_engine::history::SubagentTerminalStatus::Completed,
                tracked_file_count: 2,
                shared_file_count: 1,
                verification_count: 3,
                unresolved_count: 0,
                outcome_truncated: false,
                usage: BudgetUsage::default(),
            },
            EventData::SubagentCleanup {
                id: format!("sa_{:032x}", 1),
                outcome: "incomplete",
                reason: Some("event_relay_pending"),
            },
            EventData::SubagentMessage {
                request_id: "message-1".to_string(),
                disposition: "routed",
                reason: None,
                text_bytes: 42,
            },
            EventData::SubagentApproval {
                request_id: "approval-1".to_string(),
                decision: "deny",
                route: "applied",
                route_error: None,
                calls: 1,
                reasons: vec![ApprovalReason::SandboxUnavailable],
            },
            EventData::SubagentTurnStatus {
                status: "completed",
            },
            EventData::SubagentNotice {
                message: "The child had no textual response.".to_string(),
            },
            EventData::SubagentError {
                message: "provider stream failed".to_string(),
            },
            EventData::SubagentBudgetExhausted {
                budget: pluto_engine::agent::BudgetKind::TotalTokens.as_str(),
                limit: 2_000,
                usage,
            },
            EventData::SubagentUnscoped {
                id: format!("sa_{:032x}", 2),
                ordinal: 2,
                event: "state",
                reason: "spawn_metadata_missing",
            },
        ];
        for status in ["error", "cancelled"] {
            events.push(EventData::ToolResult {
                id: format!("c-{status}"),
                name: "bash".to_string(),
                output: status.to_string(),
                status,
            });
        }
        for kind in [
            pluto_engine::agent::BudgetKind::ActiveTime,
            pluto_engine::agent::BudgetKind::TotalTokens,
        ] {
            events.push(EventData::BudgetExhausted {
                budget: kind.as_str(),
                limit: 1,
                usage,
            });
        }
        for status in [
            "completed",
            "cancelled",
            "faulted",
            "budget_exhausted",
            "infrastructure_failure",
        ] {
            events.push(EventData::Terminal { status });
        }
        for reason in compaction_failures {
            let message = reason.message();
            events.push(EventData::ContextCompactionFailed {
                reason,
                message,
                elided: 3,
                dropped: 1,
            });
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let events_path = dir.path().join("events.jsonl");
        let mut recorder = Recorder::create(
            &events_path,
            "session-1".to_string(),
            ResolvedRuntime {
                provider_id: "openai-compatible".to_string(),
                model: "provider/model".to_string(),
                catalog_id: None,
                extra_body: None,
                base_url: "https://example.test/v1".to_string(),
                api_key_env: "OPENAI_API_KEY".to_string(),
                budget: PromptTurnBudget::default(),
                command_timeout_secs: 120,
                max_output_bytes: 1_024,
                max_file_bytes: 1_024,
                sandbox_runner: None,
                no_sandbox: false,
            },
        )
        .expect("create recorder");

        // The discriminant for each `EventData` variant, named exhaustively.
        // A new variant fails to compile here.
        fn kind_of(kind: EventKind) -> &'static str {
            match kind {
                EventKind::SessionStarted => "session_started",
                EventKind::UserPrompt => "user_prompt",
                EventKind::AssistantDelta => "assistant_delta",
                EventKind::ToolStarted => "tool_started",
                EventKind::ToolResult => "tool_result",
                EventKind::ApprovalDenied => "approval_denied",
                EventKind::Usage => "usage",
                EventKind::AuxiliaryUsage => "auxiliary_usage",
                EventKind::Error => "error",
                EventKind::Progress => "progress",
                EventKind::ContextCompacting => "context_compacting",
                EventKind::ContextCompacted => "context_compacted",
                EventKind::ContextCompactionFailed => "context_compaction_failed",
                EventKind::SessionDiff => "session_diff",
                EventKind::Warning => "warning",
                EventKind::BudgetExhausted => "budget_exhausted",
                EventKind::SubagentSpawned => "subagent_spawned",
                EventKind::SubagentState => "subagent_state",
                EventKind::SubagentTerminal => "subagent_terminal",
                EventKind::SubagentCleanup => "subagent_cleanup",
                EventKind::SubagentMessage => "subagent_message",
                EventKind::SubagentApproval => "subagent_approval",
                EventKind::SubagentTurnStatus => "subagent_turn_status",
                EventKind::SubagentNotice => "subagent_notice",
                EventKind::SubagentError => "subagent_error",
                EventKind::SubagentBudgetExhausted => "subagent_budget_exhausted",
                EventKind::SubagentUnscoped => "subagent_unscoped",
                EventKind::Terminal => "terminal",
            }
        }
        // `required` comes from the type, not from the list above it, which is
        // the whole point: a variant added without a sample and without a
        // schema entry leaves both of the other sets short and fails here.
        let required: std::collections::BTreeSet<&str> =
            <EventKind as strum::IntoEnumIterator>::iter()
                .map(kind_of)
                .collect();
        let sampled: std::collections::BTreeSet<&str> = events
            .iter()
            .map(|event| kind_of(EventKind::from(event)))
            .collect();
        let published: std::collections::BTreeSet<&str> = schema["properties"]["kind"]["enum"]
            .as_array()
            .expect("the schema closes `kind` to an enum")
            .iter()
            .map(|kind| kind.as_str().expect("each kind is a string"))
            .collect();
        assert_eq!(
            required, sampled,
            "every `EventData` variant needs a sample, or the kinds it omits \
             are validated by nothing"
        );
        assert_eq!(
            required, published,
            "the kinds the binary emits and the published enum must match \
             exactly: one the binary emits and the schema omits is a stream no \
             validating consumer accepts, and one the schema lists and the \
             binary never emits is a promise nothing keeps"
        );

        let expected = events.len() + 1;
        let child_scope = ChildEventScope {
            subagent_id: format!("sa_{:032x}", 1),
            parent_session_id: "session-1".to_string(),
            session_id: "child-session-1".to_string(),
            model_id: "child/model".to_string(),
        };
        for event in events {
            let kind = kind_of(EventKind::from(&event));
            if kind.starts_with("subagent_") && kind != "subagent_unscoped" {
                recorder
                    .record_scoped(event, Some(child_scope.event_scope()))
                    .expect("record scoped child event");
            } else {
                recorder.record(event).expect("record event");
            }
        }
        recorder
            .record_scoped(
                EventData::AssistantDelta {
                    content: "child output".to_string(),
                },
                Some(child_scope.event_scope()),
            )
            .expect("record generic event inside child scope");
        drop(recorder);

        let written = fs::read_to_string(&events_path).expect("read events");
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines.len(), expected, "every event must be written");
        let mut child_spawn = None;
        for (index, &line) in lines.iter().enumerate() {
            let record: serde_json::Value =
                serde_json::from_str(line).expect("each line is one JSON object");
            if let Err(error) = validator.validate(&record) {
                panic!("emitted record violates the published schema: {error}\n{line}");
            }
            assert_eq!(record["sequence"], index as u64 + 1);
            if record["kind"] == "subagent_unscoped" {
                assert!(record.get("subagent_id").is_none());
                assert!(record.get("parent_session_id").is_none());
            } else if record.get("subagent_id").is_some() {
                assert_eq!(record["session_id"], "child-session-1");
                assert_eq!(record["model_id"], "child/model");
                assert_eq!(record["subagent_id"], child_scope.subagent_id);
                assert_eq!(record["parent_session_id"], "session-1");
                if record["kind"] == "subagent_spawned" {
                    assert_eq!(record["child_session_id"], record["session_id"]);
                    child_spawn = Some(record);
                }
            } else {
                assert!(record.get("subagent_id").is_none());
                assert!(record.get("parent_session_id").is_none());
            }
        }
        let mut invalid_child = child_spawn.expect("spawn event was recorded");
        invalid_child
            .as_object_mut()
            .unwrap()
            .remove("parent_session_id");
        assert!(validator.validate(&invalid_child).is_err());
        let mut invalid_scoped_delta = lines
            .iter()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .find(|record| {
                record["kind"] == "assistant_delta" && record.get("subagent_id").is_some()
            })
            .expect("generic child events carry scope metadata");
        invalid_scoped_delta
            .as_object_mut()
            .unwrap()
            .remove("subagent_id");
        assert!(validator.validate(&invalid_scoped_delta).is_err());
        let mut invalid_finished_state = lines
            .iter()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .find(|record| record["kind"] == "subagent_state")
            .expect("state sample exists");
        invalid_finished_state["status"] = serde_json::json!("finished");
        assert!(validator.validate(&invalid_finished_state).is_err());
        let mut invalid_cleanup = lines
            .iter()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .find(|record| record["kind"] == "subagent_cleanup")
            .expect("cleanup sample exists");
        invalid_cleanup.as_object_mut().unwrap().remove("reason");
        assert!(validator.validate(&invalid_cleanup).is_err());
        let mut invalid_message = lines
            .iter()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .find(|record| record["kind"] == "subagent_message")
            .expect("message sample exists");
        invalid_message["disposition"] = serde_json::json!("rejected");
        assert!(validator.validate(&invalid_message).is_err());
        let mut invalid_root = lines
            .first()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .expect("root event exists");
        invalid_root["subagent_id"] = serde_json::json!(format!("sa_{:032x}", 1));
        assert!(validator.validate(&invalid_root).is_err());

        let failed_compaction = lines
            .iter()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("valid event"))
            .find(|record| record["kind"] == "context_compaction_failed")
            .expect("the emitted records include failed compaction variants");
        for stale_reason in [
            serde_json::json!("no_boundary"),
            serde_json::json!({"unaffordable": "active_time"}),
            serde_json::json!({"ineffective": {"reclaimed_bytes": 128}}),
            serde_json::json!({"provider": "failed", "unusable": "empty"}),
        ] {
            let mut invalid_record = failed_compaction.clone();
            invalid_record["reason"] = stale_reason;
            assert!(
                validator.validate(&invalid_record).is_err(),
                "schema accepted an unknown or malformed CompactionFailure: {invalid_record}"
            );
        }
    }

    #[tokio::test]
    async fn child_tool_and_progress_payloads_are_bounded_before_recording() {
        let temp = tempfile::tempdir().expect("temporary event directory");
        let path = temp.path().join("events.jsonl");
        let mut recorder = test_recorder(&path);
        let id = SubagentId::try_from(format!("sa_{:032x}", 3)).expect("canonical child id");
        let scope = ChildEventScope {
            subagent_id: id.to_string(),
            parent_session_id: "root-session".to_string(),
            session_id: "child-session".to_string(),
            model_id: "child/model".to_string(),
        };

        record_subagent_inner_event(
            &mut recorder,
            &scope,
            None,
            &id,
            AgentEvent::TextChunk("t".repeat(16 * 1024)),
        )
        .await
        .expect("record bounded child text");
        record_subagent_inner_event(
            &mut recorder,
            &scope,
            None,
            &id,
            AgentEvent::ToolStarted {
                id: "c".repeat(400),
                name: "n".repeat(200),
                args: "a".repeat(16 * 1024),
            },
        )
        .await
        .expect("record bounded tool start");
        record_subagent_inner_event(
            &mut recorder,
            &scope,
            None,
            &id,
            AgentEvent::ToolResult {
                id: "c".repeat(400),
                name: "n".repeat(200),
                output: "o".repeat(16 * 1024),
                status: ToolStatus::Ok,
            },
        )
        .await
        .expect("record bounded tool result");
        record_subagent_inner_event(
            &mut recorder,
            &scope,
            None,
            &id,
            AgentEvent::Progress("p".repeat(8 * 1024)),
        )
        .await
        .expect("record bounded progress");
        let calls = (0..300)
            .zip(ALL_APPROVAL_REASONS.iter().cycle())
            .map(|(index, reason)| {
                pluto_engine::agent::ApprovalCall::new(
                    format!("approval-call-{index}"),
                    "bash",
                    "{}",
                    *reason,
                )
            })
            .collect();
        record_subagent_inner_event(
            &mut recorder,
            &scope,
            None,
            &id,
            AgentEvent::ApprovalRequested {
                issuing_message_id: pluto_engine::history::MessageId::from(1),
                request_id: "r".repeat(400),
                calls,
            },
        )
        .await
        .expect("record bounded approval summary");
        drop(recorder);

        let schema_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root")
            .join("docs/pluto.events.v6.schema.json");
        let schema: serde_json::Value =
            serde_json::from_slice(&fs::read(schema_path).expect("read schema"))
                .expect("parse schema");
        let validator = jsonschema::validator_for(&schema).expect("compile v6 schema");
        let records = fs::read_to_string(&path)
            .expect("read event records")
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("valid JSON"))
            .collect::<Vec<_>>();
        assert_eq!(records.len(), 5);
        for record in &records {
            validator
                .validate(record)
                .unwrap_or_else(|error| panic!("invalid child record: {error}\n{record}"));
            assert_eq!(record["session_id"], "child-session");
            assert_eq!(record["subagent_id"], id.to_string());
            assert_eq!(record["parent_session_id"], "root-session");
        }
        assert!(records[0]["content"].as_str().unwrap().len() <= 8 * 1024);
        assert!(records[1]["id"].as_str().unwrap().len() <= 256);
        assert!(records[1]["name"].as_str().unwrap().len() <= 128);
        assert!(records[1]["args"].as_str().unwrap().len() <= 8 * 1024);
        assert!(records[2]["output"].as_str().unwrap().len() <= 8 * 1024);
        assert!(records[3]["message"].as_str().unwrap().len() <= 4 * 1024);
        assert!(records[4]["request_id"].as_str().unwrap().len() <= 256);
        assert_eq!(records[4]["calls"], 300);
        assert_eq!(
            records[4]["reasons"],
            serde_json::json!([
                "explicit_host_request",
                "sandbox_unavailable",
                "external_network_request",
                "mcp_tool_call",
                "external_file_read",
                "external_file_write",
            ])
        );

        let mut oversized_tool_result = records[2].clone();
        oversized_tool_result["output"] = serde_json::Value::String("x".repeat(8 * 1024 + 1));
        assert!(validator.validate(&oversized_tool_result).is_err());
    }

    /// Valueless flags must not swallow the flag after them: getting it wrong
    /// silently drops whatever follows.
    #[test]
    fn parse_args_accepts_no_sandbox_without_consuming_the_next_flag() {
        let args = vec![
            "--no-sandbox".to_string(),
            "--model".to_string(),
            "test-model".to_string(),
        ];
        let parsed = parse_args(&args).unwrap();
        assert!(parsed.no_sandbox);
        assert_eq!(parsed.model.as_deref(), Some("test-model"));
    }

    #[test]
    fn parse_args_leaves_the_sandbox_on_by_default() {
        let parsed = parse_args(&["--model".to_string(), "m".to_string()]).unwrap();
        assert!(!parsed.no_sandbox, "confinement must be the default");
    }

    #[test]
    fn parse_args_accepts_yolo_without_consuming_the_next_flag() {
        let parsed = parse_args(&[
            "--yolo".to_string(),
            "--model".to_string(),
            "test-model".to_string(),
        ])
        .unwrap();
        assert!(parsed.yolo);
        assert_eq!(parsed.model.as_deref(), Some("test-model"));
    }

    /// An API root must reach the same endpoint here as it does in the TUI.
    /// Passing the resolved `base_url` straight to the provider would make an
    /// identical `[providers.*]` entry work interactively and 404 under
    /// `pluto run` — and the 404 comes back as an HTML page, so the failure
    /// names nothing.
    #[test]
    fn a_bare_api_root_reaches_chat_completions() {
        let resolved = |base: &str| {
            let args = RunArgs {
                base_url: Some(base.to_string()),
                model: Some("m".to_string()),
                ..RunArgs::default()
            };
            let config = EngineConfig::default();
            chat_completions_url(
                &resolve_runtime(&args, &config, &BTreeMap::new())
                    .unwrap()
                    .base_url,
            )
        };

        assert_eq!(
            resolved("https://opencode.ai/zen/v1"),
            "https://opencode.ai/zen/v1/chat/completions"
        );
        // A trailing slash is the same root.
        assert_eq!(
            resolved("https://opencode.ai/zen/v1/"),
            "https://opencode.ai/zen/v1/chat/completions"
        );
        // Already-complete URLs are left alone, so existing scripts keep working.
        assert_eq!(
            resolved("https://opencode.ai/zen/v1/chat/completions"),
            "https://opencode.ai/zen/v1/chat/completions"
        );
    }

    #[test]
    fn cli_values_override_runtime_configuration() {
        let args = RunArgs {
            model: Some("cli-model".to_string()),
            base_url: Some("https://cli.example/v1".to_string()),
            api_key_env: Some("CLI_KEY".to_string()),
            // Two budget dimensions are overridden, to prove the remaining ones
            // fall through to configuration rather than being reset.
            max_model_requests: NonZeroUsize::new(7),
            max_model_silence_secs: NonZeroU64::new(30),
            ..RunArgs::default()
        };
        let config = EngineConfig {
            runtime: Some(OpenAiRuntimeConfig {
                provider_id: "config-provider".to_string(),
                model: "config-model".to_string(),
                base_url: "https://config.example/v1".to_string(),
                api_key_env: "CONFIG_KEY".to_string(),
                budget: PromptTurnBudget {
                    max_model_requests: NonZeroUsize::new(40).unwrap(),
                    max_active_secs: NonZeroU64::new(900).unwrap(),
                    max_model_silence_secs: NonZeroU64::new(75).unwrap(),
                    max_total_tokens: NonZeroU64::new(5_000),
                    max_no_progress_model_requests: NonZeroUsize::new(12),
                },
                retry: pluto_engine::config::RetryConfig::default(),
                command_timeout_secs: 60,
                max_output_bytes: 8_192,
                max_file_bytes: 1024 * 1024,
            }),
            ..EngineConfig::default()
        };
        let runtime = resolve_runtime(&args, &config, &BTreeMap::new()).unwrap();
        assert_eq!(runtime.model, "cli-model");
        assert_eq!(runtime.base_url, "https://cli.example/v1");
        assert_eq!(runtime.api_key_env, "CLI_KEY");
        assert_eq!(runtime.budget.max_model_requests.get(), 7);
        assert_eq!(runtime.budget.max_active_secs.get(), 900);
        assert_eq!(runtime.budget.max_model_silence_secs.get(), 30);
        assert_eq!(
            runtime.budget.max_total_tokens.map(NonZeroU64::get),
            Some(5_000)
        );
        assert_eq!(runtime.provider_id, "config-provider");
    }

    /// A headless invocation with no endpoint flags must use the same selected
    /// catalog entry as the TUI. The stale `[runtime]` block is deliberately
    /// present: it is the split-brain configuration in which a headless run keeps
    /// using an old model after the picker persisted a new `default_model`.
    #[tokio::test]
    async fn headless_uses_the_shared_model_selection_before_legacy_runtime_values() {
        let _home = isolated_home();
        let server = MockServer::start().await;
        let body = concat!(
            "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"wire-model\",",
            "\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(body),
            )
            .mount(&server)
            .await;

        let home = _home.path();
        std::fs::create_dir_all(home.join(".pluto")).unwrap();
        let config = format!(
            r#"
default_model = "acme/catalog-model"

[agent]
active_provider = "acme"

[providers.acme]
base_url = "{}/v1"
api_key_env = "PLUTO_CONFIGURED_PROVIDER_KEY"

[models."acme/catalog-model"]
provider = "acme"
model = "wire-model"
supports_tools = true

[runtime]
provider_id = "stale-provider"
model = "stale-model"
base_url = "https://stale.example/v1"
api_key_env = "STALE_PROVIDER_KEY"
"#,
            server.uri()
        );
        std::fs::write(home.join(".pluto/config.toml"), config).unwrap();
        let key_name = "PLUTO_CONFIGURED_PROVIDER_KEY";
        // SAFETY: this test owns a unique credential name and holds HOME_LOCK.
        unsafe { std::env::set_var(key_name, "test-key") };

        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let output = root.path().join("output");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&output).unwrap();
        let prompt = root.path().join("prompt.md");
        std::fs::write(&prompt, "finish").unwrap();
        let events = output.join("events.jsonl");
        let args = vec![
            "--prompt-file".to_string(),
            prompt.display().to_string(),
            "--workspace".to_string(),
            workspace.display().to_string(),
            "--state-dir".to_string(),
            output.join("state").display().to_string(),
            "--events".to_string(),
            events.display().to_string(),
        ];

        assert_eq!(run_inner(&args, Default::default()).await.unwrap(), 0);
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1, "unexpected requests: {requests:?}");
        assert_eq!(
            requests[0].body_json::<serde_json::Value>().unwrap()["model"],
            "wire-model"
        );
        unsafe { std::env::remove_var(key_name) };
    }

    /// Headless sizes the history budget against the selected model.
    ///
    /// Assuming the default window hands a small model the history a large one
    /// can hold: the tool result below is far past what an 8k window carries,
    /// and nothing trims it, so the overflow reaches the user as a provider
    /// error instead of as a trim.
    #[tokio::test]
    async fn headless_trims_against_the_configured_model_window() {
        let _home = isolated_home();
        let server = MockServer::start().await;
        let tool_call = concat!(
            "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"wire-model\",",
            "\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"read-big\",",
            "\"type\":\"function\",\"function\":{\"name\":\"read_file\",",
            "\"arguments\":\"{\\\"absolute_path\\\":\\\"BIG_PATH\\\"}\"}}]},",
            "\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let finish = concat!(
            "data: {\"id\":\"2\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"wire-model\",",
            "\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );

        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let output = root.path().join("output");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&output).unwrap();
        // Past the ~71 KB of history a 32k window leaves, and well inside the
        // ~476 KB the default 200k window leaves, so the two sizings produce
        // visibly different follow-up requests.
        let big = workspace.join("big.txt");
        let body: String = (0..12_000)
            .map(|n| format!("line {n} of filler\n"))
            .collect();
        assert!(
            body.len() > 200_000,
            "the fixture must exceed what a 32k window carries"
        );
        std::fs::write(&big, &body).unwrap();

        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(tool_call.replace("BIG_PATH", &big.display().to_string())),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(finish),
            )
            .mount(&server)
            .await;

        let home = _home.path();
        std::fs::create_dir_all(home.join(".pluto")).unwrap();
        let config = format!(
            r#"
default_model = "acme/small-window"

[agent]
active_provider = "acme"

[tools]
max_output_bytes = 400000
max_file_bytes = 400000
approval = "auto_approve"

[context]
compaction = "trim"

[providers.acme]
base_url = "{}/v1"
api_key_env = "PLUTO_SMALL_WINDOW_KEY"

[models."acme/small-window"]
provider = "acme"
model = "wire-model"
supports_tools = true
max_context_size = 32000
max_output_size = 4000
"#,
            server.uri()
        );
        std::fs::write(home.join(".pluto/config.toml"), config).unwrap();
        let key_name = "PLUTO_SMALL_WINDOW_KEY";
        // SAFETY: this test owns a unique credential name and holds HOME_LOCK.
        unsafe { std::env::set_var(key_name, "test-key") };

        let prompt = root.path().join("prompt.md");
        std::fs::write(&prompt, "read the file").unwrap();
        let events = output.join("events.jsonl");
        let args = vec![
            "--prompt-file".to_string(),
            prompt.display().to_string(),
            "--workspace".to_string(),
            workspace.display().to_string(),
            "--state-dir".to_string(),
            output.join("state").display().to_string(),
            "--events".to_string(),
            events.display().to_string(),
        ];

        let code = run_inner(&args, Default::default()).await;
        unsafe { std::env::remove_var(key_name) };
        assert_eq!(code.unwrap(), 0);

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2, "expected a tool round trip");
        let follow_up = requests[1].body.len();
        assert!(
            follow_up < body.len() / 2,
            "the follow-up carried {follow_up} bytes of a {} byte file: the window \
             was not applied",
            body.len()
        );
        let recorded = std::fs::read_to_string(&events).unwrap();
        assert!(
            recorded.contains("\"kind\":\"progress\""),
            "a trim must be reported: {recorded}"
        );
    }

    /// The unknown-argument path makes a wrapper script passing `--max-turns`
    /// fail loudly rather than silently run under a default budget nobody
    /// chose.
    #[test]
    fn the_removed_max_turns_flag_is_rejected() {
        let error = parse_args(&["--max-turns".to_string(), "40".to_string()])
            .expect_err("--max-turns no longer exists");
        assert!(
            error.to_string().contains("--max-turns"),
            "the error must name the rejected flag: {error}"
        );
    }

    /// Zero is not a budget. `NonZero` parsing rejects it at the flag rather
    /// than at the first provider call.
    #[test]
    fn a_zero_budget_flag_is_rejected() {
        assert!(
            parse_args(&["--max-model-requests".to_string(), "0".to_string()]).is_err(),
            "zero model requests must not parse"
        );
        assert!(
            parse_args(&["--max-model-silence-secs".to_string(), "0".to_string()]).is_err(),
            "zero model silence must not parse"
        );
    }

    #[test]
    fn the_legacy_max_round_trips_flag_remains_an_alias() {
        let parsed = parse_args(&["--max-round-trips".to_string(), "7".to_string()])
            .expect("legacy flag remains compatible");
        assert_eq!(parsed.max_model_requests.map(NonZeroUsize::get), Some(7));
    }

    #[tokio::test]
    async fn headless_run_writes_public_events_without_secret_or_reasoning() {
        let _home = isolated_home();
        let server = MockServer::start().await;
        let body = concat!(
            "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"test-model\",",
            "\"choices\":[{\"index\":0,\"delta\":{\"reasoning\":\"private\"}}]}\n\n",
            "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"test-model\",",
            "\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}],",
            "\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":1,\"total_tokens\":3}}\n\n",
            "data: [DONE]\n\n"
        );
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(body),
            )
            .mount(&server)
            .await;

        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let logs = root.path().join("logs");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&logs).unwrap();
        let prompt = root.path().join("prompt.md");
        fs::write(&prompt, "finish").unwrap();
        let events = logs.join("events.jsonl");
        let secret_name = "PLUTO_HEADLESS_TEST_KEY";
        let secret = "must-not-be-persisted";
        // SAFETY: this test uses a unique variable name and no other test reads it.
        unsafe { std::env::set_var(secret_name, secret) };
        let args = vec![
            "--prompt-file".to_string(),
            prompt.display().to_string(),
            "--workspace".to_string(),
            workspace.display().to_string(),
            "--state-dir".to_string(),
            logs.join("state").display().to_string(),
            "--events".to_string(),
            events.display().to_string(),
            "--model".to_string(),
            "test-model".to_string(),
            "--base-url".to_string(),
            format!("{}/v1/chat/completions", server.uri()),
            "--api-key-env".to_string(),
            secret_name.to_string(),
        ];

        assert_eq!(run_inner(&args, Default::default()).await.unwrap(), 0);
        let recorded = fs::read_to_string(events).unwrap();
        assert!(recorded.contains("\"schema_version\":\"pluto.events/v6\""));
        assert!(recorded.contains("\"status\":\"completed\""));
        assert!(recorded.contains("\"content\":\"done\""));
        assert!(!recorded.contains("private"));
        assert!(!recorded.contains(secret));
        unsafe { std::env::remove_var(secret_name) };
    }

    /// Headless has no trusted approval channel, so a call that needs host
    /// approval is denied and the reason recorded.
    ///
    /// `--no-sandbox` states the premise rather than relying on the machine
    /// having no sandbox. Inferring it from the host asserts "this laptop cannot
    /// confine commands", which is not the contract and stops holding the moment
    /// a platform backend is built in.
    #[tokio::test]
    async fn headless_denies_missing_sandbox_and_records_the_reason() {
        let _home = isolated_home();
        let server = MockServer::start().await;
        let first_response = r#"data: {"id":"1","object":"chat.completion.chunk","created":0,"model":"test-model","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"sandbox-headless","type":"function","function":{"name":"bash","arguments":"{\"command\":\"printf retained\"}"}}]},"finish_reason":"tool_calls"}]}

data: [DONE]

"#;
        let second_response = r#"data: {"id":"2","object":"chat.completion.chunk","created":0,"model":"test-model","choices":[{"index":0,"delta":{"content":"recovered"},"finish_reason":"stop"}]}

data: [DONE]

"#;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("\"role\":\"tool\""))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(second_response),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(first_response),
            )
            .with_priority(2)
            .mount(&server)
            .await;

        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let logs = root.path().join("logs");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&logs).unwrap();
        let prompt = root.path().join("prompt.md");
        fs::write(&prompt, "run the command").unwrap();
        let events = logs.join("events.jsonl");
        let secret_name = "PLUTO_HEADLESS_APPROVAL_TEST_KEY";
        unsafe { std::env::set_var(secret_name, "test-secret") };
        let args = vec![
            "--prompt-file".to_string(),
            prompt.display().to_string(),
            "--workspace".to_string(),
            workspace.display().to_string(),
            "--state-dir".to_string(),
            logs.join("state").display().to_string(),
            "--events".to_string(),
            events.display().to_string(),
            "--model".to_string(),
            "test-model".to_string(),
            "--base-url".to_string(),
            format!("{}/v1/chat/completions", server.uri()),
            "--api-key-env".to_string(),
            secret_name.to_string(),
            "--no-sandbox".to_string(),
        ];

        assert_eq!(run_inner(&args, Default::default()).await.unwrap(), 0);
        let recorded = fs::read_to_string(events).unwrap();
        assert!(recorded.contains("\"kind\":\"approval_denied\""));
        assert!(recorded.contains("\"sandbox_unavailable\""));
        assert!(recorded.contains("\"status\":\"error\""));
        assert!(recorded.contains("recovered"));
        assert!(!fs::read_dir(&workspace).unwrap().any(|entry| {
            entry
                .ok()
                .is_some_and(|entry| entry.file_name() == "retained")
        }));
        unsafe { std::env::remove_var(secret_name) };
    }

    #[cfg(unix)]
    mod mcp {
        use super::*;
        use crate::mcp_fixture::{FixtureProcess, McpFixture, runtime_input};

        const KEY: &str = "PLUTO_HEADLESS_MCP_TEST_KEY";

        struct Run {
            root: tempfile::TempDir,
            model: MockServer,
            args: Vec<String>,
            _home: IsolatedHome,
        }

        /// A run whose model answers after `delay`.
        async fn run(delay: Duration) -> Run {
            let home = isolated_home();
            let model = MockServer::start().await;
            let body = concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},",
                "\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
            );
            let answer = ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body)
                .set_delay(delay);
            let mock = Mock::given(method("POST")).respond_with(answer);
            mock.mount(&model).await;
            // SAFETY: HOME_LOCK is held, and only these tests read the variable.
            unsafe { std::env::set_var(KEY, "test-key") };

            let root = tempfile::tempdir().unwrap();
            let path = |name: &str| root.path().join(name).display().to_string();
            fs::create_dir_all(path("workspace")).unwrap();
            fs::write(path("prompt.md"), "finish").unwrap();
            let args = [
                ["--prompt-file", &path("prompt.md")],
                ["--workspace", &path("workspace")],
                ["--state-dir", &path("state")],
                ["--events", &path("events.jsonl")],
                ["--model", "test-model"],
                ["--base-url", &format!("{}/v1", model.uri())],
                ["--api-key-env", KEY],
            ];
            let args = args.concat().into_iter().map(String::from).collect();
            Run {
                root,
                model,
                args,
                _home: home,
            }
        }

        /// The server and its background process.
        fn both(fixture: &McpFixture) -> Vec<FixtureProcess> {
            let mut processes = fixture.wait_for("a.server", 1);
            processes.extend(fixture.wait_for("a.grandchild", 1));
            processes
        }

        fn assert_ended_on_request(fixture: &McpFixture) {
            let processes = both(fixture);
            assert!(!processes.iter().any(FixtureProcess::is_alive));
            assert_eq!(fixture.processes("a.ended"), processes[..1]);
        }

        #[tokio::test]
        async fn a_run_ends_its_servers() {
            let run = run(Duration::ZERO).await;
            let fixture = McpFixture::new();
            let servers = runtime_input(&fixture.entry("a", "grandchild", ""));
            assert_eq!(run_inner(&run.args, servers).await.unwrap(), 0);
            assert_ended_on_request(&fixture);
        }

        #[tokio::test]
        async fn an_error_before_the_prompt_ends_the_servers() {
            let run = run(Duration::ZERO).await;
            fs::create_dir(run.root.path().join("events.jsonl")).unwrap();
            let fixture = McpFixture::new();
            let servers = runtime_input(&fixture.entry("a", "grandchild", ""));
            let error = run_inner(&run.args, servers).await.unwrap_err();
            assert!(error.to_string().contains("event file"), "{error:#}");
            assert_ended_on_request(&fixture);
        }

        /// Interrupts this process from the time that `ready` says so.
        async fn interrupted_run(
            run: &Run,
            servers: McpRuntimeInput,
            ready: impl AsyncFn() -> bool,
        ) -> i32 {
            let interrupt = async {
                loop {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    if ready().await {
                        // SAFETY: the run has a handler for this signal.
                        unsafe { libc::raise(libc::SIGINT) };
                    }
                }
            };
            let interrupted = async {
                tokio::select! {
                    code = run_inner(&run.args, servers) => code.unwrap(),
                    () = interrupt => unreachable!(),
                }
            };
            let limit = Duration::from_secs(30);
            tokio::time::timeout(limit, interrupted).await.unwrap()
        }

        #[tokio::test]
        async fn an_interrupt_while_the_servers_start_leaves_no_process() {
            let run = run(Duration::ZERO).await;
            let fixture = McpFixture::new();
            let behavior = "silent ignore-term ignore-eof grandchild";
            let entry = fixture.entry("a", behavior, "startup_timeout_secs = 300");
            let started = async || !fixture.processes("a.server").is_empty();
            let code = interrupted_run(&run, runtime_input(&entry), started).await;
            assert_eq!(code, 130);
            both(&fixture).iter().for_each(FixtureProcess::wait_for_end);
            assert!(run.model.received_requests().await.unwrap().is_empty());
        }

        #[tokio::test]
        async fn an_interrupted_run_ends_its_servers() {
            let run = run(Duration::from_secs(300)).await;
            let fixture = McpFixture::new();
            let servers = runtime_input(&fixture.entry("a", "grandchild", ""));
            let asked = async || !run.model.received_requests().await.unwrap().is_empty();
            assert_eq!(interrupted_run(&run, servers, asked).await, 130);
            assert_ended_on_request(&fixture);
        }
    }
}
