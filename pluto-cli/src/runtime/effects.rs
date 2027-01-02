use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use pluto_engine::agent::{AgentRunner, SubagentRuntimeHandle};
use pluto_engine::config::EngineConfig;
use pluto_engine::credentials;
use pluto_engine::history::WorkspaceKey;
use pluto_engine::identity::BackgroundTaskId;
use pluto_engine::mcp::McpRuntime;
use pluto_engine::models::{RefreshReason, RefreshScope, RefreshService};
use pluto_engine::tools::subagent::{ApprovalRouteOutcome, SubagentError};
use pluto_engine::tools::{ApprovalPolicy, BACKGROUND_DETAIL_OUTPUT_LINES, BackgroundUiSnapshot};
use tokio::sync::mpsc::error::TrySendError;

use super::approval_keys::ApprovalKeys;
use super::renderer::ActiveRenderer;
use super::session::TaskRegistrar;
use crate::config::{CliConfig, StatusLinePreferences};
use crate::paths::StateLayout;
use crate::paths::home_relative;
use crate::state::CliState;
use crate::theme::ThemeSelection;
use crate::ui::contract::SessionLaunch;
use crate::ui::contract::{PromptDispatch, UiEffect};
use crate::ui::permissions_picker::GrantChoice;
use crate::ui::screen::Screen;
use crate::ui::screen::statusline::StatusLine;
use crate::ui::session_picker::SessionChoice;
use pluto_engine::tools::{ApprovalReason, GrantKey, GrantScope};
use pluto_tui::theme::ThemeCatalog;
use std::time::SystemTime;

/// The dependencies effect execution draws on that never change over a run.
///
/// Built once by `run_app` and borrowed for the life of the loop. Kept apart
/// from [`HostState`] along the one seam that matters to the borrow checker:
/// everything here is read, everything there is written, so the loop can go on
/// touching the renderer directly between effect batches.
///
/// The executor talks to the engine only through the `AgentRunner` — never to
/// a store directly. Prompt submission *and* prompt persistence live behind
/// it; the concrete history service is a bootstrap/session concern and never
/// crosses into the UI layer.
pub(super) struct EffectDeps {
    runner: Arc<AgentRunner>,
    subagents: Option<SubagentRuntimeHandle>,
    mcp: Arc<McpRuntime>,
    session_id: String,
    catalog: ThemeCatalog,
    workspace: PathBuf,
    /// Where an effect sends work whose result must reach the reducer. Only
    /// the provider flow uses it today; it is the same route the driver takes.
    control: tokio::sync::mpsc::Sender<crate::ui::contract::UiCommand>,
    /// Where an effect hands a task it spawned, so the session owns it and
    /// shutdown can account for it.
    tasks: TaskRegistrar,
    refresh: Option<RefreshService>,
    /// Carried rather than re-resolved per effect, so a persist cannot write
    /// to a different tree than the session was loaded from.
    layout: StateLayout,
}

/// What an [`EffectDeps`] is built from.
pub(super) struct EffectParts {
    pub(super) runner: Arc<AgentRunner>,
    pub(super) subagents: Option<SubagentRuntimeHandle>,
    pub(super) mcp: Arc<McpRuntime>,
    pub(super) session_id: String,
    pub(super) catalog: ThemeCatalog,
    pub(super) workspace: PathBuf,
    pub(super) control: tokio::sync::mpsc::Sender<crate::ui::contract::UiCommand>,
    pub(super) tasks: TaskRegistrar,
    pub(super) refresh: Option<RefreshService>,
    pub(super) layout: StateLayout,
}

impl EffectDeps {
    pub(super) fn subagents(&self) -> Option<&SubagentRuntimeHandle> {
        self.subagents.as_ref()
    }

    pub(super) fn refresh_service(&self) -> Option<RefreshService> {
        self.refresh.clone()
    }

    pub(super) async fn reconfigure_refresh(&self) -> Result<Option<Vec<String>>> {
        let Some(service) = self.refresh.clone() else {
            return Ok(None);
        };
        let config_path = self.layout.config();
        let config = EngineConfig::load(&config_path)?;
        let credentials = credentials::load(self.layout.credentials());
        let names = service
            .reconfigure(&config, &credentials, reqwest::Client::new())
            .await;
        Ok(Some(names))
    }

    /// The theme catalog these dependencies own.
    ///
    /// Rebuilding the command registry after a provider reload needs the same
    /// catalog `builtin_registry` was first built from; borrowing it here
    /// keeps one owner rather than a second copy that could drift.
    pub(super) fn theme_catalog(&self) -> &ThemeCatalog {
        &self.catalog
    }

    pub(super) fn new(parts: EffectParts) -> Self {
        let EffectParts {
            runner,
            subagents,
            mcp,
            session_id,
            catalog,
            workspace,
            control,
            tasks,
            refresh,
            layout,
        } = parts;
        Self {
            runner,
            subagents,
            mcp,
            session_id,
            catalog,
            workspace,
            control,
            tasks,
            refresh,
            layout,
        }
    }
    pub(super) async fn execute(
        &self,
        effect: UiEffect,
        host: &mut HostState,
        dispatch: PromptDispatch,
        screen: &Screen,
    ) -> Result<ExecutionOutcome> {
        let outcome = match effect {
            UiEffect::SubmitPrompt(text) => {
                if dispatch == PromptDispatch::SubmitToRunner {
                    // Direct user submit: the runner's actor loop accepts the
                    // prompt and records it (via `record_prompt`) as part of
                    // beginning the turn.
                    self.runner.prompt(text).await?;
                } else {
                    // The driver already called `runner.prompt` (the mock
                    // drivers pre-submit). Those drivers replaced the actor
                    // loop, so nothing there records the prompt — completing
                    // that record step is the executor's one remaining job.
                    // Through the runner, not a store, so the UI layer stays
                    // store-free.
                    self.runner.record_prompt(&self.session_id, &text).await?;
                }
                ExecutionOutcome::Continue
            }
            UiEffect::SubmitSteer(request) => {
                self.runner.steer(request).await?;
                ExecutionOutcome::Continue
            }
            UiEffect::CancelAgent => {
                self.runner.cancel().await?;
                ExecutionOutcome::Continue
            }
            UiEffect::ResolveApproval {
                issuing_message_id,
                request_id,
                decision,
            } => {
                self.runner
                    .resolve_approval(issuing_message_id, request_id, decision)
                    .await?;
                ExecutionOutcome::Continue
            }
            UiEffect::ResolveApprovalCalls {
                issuing_message_id,
                request_id,
                decisions,
            } => {
                for (call_id, decision) in decisions {
                    self.runner
                        .resolve_approval_call(
                            issuing_message_id,
                            request_id.as_str(),
                            call_id,
                            decision,
                        )
                        .await?;
                }
                ExecutionOutcome::Continue
            }
            UiEffect::ResolveSubagentApproval {
                id,
                request_id,
                decisions,
            } => {
                if let Some(handle) = self.subagents.clone() {
                    self.tasks.register(
                        "subagent_approval",
                        tokio::spawn(async move {
                            match handle
                                .resolve_child_approval(&id, &request_id, decisions)
                                .await
                            {
                                Ok(ApprovalRouteOutcome::Applied) => {}
                                Ok(ApprovalRouteOutcome::Withdrawn)
                                | Ok(ApprovalRouteOutcome::AlreadyResolved) => {
                                    tracing::debug!(subagent_id = %id, "child approval was already withdrawn or resolved");
                                }
                                Err(error @ (SubagentError::UnknownSubagent(_)
                                | SubagentError::SubagentFinished(_)
                                | SubagentError::SubagentStopping(_))) => {
                                    tracing::debug!(subagent_id = %id, %error, "child approval decision was no longer applicable");
                                }
                                Err(error) => {
                                    tracing::warn!(subagent_id = %id, %error, "child approval decision failed");
                                }
                            }
                        }),
                    );
                }
                ExecutionOutcome::Continue
            }
            UiEffect::CancelSubagents { ids } => {
                if let Some(handle) = self.subagents.clone() {
                    self.tasks.register(
                        "subagent_cancel",
                        tokio::spawn(async move {
                            for (id, result) in handle.cancel_selected(&ids).await {
                                match result {
                                    Ok(_) => {}
                                    Err(error @ (SubagentError::UnknownSubagent(_)
                                    | SubagentError::SubagentFinished(_)
                                    | SubagentError::SubagentStopping(_))) => {
                                        tracing::debug!(subagent_id = %id, %error, "selected child cancellation was no longer applicable");
                                    }
                                    Err(error) => {
                                        tracing::warn!(subagent_id = %id, %error, "selected child cancellation failed");
                                    }
                                }
                            }
                        }),
                    );
                }
                ExecutionOutcome::Continue
            }
            UiEffect::ExecuteSubagentAction {
                id,
                ordinal,
                request,
                action,
            } => {
                let handle = self.subagents.clone();
                let runner = self.runner.clone();
                let control = self.control.clone();
                self.tasks.register(
                    "subagent_action",
                    tokio::spawn(async move {
                        let kind = action.kind();
                        let result = match action {
                            crate::ui::contract::SubagentAction::Message(text) => {
                                match handle {
                                    Some(handle) => handle
                                        .send_to_child(&id, text)
                                        .await
                                        .map(|_| ())
                                        .map_err(subagent_action_error),
                                    None => Err("Subagent runtime is unavailable.".to_string()),
                                }
                            }
                            crate::ui::contract::SubagentAction::Cancel => {
                                match handle {
                                    Some(handle) => handle
                                        .cancel_selected(std::slice::from_ref(&id))
                                        .await
                                        .into_iter()
                                        .find(|(child_id, _)| child_id == &id)
                                        .map(|(_, result)| match result {
                                            Ok(
                                                pluto_engine::tools::subagent::CancelOutcome::Cancelled
                                                | pluto_engine::tools::subagent::CancelOutcome::Killed,
                                            ) => Ok(()),
                                            Ok(pluto_engine::tools::subagent::CancelOutcome::AlreadyFinished) => {
                                                Err("Child has finished. Press f to follow up.".to_string())
                                            }
                                            Err(error) => Err(subagent_action_error(error)),
                                        })
                                        .unwrap_or_else(|| {
                                            Err("Child is no longer available.".to_string())
                                        }),
                                    None => Err("Subagent runtime is unavailable.".to_string()),
                                }
                            }
                            crate::ui::contract::SubagentAction::FollowUp(prompt) => runner
                                .continue_subagent(id.clone(), prompt)
                                .await
                                .map_err(|error| format!("Follow-up failed: {error:#}")),
                        };
                        if control
                            .send(crate::ui::contract::UiCommand::SubagentActionFinished {
                                id,
                                ordinal,
                                request,
                                kind,
                                result,
                            })
                            .await
                            .is_err()
                        {
                            tracing::debug!("subagent action result arrived after the UI ended");
                        }
                    }),
                );
                ExecutionOutcome::Continue
            }
            UiEffect::LoadSubagentTranscript { id, request } => {
                if let Some(handle) = self.subagents.clone() {
                    let control = self.control.clone();
                    self.tasks.register(
                        "subagent_transcript",
                        tokio::spawn(async move {
                            let entries = match handle.restore_transcript(&id).await {
                                Ok(Some(entries)) => Ok(entries),
                                Ok(None) => {
                                    Err("child transcript is no longer available".to_string())
                                }
                                Err(error) => {
                                    tracing::warn!(subagent_id = %id, %error, "failed to restore child transcript");
                                    Err("child transcript could not be loaded".to_string())
                                }
                            };
                            if control
                                .send(crate::ui::contract::UiCommand::SubagentTranscriptLoaded {
                                    id,
                                    request,
                                    entries,
                                })
                                .await
                                .is_err()
                            {
                                tracing::debug!(
                                    "child transcript result arrived after the UI ended"
                                );
                            }
                        }),
                    );
                }
                ExecutionOutcome::Continue
            }
            UiEffect::SetTheme { slug } => {
                if let Ok(loaded) = self.catalog.resolve(ThemeSelection::Bundled(slug.clone())) {
                    host.renderer.set_theme(loaded.theme);
                    host.active_theme = ThemeSelection::Bundled(slug);
                } else {
                    tracing::warn!("theme switch rejected");
                }
                ExecutionOutcome::Continue
            }
            UiEffect::SetLayout(_) => ExecutionOutcome::Continue,
            UiEffect::RequestModelSwitch {
                id,
                reasoning_effort,
                persist,
            } => {
                if persist {
                    record_cli_state("model", &mut host.cli_state, &self.layout, |state, path| {
                        state.record_model(path, &id)
                    });
                }
                // The engine validates and swaps first, then announces the
                // result on the same event channel the reducer consumes. The
                // UI therefore cannot expose or persist a rejected request.
                self.runner
                    .request_model_switch_with_options(&id, reasoning_effort)
                    .await?;
                ExecutionOutcome::Continue
            }
            UiEffect::RefreshModels { scope, reason } => {
                if let Some(service) = self.refresh.clone() {
                    self.spawn_model_refresh(service, scope, reason);
                } else {
                    tracing::warn!("model refresh requested without a refresh service");
                }
                ExecutionOutcome::Continue
            }
            UiEffect::ModelSelectionRejected { .. } => ExecutionOutcome::Continue,
            UiEffect::RequestAgentSwitch { name, persist } => {
                // Same shape as the model switch: ask, and let the engine's
                // acknowledgement decide what the screen commits. The MRU is
                // recorded here rather than on acceptance because it records
                // what the user asked for, which is true either way.
                if persist {
                    record_cli_state("agent", &mut host.cli_state, &self.layout, |state, path| {
                        state.record_agent(path, &name, &self.workspace)
                    });
                }
                self.runner.request_agent_switch(&name).await?;
                ExecutionOutcome::Continue
            }
            UiEffect::SetAutoApprove(enabled) => {
                self.runner.set_approval_policy(if enabled {
                    ApprovalPolicy::AutoApprove
                } else {
                    ApprovalPolicy::Ask
                });
                ExecutionOutcome::Continue
            }
            UiEffect::SetCompaction(mode) => {
                self.runner.set_compaction_mode(mode);
                let path = self.layout.config();
                Self::persist_compaction_or_report(&self.runner, &path, mode).await;
                ExecutionOutcome::Continue
            }
            UiEffect::ClearTranscript => {
                // The reducer already reduced `screen` to its session header.
                // Nothing external to do — but the terminal still holds the old
                // cement rows, and the ordinary append-only Update path can
                // never reclaim them (emit-once watermark, scrollback planned
                // monotonically). Force the reflow/purge path, the only render
                // that rewrites the screen from the model.
                host.renderer.request_transcript_clear();
                ExecutionOutcome::Continue
            }
            UiEffect::OpenResumePicker => {
                self.spawn_session_listing();
                ExecutionOutcome::Continue
            }
            UiEffect::ResumeSession { id } => {
                ExecutionOutcome::LaunchSession(SessionLaunch::Resume { session_id: id })
            }
            UiEffect::OpenPermissionsPicker => {
                self.spawn_grant_listing();
                ExecutionOutcome::Continue
            }
            UiEffect::ShowMcpServers => {
                let servers = self.mcp.status();
                let tool_loading = self.mcp.tool_loading_decision();
                let control = self.control.clone();
                self.spawn("mcp_status", async move {
                    deliver(
                        &control,
                        crate::ui::contract::UiCommand::McpServers {
                            servers,
                            tool_loading,
                        },
                        "MCP status",
                    )
                    .await;
                });
                ExecutionOutcome::Continue
            }
            UiEffect::OpenBackgroundJobs => {
                let runner = Arc::clone(&self.runner);
                let control = self.control.clone();
                let session_id = self.session_id.clone();
                self.spawn("background_jobs_open", async move {
                    let snapshot = runner
                        .execution_context()
                        .background_commands()
                        .ui_snapshot(None, BACKGROUND_DETAIL_OUTPUT_LINES);
                    deliver(
                        &control,
                        crate::ui::contract::UiCommand::BackgroundJobsSnapshot {
                            session_id,
                            snapshot,
                            open: true,
                        },
                        "background jobs open",
                    )
                    .await;
                });
                ExecutionOutcome::Continue
            }
            // Compute and send inline so sequential refreshes cannot be reordered by
            // concurrent spawned tasks delivering older snapshots after newer ones.
            UiEffect::RefreshBackgroundJobs { detail_task_id } => {
                let parsed = detail_task_id
                    .as_deref()
                    .and_then(|id| BackgroundTaskId::try_from(id).ok());
                let snapshot = self
                    .runner
                    .execution_context()
                    .background_commands()
                    .ui_snapshot(parsed.as_ref(), BACKGROUND_DETAIL_OUTPUT_LINES);
                self.send_background_snapshot(snapshot);
                ExecutionOutcome::Continue
            }
            UiEffect::StopBackgroundJob {
                task_id,
                force,
                detail_task_id,
            } => {
                let manager = self.runner.execution_context().background_commands();
                if !manager.request_kill_for_ui(&task_id, force) {
                    tracing::debug!(task_id = %task_id, "background stop named an unknown or invalid job");
                }
                let parsed = detail_task_id
                    .as_deref()
                    .and_then(|id| BackgroundTaskId::try_from(id).ok());
                let snapshot = manager.ui_snapshot(parsed.as_ref(), BACKGROUND_DETAIL_OUTPUT_LINES);
                self.send_background_snapshot(snapshot);
                ExecutionOutcome::Continue
            }
            UiEffect::RevokeGrant { id } => {
                self.spawn_grant_revocation(id);
                ExecutionOutcome::Continue
            }
            UiEffect::Diff { path } => {
                self.spawn_diff(path);
                ExecutionOutcome::Continue
            }
            UiEffect::PlanHandoff { .. } => {
                tracing::warn!("plan handoff effect reached runtime without reducer resolution");
                ExecutionOutcome::Continue
            }
            UiEffect::LaunchSession(launch) => ExecutionOutcome::LaunchSession(launch),
            UiEffect::PersistPreferences => {
                persist_ui_config(screen, &host.active_theme, &self.layout);
                ExecutionOutcome::Continue
            }
            UiEffect::AddProvider { name, api_key } => {
                self.spawn_provider_setup(name, api_key);
                ExecutionOutcome::Continue
            }
            UiEffect::Quit => ExecutionOutcome::Quit,
        };
        Ok(outcome)
    }

    async fn persist_compaction_or_report(
        runner: &AgentRunner,
        path: &Path,
        mode: pluto_engine::config::CompactionMode,
    ) {
        if let Err(error) = CliConfig::persist_compaction(path, mode) {
            // The live runner already applied the choice. Keep the active turn
            // running, but make the persistence failure visible in its transcript.
            tracing::warn!(
                %error,
                config_path = %path.display(),
                "context compaction changed for this run but could not be saved"
            );
            let message = format!(
                "Compaction mode changed for this run, but could not save {}: {error}",
                path.display()
            );
            if let Err(send) = runner
                .emit(pluto_engine::agent::AgentEvent::Progress(message))
                .await
            {
                tracing::warn!(%send, "could not report compaction config persistence failure");
            }
        }
    }

    /// Spawn the `/resume` listing.
    ///
    /// The session list is an async store read the reducer cannot perform, so
    /// the rows come back as a `UiCommand` and reach the model on the bridge's
    /// turn. That is what lets every effect take `&Screen` rather than `&mut`.
    /// Listing goes through the runner, not a store, so the executor's "talk to
    /// the engine only via the AgentRunner" rule holds.
    fn spawn_session_listing(&self) {
        let runner = Arc::clone(&self.runner);
        let control = self.control.clone();
        // The store is global to the machine, so the picker can list sessions
        // from other checkouts. They stay listed — resuming across workspaces is
        // allowed and reported, not blocked — but the comparison happens here,
        // where the process workspace and the engine's `WorkspaceKey` are both
        // in scope.
        let here = WorkspaceKey::new(&self.workspace);
        self.spawn("resume_picker", async move {
            let sessions = match runner.list_sessions().await {
                // Most recent first (the engine already orders the store),
                // flattened to UI-facing rows at this boundary.
                Ok(sessions) => sessions
                    .iter()
                    .map(|summary| {
                        let choice = SessionChoice::new(
                            summary.id.clone(),
                            summary.opening_prompt.clone(),
                            summary.messages,
                        );
                        match &summary.workspace {
                            Some(origin) if *origin != here => {
                                choice.from_elsewhere(home_relative(origin.as_path()))
                            }
                            // Recorded here, or recorded before sessions carried
                            // a workspace at all.
                            Some(_) | None => choice,
                        }
                    })
                    .collect(),
                Err(error) => {
                    // A failed listing is not fatal: the picker opens empty, and
                    // the user can still Esc out. But it must be a spoken
                    // warning, not a silent empty list.
                    tracing::warn!(%error, "could not list sessions for /resume");
                    Vec::new()
                }
            };
            deliver(
                &control,
                crate::ui::contract::UiCommand::ResumePicker(sessions),
                "session listing",
            )
            .await;
        });
    }

    /// Spawn the `/permissions` listing. Same split as [`Self::spawn_session_listing`].
    fn spawn_grant_listing(&self) {
        let runner = Arc::clone(&self.runner);
        let control = self.control.clone();
        self.spawn("permissions_picker", async move {
            let grants = match runner.list_grants().await {
                Ok(grants) => grants.iter().map(grant_choice).collect(),
                Err(error) => {
                    // Not fatal — the picker opens with an empty list and Esc
                    // still works — but spoken, so an empty list is never
                    // silently mistaken for "no grants".
                    tracing::warn!(%error, "could not list grants for /permissions");
                    Vec::new()
                }
            };
            deliver(
                &control,
                crate::ui::contract::UiCommand::PermissionsPicker(grants),
                "grant listing",
            )
            .await;
        });
    }

    fn send_background_snapshot(&self, snapshot: BackgroundUiSnapshot) {
        match self
            .control
            .try_send(crate::ui::contract::UiCommand::BackgroundJobsSnapshot {
                session_id: self.session_id.clone(),
                snapshot,
                open: false,
            }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                tracing::debug!("background jobs snapshot channel full; dropping poll result");
            }
            Err(TrySendError::Closed(_)) => {
                tracing::debug!("background jobs snapshot channel closed; dropping poll result");
            }
        }
    }

    fn spawn_grant_revocation(&self, id: String) {
        let runner = Arc::clone(&self.runner);
        let control = self.control.clone();
        self.spawn("revoke_grant", async move {
            let parsed = match id.parse::<pluto_engine::history::GrantId>() {
                Ok(parsed) => parsed,
                Err(error) => {
                    tracing::warn!(%error, grant = %id, "not a revocable grant id");
                    return;
                }
            };
            match runner.revoke_grant(parsed).await {
                // The row is dropped only here, so a refused delete leaves the
                // grant visible rather than looking gone while the next session
                // still honors it.
                Ok(()) => {
                    deliver(
                        &control,
                        crate::ui::contract::UiCommand::GrantRevoked(id),
                        "grant revocation",
                    )
                    .await;
                }
                Err(error) => tracing::warn!(%error, grant = %id, "could not revoke the grant"),
            }
        });
    }

    /// Render `/diff` and hand the blocks back as `UiCommand::DiffScanned`.
    ///
    /// The diff is an async engine read (the change ledger plus filesystem
    /// holds) the reducer cannot perform, so it runs here and the blocks reach
    /// the model on the bridge's turn — the same split `/resume` uses.
    fn spawn_diff(&self, path: Option<String>) {
        let runner = Arc::clone(&self.runner);
        let control = self.control.clone();
        self.spawn("session_diff", async move {
            let outcomes = match runner.workspace_diff(path.as_deref()).await {
                Ok(outcomes) => outcomes,
                Err(error) => {
                    // An infrastructure failure (a poisoned ledger) leaves no
                    // changes to show; a typed error block is better, but the
                    // empty diff is never silent while the terminal is open.
                    tracing::warn!(%error, "could not render /diff");
                    Vec::new()
                }
            };
            deliver(
                &control,
                crate::ui::contract::UiCommand::DiffScanned(outcomes),
                "session diff",
            )
            .await;
        });
    }

    /// Spawn `/provider add`.
    ///
    /// Spawned rather than awaited for two reasons: effects take `&Screen` and
    /// may not write to the model, so the result must return as a `UiCommand`;
    /// and awaiting here would block the event loop for two network round
    /// trips, freezing input and rendering with it.
    fn spawn_provider_setup(
        &self,
        name: String,
        api_key: Option<pluto_engine::credentials::SecretString>,
    ) {
        let control = self.control.clone();
        self.spawn("provider_setup", async move {
            let outcome = crate::runtime::providers::add(
                crate::runtime::providers::ProviderSetup::for_name(&name, api_key),
            )
            .await
            .map(|outcome| describe_setup(&outcome))
            // `{error:#}` walks the chain: the useful sentence is usually the
            // innermost context, not the outermost.
            .map_err(|error| format!("{error:#}"));
            deliver(
                &control,
                crate::ui::contract::UiCommand::ProviderSetupFinished(outcome),
                "provider setup",
            )
            .await;
        });
    }

    pub(super) fn spawn_model_refresh(
        &self,
        service: RefreshService,
        scope: RefreshScope,
        reason: RefreshReason,
    ) {
        let control = self.control.clone();
        self.spawn("model_refresh", async move {
            let report = service.refresh(scope, reason).await;
            deliver(
                &control,
                crate::ui::contract::UiCommand::ModelCatalogRefreshed(report),
                "model catalog refresh",
            )
            .await;
        });
    }

    /// Spawn background work and hand the task to the session.
    ///
    /// Registered rather than detached: `/provider add` writes
    /// `~/.pluto/config.toml`, and a quit during it must not be reported as a
    /// clean shutdown with the write still in flight. Everything spawned here
    /// is joined or aborted at shutdown.
    fn spawn(
        &self,
        name: &'static str,
        work: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        self.tasks.register(name, tokio::spawn(work));
    }
}

fn subagent_action_error(error: SubagentError) -> String {
    match error {
        SubagentError::UnknownSubagent(_) => "Child is no longer available.".to_string(),
        SubagentError::SubagentFinished(_) => {
            "Child has finished. Press f to follow up.".to_string()
        }
        SubagentError::SubagentStopping(_) => "Child is stopping.".to_string(),
        SubagentError::MessageRejected { reason, .. } => match reason {
            pluto_engine::tools::subagent::MessageRejectionReason::QueueFull => {
                "Child message queue is full.".to_string()
            }
            pluto_engine::tools::subagent::MessageRejectionReason::PayloadTooLarge => {
                "Message is too long for the child.".to_string()
            }
            pluto_engine::tools::subagent::MessageRejectionReason::DuplicatePending => {
                "A message is already queued for the child.".to_string()
            }
            pluto_engine::tools::subagent::MessageRejectionReason::AdmissionClosed => {
                "Child is stopping.".to_string()
            }
            pluto_engine::tools::subagent::MessageRejectionReason::PersistenceFailed => {
                "Could not save the child message.".to_string()
            }
        },
        SubagentError::MessagePersistenceFailed(_) => {
            "Could not save the child message.".to_string()
        }
        other => format!("Subagent action failed: {other}"),
    }
}

/// Hand a result back to the reducer, or say so when the UI is already gone.
///
/// A dropped send is not an error — the user quit — but it is never silent:
/// the work may well have completed, and `/provider add` in particular may have
/// written a credential that nothing else would record.
async fn deliver(
    control: &tokio::sync::mpsc::Sender<crate::ui::contract::UiCommand>,
    command: crate::ui::contract::UiCommand,
    what: &str,
) {
    if control.send(command).await.is_err() {
        tracing::warn!(work = what, "background work finished after the UI closed");
    }
}

/// The host-side state effects write to, as distinct from the UI model the
/// reducer owns.
///
/// `renderer` is public to the runtime module because `run_app`'s own resize
/// and repaint arms drive it directly, between the effect batches that also
/// reach it.
pub(super) struct HostState {
    pub(super) renderer: ActiveRenderer,
    pub(super) active_theme: ThemeSelection,
    /// CLI-local machine state (MRU lists), written on the same effect that
    /// persists preferences. Not a persistence backend: `ui/` still names no store,
    /// and conversation persistence still goes through the runner alone.
    pub(super) cli_state: CliState,
    pub(super) approval_keys: ApprovalKeys,
}

impl HostState {
    pub(super) fn new(
        renderer: ActiveRenderer,
        active_theme: ThemeSelection,
        cli_state: CliState,
    ) -> Self {
        Self {
            renderer,
            active_theme,
            cli_state,
            approval_keys: ApprovalKeys::default(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum ExecutionOutcome {
    Continue,
    Quit,
    /// The interactive run should be rebuilt from this typed launch payload.
    LaunchSession(SessionLaunch),
}

/// One line for the transcript: what was added.
///
/// Deliberately mentions no restart. `apply_provider_reload` rebuilds the
/// registry in place, so the next thing the user sees is the model picker rather
/// than an instruction to quit and start over.
fn describe_setup(outcome: &crate::runtime::providers::SetupOutcome) -> String {
    let models = match outcome.synced_models {
        Some(count) => format!(", synced {count} models"),
        None => String::new(),
    };
    let note = outcome
        .discovery_note
        .as_deref()
        .map_or(String::new(), |note| {
            format!("; discovery unavailable ({note})")
        });
    format!("Added provider {}{models}{note}", outcome.name)
}

/// Persist one CLI-state selection at the moment it is made.
///
/// At the moment, not at the end of the session. Writing the file whole from
/// `host.cli_state` writes back a snapshot loaded at launch, and with it another
/// project's `last_agent_by_workspace` as it stood then. Best-effort, like every
/// other persistence in this file: a lost MRU entry must not fail the switch the
/// user asked for.
fn record_cli_state(
    what: &'static str,
    cli_state: &mut CliState,
    layout: &StateLayout,
    apply: impl FnOnce(&mut CliState, &Path) -> anyhow::Result<()>,
) {
    if let Err(error) = apply(cli_state, &layout.state()) {
        tracing::warn!(%error, what, "failed to persist CLI state");
    }
}

fn persist_ui_config(screen: &Screen, selection: &ThemeSelection, layout: &StateLayout) {
    let ThemeSelection::Bundled(theme_name) = selection else {
        return;
    };
    let config_path = layout.config();
    // `persist_ui_with_statusline_ordered` takes `&str`; a non-UTF-8 config
    // path cannot be written through it. Persistence is best-effort here (every
    // other failure in this function is warned and swallowed), so this is too.
    let Some(config_path) = config_path.to_str() else {
        tracing::warn!("config path is not valid UTF-8; skipping UI config persist");
        return;
    };
    let statusline = screen
        .statusline_state()
        .config()
        .labels()
        .collect::<Vec<_>>();
    let statusline_order = screen
        .statusline_state()
        .config()
        .order()
        .map(StatusLine::label)
        .collect::<Vec<_>>();
    if let Err(error) = CliConfig::persist_ui_with_statusline_ordered(
        config_path,
        (!screen.selection().agent().is_empty()).then_some(screen.selection().agent()),
        screen.statusline_state().layout().label(),
        theme_name,
        (!screen.selection().model().is_empty()).then_some(screen.selection().model()),
        screen.selection().reasoning_effort(),
        Some(StatusLinePreferences {
            visible: &statusline,
            order: &statusline_order,
        }),
    ) {
        tracing::warn!(%error, "failed to persist UI config");
    }
    if let Err(error) =
        CliConfig::persist_ui_activity_detail(config_path, screen.transcript().activity_detail())
    {
        tracing::warn!(%error, "failed to persist activity detail");
    }
}

/// Render one stored grant for the `/permissions` list.
///
/// The display boundary: `ui/` is handed finished text and never sees an
/// engine type, exactly as `SessionSummary` becomes a `SessionChoice` above.
/// Whether a grant is a prefix travels as a flag rather than as a "…" already
/// baked into the string, because the picker decides how to mark it.
fn grant_choice(stored: &pluto_engine::history::StoredGrant) -> GrantChoice {
    let (covers, prefix) = match stored.rule.key() {
        GrantKey::Argv(argv) => (argv.join(" "), true),
        GrantKey::Exact(command) => (command.clone(), false),
        // Unreachable: a rule cannot be built from an opaque key, and the
        // store refuses one. Rendered rather than skipped so a row that
        // somehow existed is visible and revocable instead of invisible and
        // permanent.
        GrantKey::Opaque => ("(not reusable)".to_string(), false),
    };
    let expires_in = match stored.rule.scope() {
        GrantScope::Workspace { expires_at } => expires_at
            .duration_since(SystemTime::now())
            .map(humanize)
            // Already expired but not yet pruned. Saying so beats a "0m" that
            // reads like a grant still doing something.
            .unwrap_or_else(|_| "expired".to_string()),
        // A session rule has no row, so this cannot come from the store.
        GrantScope::Session => "this session".to_string(),
    };
    // Only the reason that changes what the row means gets a label. Nearly
    // every grant exists because no sandbox runner is configured, so printing
    // that on each row would repeat one constant string down the list and
    // crowd out the expiry — while burying the rows where the model asked to
    // leave the sandbox, which are the ones worth spotting.
    let reason = match stored.rule.reason() {
        ApprovalReason::ExplicitHostRequest => {
            Some(ApprovalReason::ExplicitHostRequest.to_string())
        }
        ApprovalReason::SandboxUnavailable => None,
        // Network access is its own privilege level, and unlike the routine
        // sandbox case it is not what most grants are for — so it earns a
        // label on the row.
        ApprovalReason::ExternalNetworkRequest => {
            Some(ApprovalReason::ExternalNetworkRequest.to_string())
        }
        // The store lists no grant for these reasons, because they found none.
        reason @ (ApprovalReason::McpToolCall
        | ApprovalReason::ExternalFileRead
        | ApprovalReason::ExternalFileWrite) => Some(reason.to_string()),
    };
    GrantChoice::new(
        stored.id.to_string(),
        stored.rule.tool(),
        covers,
        prefix,
        reason,
        expires_in,
    )
}

/// Coarse remaining-time text: hours and minutes, or minutes alone under an
/// hour. Seconds would be false precision on an eight-hour grant.
fn humanize(left: std::time::Duration) -> String {
    let minutes = left.as_secs() / 60;
    match (minutes / 60, minutes % 60) {
        (0, minutes) => format!("{minutes}m"),
        (hours, minutes) => format!("{hours}h {minutes:02}m"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pluto_engine::agent::{Agent, AgentEvent, AgentSpec, PromptTurnBudget, ToolFilter};
    use pluto_engine::history::History;
    use pluto_engine::registry::Registry;
    use pluto_engine::tools::ExecutionContext;
    use tokio::sync::mpsc;

    async fn runner_with_events() -> (Arc<AgentRunner>, mpsc::Receiver<AgentEvent>) {
        let store = Arc::new(History::in_memory().await.expect("in-memory history"));
        let (event_tx, event_rx) = mpsc::channel(16);
        let (input_tx, _input_rx) = mpsc::channel(16);
        (
            Arc::new(AgentRunner::new(
                store,
                Registry::new(),
                Registry::new(),
                ExecutionContext::with_test_policy(std::env::current_dir().expect("cwd")),
                event_tx,
                input_tx,
                Arc::new(AgentSpec {
                    name: "build".to_string(),
                    provider: String::new(),
                    system_prompt: "test".to_string(),
                    tools: ToolFilter::All,
                    budget: PromptTurnBudget::default(),
                    max_history_bytes: None,
                }) as Arc<dyn Agent>,
            )),
            event_rx,
        )
    }

    async fn runner() -> Arc<AgentRunner> {
        runner_with_events().await.0
    }

    /// Every effect that spawns must hand its task to the session rather than
    /// detaching it.
    ///
    /// The session side of this contract is covered by
    /// `session::tests::a_registered_task_is_collected_before_shutdown_joins`,
    /// which proves a registered task reaches the join/abort pass. This covers
    /// the other half: that these effects register at all.
    ///
    /// All four spawners are driven, not one, so a future spawner that calls
    /// `tokio::spawn` directly instead of going through `spawn` is caught here
    /// rather than at the next shutdown bug.
    #[tokio::test]
    async fn every_spawning_effect_hands_its_task_to_the_session() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let (task_tx, mut task_rx) = mpsc::unbounded_channel();
        let (control_tx, _control_rx) = mpsc::channel(16);
        let deps = EffectDeps::new(EffectParts {
            runner: runner().await,
            subagents: None,
            mcp: Default::default(),
            session_id: "s-1".to_string(),
            catalog: ThemeCatalog::load(workspace.path()),
            workspace: workspace.path().to_path_buf(),
            control: control_tx,
            tasks: TaskRegistrar::for_test(task_tx),
            refresh: None,
            layout: StateLayout::at(workspace.path()),
        });

        deps.spawn_session_listing();
        deps.spawn_grant_listing();
        deps.spawn_grant_revocation("grant-1".to_string());
        deps.spawn_provider_setup("openrouter".to_string(), None);

        let mut registered = Vec::new();
        while let Ok((name, _handle)) = task_rx.try_recv() {
            registered.push(name);
        }
        registered.sort_unstable();
        assert_eq!(
            registered,
            [
                "permissions_picker",
                "provider_setup",
                "resume_picker",
                "revoke_grant"
            ],
            "a spawning effect detached its task instead of registering it"
        );
    }

    #[tokio::test]
    async fn set_compaction_keeps_live_mode_and_emits_progress_when_persistence_fails() {
        let root = tempfile::tempdir().expect("tempdir");
        let config_path = root.path().join("config.toml");
        std::fs::create_dir(&config_path).expect("directory at config path");
        let (runner, mut event_rx) = runner_with_events().await;
        let (control_tx, _control_rx) = mpsc::channel(1);
        let deps = EffectDeps::new(EffectParts {
            runner: Arc::clone(&runner),
            subagents: None,
            mcp: Default::default(),
            session_id: "s-1".to_string(),
            catalog: ThemeCatalog::load(root.path()),
            workspace: root.path().to_path_buf(),
            control: control_tx,
            tasks: TaskRegistrar::for_test(mpsc::unbounded_channel().0),
            refresh: None,
            layout: StateLayout::at(root.path()),
        });
        let renderer = crate::runtime::renderer::ActiveRenderer::new(
            pluto_tui::theme::Theme::dark(),
            80,
            24,
            pluto_tui::geometry::Position::new(0, 0),
            Some(10_000),
        );
        let mut host = HostState::new(
            renderer,
            ThemeSelection::Bundled("kanagawa-wave".to_string()),
            CliState::default(),
        );
        let state = crate::ui::state::UiState::new(crate::ui::command::test_registry());

        let result = deps
            .execute(
                UiEffect::SetCompaction(pluto_engine::config::CompactionMode::Trim),
                &mut host,
                PromptDispatch::SubmitToRunner,
                state.screen(),
            )
            .await
            .expect("config failure is nonfatal");

        assert_eq!(result, ExecutionOutcome::Continue);
        assert_eq!(
            runner.compaction_mode(),
            pluto_engine::config::CompactionMode::Trim
        );
        let Some(AgentEvent::Progress(message)) = event_rx.recv().await else {
            panic!("failed persistence must emit a nonterminal progress event");
        };
        assert!(message.contains("Compaction mode changed for this run"));
        assert!(message.contains(&config_path.display().to_string()));
    }
}
