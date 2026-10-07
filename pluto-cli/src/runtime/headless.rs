use std::collections::BTreeMap;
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
use pluto_engine::history::{History, WorkspaceKey};
use pluto_engine::providers;
use pluto_engine::runtime::HeadlessOptions;
use pluto_engine::tools::{ApprovalPolicy, ApprovalReason, MutationDrain};
use serde::Serialize;

use super::session;
use crate::config::ensure_config_file;
use crate::paths::StateLayout;

/// v4 adds summarization lifecycle records and separate auxiliary-request
/// usage. Older schema files stay on disk unchanged as the historical
/// contract; the binary emits the newest only.
///
/// v3 added `progress` and `session_diff`. `session_diff` predates it and was
/// emitted under the v2 discriminator without ever appearing in its enum, so v2
/// streams from that period do not validate against v2.
const EVENT_SCHEMA: &str = "pluto.events/v4";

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
        self.sequence += 1;
        serde_json::to_writer(
            &mut self.writer,
            &EventRecord {
                schema_version: EVENT_SCHEMA,
                sequence: self.sequence,
                timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
                session_id: &self.session_id,
                pluto_version: env!("CARGO_PKG_VERSION"),
                provider_id: &self.runtime.provider_id,
                model_id: &self.runtime.model,
                event,
            },
        )?;
        self.writer.write_all(b"\n")?;
        self.writer.flush()?;
        Ok(())
    }
}

pub async fn run(raw_args: &[String]) -> i32 {
    match run_inner(raw_args).await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("pluto run: {error:#}");
            1
        }
    }
}

async fn run_inner(raw_args: &[String]) -> Result<i32> {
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

    // `pluto.db` inside the override directory. A `visor.db` left there by a
    // pre-rename run is not opened and not merged.
    let db_path = StateLayout::at(&state_dir).db();
    let store = Arc::new(History::connect(&db_path).await?);
    let history = Arc::clone(&store);
    let workspace_key = WorkspaceKey::new(&workspace);
    let approval = if args.yolo {
        ApprovalPolicy::AutoApprove
    } else {
        config.tools.approval
    };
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
    ));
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
    let mut runtime_session =
        session::RuntimeSession::new(pluto_engine::runtime::build_headless(runtime_options)?);
    let runner = Arc::clone(runtime_session.runner());
    let mut event_rx = runtime_session.take_event_rx()?;
    let input_rx = runtime_session.take_input_rx()?;
    let session_id = uuid::Uuid::new_v4().to_string();
    history
        .register_session(&session_id, &workspace_key)
        .await?;
    let mut recorder = Recorder::create(&events_path, session_id.clone(), runtime)?;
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
                recorder.record(EventData::Terminal { status: "infrastructure_failure" })?;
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
                    AgentEvent::ApprovalRequested { request_id, calls } => {
                        // Headless mode has no authenticated human interaction
                        // channel. Fail closed and return tool errors to the
                        // model instead of inventing an implicit approval flag.
                        recorder.record(EventData::ApprovalDenied {
                            request_id: request_id.clone(),
                            calls: calls.len(),
                            reasons: calls.iter().map(|call| call.reason).collect(),
                        })?;
                        runner
                            .resolve_approval(request_id, ApprovalDecision::Deny)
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
                            cached_input_tokens,
                            cache_write_tokens,
                        })?;
                    }
                    AgentEvent::AuxiliaryUsage { usage: Some(usage) } => {
                        recorder.record(EventData::AuxiliaryUsage {
                            input_tokens: usage.input_tokens,
                            output_tokens: usage.output_tokens,
                            cached_input_tokens: usage.cached_input_tokens,
                            cache_write_tokens: usage.cache_write_tokens,
                        })?;
                    }
                    AgentEvent::AuxiliaryUsage { usage: None }
                    | AgentEvent::ContextSnapshot(_) => {}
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
                        recorder.record(EventData::Terminal { status: "budget_exhausted" })?;
                        shutdown_actor(&runner, &mut loop_handle).await;
                        // Partial work is real work: whatever the model
                        // produced before it ran out still goes to stdout.
                        let mut stdout = std::io::stdout().lock();
                        stdout.write_all(final_text.as_bytes())?;
                        stdout.flush()?;
                        return Ok(3);
                    }
                    AgentEvent::PromptTurnComplete { response: _ } => {
                        // Record the request-end diff (when `--diff` was given)
                        // before the terminal event, so a consumer sees the
                        // final state this run produced.
                        record_diff(args.diff, &runner, &mut recorder).await?;
                        recorder.record(EventData::Terminal { status: "completed" })?;
                        shutdown_actor(&runner, &mut loop_handle).await;
                        let mut stdout = std::io::stdout().lock();
                        stdout.write_all(final_text.as_bytes())?;
                        stdout.flush()?;
                        return Ok(0);
                    }
                    AgentEvent::PromptTurnCancelled => {
                        recorder.record(EventData::Terminal { status: "cancelled" })?;
                        shutdown_actor(&runner, &mut loop_handle).await;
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
                        recorder.record(EventData::Terminal { status: "completed" })?;
                        shutdown_actor(&runner, &mut loop_handle).await;
                        let mut stdout = std::io::stdout().lock();
                        stdout.write_all(final_text.as_bytes())?;
                        stdout.flush()?;
                        return Ok(0);
                    }
                    // Context trimming and similar diagnostics are progress
                    // from an active turn. They must not terminate a
                    // headless run before the model's actual response.
                    AgentEvent::Progress(message) => {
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
                        recorder.record(EventData::Terminal { status: "faulted" })?;
                        shutdown_actor(&runner, &mut loop_handle).await;
                        return Ok(2);
                    }
                }
            }
        }
    }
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
) {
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

    /// The published schema is a contract with consumers who never compile
    /// against these types, so it has to be checked against real emitted
    /// records rather than reviewed by eye.
    ///
    /// Records are produced through the same `Recorder` production writes with,
    /// and every payload is built from the engine's own types
    /// (`BudgetKind::as_str`, `BudgetUsage`, `BudgetWarning`), so a renamed
    /// field or a new terminal status fails here instead of silently shipping
    /// a stream the schema rejects.
    ///
    /// The sample list below is checked against the schema's `kind` enum in
    /// both directions, and `kind_of` matches `EventData` exhaustively. A
    /// hand-maintained list alone is what let `session_diff` ship for releases
    /// under a discriminator whose enum never listed it.
    #[test]
    fn every_emitted_event_kind_conforms_to_the_published_schema() {
        let schema_source = fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .expect("workspace root")
                .join("docs/pluto.events.v4.schema.json"),
        )
        .expect("read the published v4 schema");
        let schema: serde_json::Value =
            serde_json::from_str(&schema_source).expect("the published schema is valid JSON");
        assert_eq!(
            schema["properties"]["schema_version"]["const"], EVENT_SCHEMA,
            "the schema file and the emitted discriminator disagree"
        );
        let validator = jsonschema::validator_for(&schema).expect("compile the v4 schema");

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

        let expected = events.len();
        for event in events {
            recorder.record(event).expect("record event");
        }
        drop(recorder);

        let written = fs::read_to_string(&events_path).expect("read events");
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines.len(), expected, "every event must be written");
        for &line in &lines {
            let record: serde_json::Value =
                serde_json::from_str(line).expect("each line is one JSON object");
            if let Err(error) = validator.validate(&record) {
                panic!("emitted record violates the published schema: {error}\n{line}");
            }
        }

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

    /// Valueless flags must not swallow the flag after them. `--yolo` had this
    /// test; `--no-sandbox` is parsed the same way and needs the same guard,
    /// because getting it wrong silently drops whatever follows.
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
    /// Passing the resolved `base_url` straight to the provider made an
    /// identical `[providers.*]` entry work interactively and 404 under
    /// `pluto run` — and the 404 came back as an HTML page, so the failure
    /// named nothing.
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

        assert_eq!(run_inner(&args).await.unwrap(), 0);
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

        let code = run_inner(&args).await;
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

    /// `--max-turns` was removed, not renamed. The unknown-argument path is
    /// what makes a stale wrapper script fail loudly rather than silently run
    /// under a default budget nobody chose.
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

        assert_eq!(run_inner(&args).await.unwrap(), 0);
        let recorded = fs::read_to_string(events).unwrap();
        assert!(recorded.contains("\"schema_version\":\"pluto.events/v4\""));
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

        assert_eq!(run_inner(&args).await.unwrap(), 0);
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
}
