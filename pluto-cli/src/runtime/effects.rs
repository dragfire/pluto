use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use pluto_engine::agent::AgentRunner;
use pluto_engine::history::WorkspaceKey;
use pluto_engine::tools::ApprovalPolicy;

use super::home_relative;
use super::renderer::ActiveRenderer;
use super::session::TaskRegistrar;
use crate::config::{CliConfig, StatusLinePreferences};
use crate::paths::{config_path, state_path};
use crate::state::CliState;
use crate::theme::ThemeSelection;
use crate::ui::contract::SessionLaunch;
use crate::ui::contract::{PromptDispatch, UiEffect};
use crate::ui::model::Screen;
use crate::ui::model::StatusLine;
use crate::ui::permissions_picker::GrantChoice;
use crate::ui::session_picker::SessionChoice;
use std::time::SystemTime;
use pluto_engine::tools::{ApprovalReason, GrantKey, GrantScope};
use pluto_tui::theme::ThemeCatalog;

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
    session_id: String,
    catalog: ThemeCatalog,
    workspace: PathBuf,
    /// Where an effect sends work whose result must reach the reducer. Only
    /// the provider flow uses it today; it is the same route the driver takes.
    control: tokio::sync::mpsc::Sender<crate::control::UiCommand>,
    /// Where an effect hands a task it spawned, so the session owns it and
    /// shutdown can account for it.
    tasks: TaskRegistrar,
}

impl EffectDeps {
    /// The theme catalog these dependencies own.
    ///
    /// Rebuilding the command registry after a provider reload needs the same
    /// catalog `builtin_registry` was first built from; borrowing it here
    /// keeps one owner rather than a second copy that could drift.
    pub(super) fn theme_catalog(&self) -> &ThemeCatalog {
        &self.catalog
    }

    pub(super) fn new(
        runner: Arc<AgentRunner>,
        session_id: impl Into<String>,
        catalog: ThemeCatalog,
        workspace: impl Into<PathBuf>,
        control: tokio::sync::mpsc::Sender<crate::control::UiCommand>,
        tasks: TaskRegistrar,
    ) -> Self {
        Self {
            runner,
            session_id: session_id.into(),
            catalog,
            workspace: workspace.into(),
            control,
            tasks,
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
                request_id,
                decision,
            } => {
                self.runner.resolve_approval(request_id, decision).await?;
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
                    host.cli_state.touch_model(&id);
                }
                // The engine validates and swaps first, then announces the
                // result on the same event channel the reducer consumes. The
                // UI therefore cannot expose or persist a rejected request.
                self.runner
                    .request_model_switch_with_options(&id, reasoning_effort)
                    .await?;
                ExecutionOutcome::Continue
            }
            UiEffect::RequestAgentSwitch { name, persist } => {
                // Same shape as the model switch: ask, and let the engine's
                // acknowledgement decide what the screen commits. The MRU is
                // recorded here rather than on acceptance because it records
                // what the user asked for, which is true either way.
                if persist {
                    host.cli_state.touch_agent(&name, &self.workspace);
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
                let path = config_path()?;
                CliConfig::persist_compaction(&path, mode)?;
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
                // The session listing is an async store read the reducer cannot
                // perform, so it is spawned and the rows are returned as a
                // `UiCommand::ResumePicker` — the same handoff the provider
                // flow uses, so effects keep taking `&Screen` while the model
                // gains the list on the bridge's turn. Listing goes through the
                // runner, not a store, so the executor's "talk to the engine
                // only via the AgentRunner" rule holds.
                let runner = Arc::clone(&self.runner);
                let control = self.control.clone();
                // The store is global to the machine, so the picker can list
                // sessions from other checkouts. They stay listed — resuming
                // across workspaces is allowed and reported, not blocked — but
                // the comparison happens here, where the process workspace and
                // the engine's `WorkspaceKey` are both in scope.
                let here = WorkspaceKey::new(&self.workspace);
                let task = tokio::spawn(async move {
                    let sessions = match runner.list_sessions().await {
                        // Most recent first (the engine already orders the
                        // store), flattened to UI-facing rows at this boundary.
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
                                    // Recorded here, or recorded before sessions
                                    // carried a workspace at all.
                                    Some(_) | None => choice,
                                }
                            })
                            .collect(),
                        Err(error) => {
                            // A failed listing is not fatal: the picker opens
                            // empty, and the user can still Esc out. But it must
                            // be a spoken warning, not a silent empty list.
                            tracing::warn!(%error, "could not list sessions for /resume");
                            Vec::new()
                        }
                    };
                    if control
                        .send(crate::control::UiCommand::ResumePicker(sessions))
                        .await
                        .is_err()
                    {
                        tracing::warn!("session listing finished after the UI closed");
                    }
                });
                // Registered so a quit during the listing is joined or aborted,
                // never detached.
                self.tasks.register("resume_picker", task);
                ExecutionOutcome::Continue
            }
            UiEffect::ResumeSession { id } => {
                ExecutionOutcome::LaunchSession(SessionLaunch::Resume { session_id: id })
            }
            UiEffect::OpenPermissionsPicker => {
                // Same split as `OpenResumePicker`: an async store read the
                // reducer cannot perform, spawned here and returned as a
                // command, so effects keep taking `&Screen`.
                let runner = Arc::clone(&self.runner);
                let control = self.control.clone();
                let task = tokio::spawn(async move {
                    let grants = match runner.list_grants().await {
                        Ok(grants) => grants.iter().map(grant_choice).collect(),
                        Err(error) => {
                            // Not fatal — the picker opens with an empty list
                            // and Esc still works — but spoken, so an empty
                            // list is never silently mistaken for "no grants".
                            tracing::warn!(%error, "could not list grants for /permissions");
                            Vec::new()
                        }
                    };
                    if control
                        .send(crate::control::UiCommand::PermissionsPicker(grants))
                        .await
                        .is_err()
                    {
                        tracing::warn!("grant listing finished after the UI closed");
                    }
                });
                self.tasks.register("permissions_picker", task);
                ExecutionOutcome::Continue
            }
            UiEffect::RevokeGrant { id } => {
                let runner = Arc::clone(&self.runner);
                let control = self.control.clone();
                let task = tokio::spawn(async move {
                    let parsed = match id.parse::<pluto_engine::history::GrantId>() {
                        Ok(parsed) => parsed,
                        Err(error) => {
                            tracing::warn!(%error, grant = %id, "not a revocable grant id");
                            return;
                        }
                    };
                    match runner.revoke_grant(parsed).await {
                        // The row is dropped only here, so a refused delete
                        // leaves the grant visible rather than looking gone
                        // while the next session still honors it.
                        Ok(()) => {
                            if control
                                .send(crate::control::UiCommand::GrantRevoked(id))
                                .await
                                .is_err()
                            {
                                tracing::warn!("grant revocation finished after the UI closed");
                            }
                        }
                        Err(error) => {
                            tracing::warn!(%error, grant = %id, "could not revoke the grant")
                        }
                    }
                });
                self.tasks.register("revoke_grant", task);
                ExecutionOutcome::Continue
            }
            UiEffect::PlanHandoff { .. } => {
                tracing::warn!("plan handoff effect reached runtime without reducer resolution");
                ExecutionOutcome::Continue
            }
            UiEffect::LaunchSession(launch) => ExecutionOutcome::LaunchSession(launch),
            UiEffect::PersistPreferences => {
                persist_ui_config(screen, &host.active_theme, &host.cli_state);
                ExecutionOutcome::Continue
            }
            UiEffect::AddProvider { name, api_key } => {
                // Spawned, and the result returns as a `UiCommand` the reducer
                // handles. Effects take `&Screen` and may not write to the
                // model — the engine's model-switch acknowledgement takes the
                // same route for the same reason. Awaiting here would also
                // block the whole event loop for the length of two network
                // round trips, freezing input and rendering with it.
                let control = self.control.clone();
                let task = tokio::spawn(async move {
                    let outcome = crate::runtime::providers::add(
                        crate::runtime::providers::ProviderSetup::for_name(&name, api_key),
                    )
                    .await
                    .map(|outcome| describe_setup(&outcome))
                    // `{error:#}` walks the chain: the useful sentence is
                    // usually the innermost context, not the outermost.
                    .map_err(|error| format!("{error:#}"));
                    if control
                        .send(crate::control::UiCommand::ProviderSetupFinished(outcome))
                        .await
                        .is_err()
                    {
                        // The UI is gone, so there is nowhere to report to —
                        // but the provider may well have been written, and a
                        // silent drop would leave no record of that at all.
                        tracing::warn!("provider setup finished after the UI closed");
                    }
                });
                // Handed to the session rather than detached: this writes
                // `~/.pluto/config.toml`, and a quit during it used to be
                // reported as a clean shutdown with the write still in flight.
                self.tasks.register("provider_setup", task);
                ExecutionOutcome::Continue
            }
            UiEffect::Quit => ExecutionOutcome::Quit,
        };
        Ok(outcome)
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

/// Write the current screen mode/layout and bundled theme back to the global
/// config, `~/.pluto/config.toml`.
/// One line for the transcript: what was added.
///
/// No restart is mentioned any more. The registry used to be built once at
/// launch, which made the provider the user had just configured unusable until
/// they quit; `apply_provider_reload` rebuilds it in place, so the next line
/// the user sees is the model picker rather than an instruction to start over.
fn describe_setup(outcome: &crate::runtime::providers::SetupOutcome) -> String {
    let models = match outcome.synced_models {
        Some(count) => format!(", synced {count} models"),
        None => String::new(),
    };
    format!("Added provider {}{models}", outcome.name)
}

fn persist_ui_config(screen: &Screen, selection: &ThemeSelection, cli_state: &CliState) {
    if let Ok(path) = state_path()
        && let Err(error) = cli_state.store(&path)
    {
        tracing::warn!(%error, "failed to persist CLI state");
    }
    let ThemeSelection::Bundled(theme_name) = selection else {
        return;
    };
    let Ok(config_path) = config_path() else {
        return;
    };
    // `persist_ui_with_statusline_ordered` takes `&str`; a non-UTF-8 config
    // path cannot be written through it. Persistence is best-effort here (every
    // other failure in this function is warned and swallowed), so this is too.
    let Some(config_path) = config_path.to_str() else {
        tracing::warn!("config path is not valid UTF-8; skipping UI config persist");
        return;
    };
    let statusline = screen.statusline.labels().collect::<Vec<_>>();
    let statusline_order = screen
        .statusline
        .order()
        .map(StatusLine::label)
        .collect::<Vec<_>>();
    if let Err(error) = CliConfig::persist_ui_with_statusline_ordered(
        config_path,
        (!screen.agent.is_empty()).then_some(screen.agent.as_str()),
        screen.layout.label(),
        theme_name,
        (!screen.model.is_empty()).then_some(screen.model.as_str()),
        screen.reasoning_effort(),
        Some(StatusLinePreferences {
            visible: &statusline,
            order: &statusline_order,
        }),
    ) {
        tracing::warn!(%error, "failed to persist UI config");
    }
    if let Err(error) = CliConfig::persist_ui_activity_detail(config_path, screen.activity_detail) {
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
