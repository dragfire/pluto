use pluto_tui::input::translate_key;
use std::io::{IsTerminal, Write};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use futures::StreamExt;
use pluto_engine::agent::{AgentEvent, AgentRunner, SubagentRuntimeHandle};
use pluto_engine::config::ModelDescriptor;
use pluto_engine::history::{
    History, HistoryEntry, IdentifiedHistoryEntry, SessionSummary, SubagentRecord,
};
use pluto_engine::identity::SubagentId;
use pluto_engine::tools::MutationDrain;
use pluto_engine::tools::subagent::{ChildCleanupOutcome, CleanupIncompleteReason};
use tokio::sync::{mpsc, watch};

use super::effects::{EffectDeps, EffectParts, ExecutionOutcome, HostState};
use super::end_signals::EndSignals;
use super::renderer::{ActiveRenderer, FrameRequest};
use super::session::RuntimeSession;
use crate::config::CliConfig;
use crate::mock;
use crate::theme::ThemeSelection;
use crate::ui::agent_picker::AgentChoice;
use crate::ui::command::builtin_registry_with_providers;
use crate::ui::contract::{
    PlutoEvent, PromptDispatch, Reducer, SessionLaunch, TICK_INTERVAL, UiCommand, UiEffect, UiEvent,
};
use crate::ui::experiments::ExperimentNotice;
use crate::ui::provider_setup::ProviderOption;
use crate::ui::screen::statusline::UiLayout;
use crate::ui::state::{ConfigDefaults, UiState};
use crate::ui::transcript::ActivityDetail;
use pluto_tui::geometry::{Position, Size};
use pluto_tui::render::ReflowOutcome;
use pluto_tui::theme::{Theme, ThemeCatalog};

/// Dependencies for the interactive UI loop.
pub(super) struct RunAppArgs<'a> {
    /// Shut down once the event loop has ended. The caller has to do it if
    /// [`run_app`] returns an error.
    pub(super) runtime_session: &'a mut RuntimeSession,
    /// One of these quits like the user does.
    pub(super) end_signals: &'a EndSignals,
    pub(super) session_id: &'a str,
    pub(super) db: &'a Arc<History>,
    pub(super) cli_config: &'a CliConfig,
    pub(super) initial_theme: Theme,
    pub(super) initial_selection: ThemeSelection,
    pub(super) catalog: ThemeCatalog,
    pub(super) mock_mode: Option<mock::MockMode>,
    /// Entries of a resumed session, replayed into the transcript. Empty for a
    /// fresh session.
    pub(super) resumed: Vec<HistoryEntry>,
    /// Durable row ids needed to attach restored children to their exact root
    /// delegate-call occurrence.
    pub(super) resumed_identified: Vec<IdentifiedHistoryEntry>,
    /// Valid child records captured from the same resumed root session.
    pub(super) resumed_subagents: Vec<SubagentRecord>,
    /// Context window the status meter counts against, in tokens.
    pub(super) context_limit: u32,
    /// The active model id, shown in the status line and persisted on switch.
    pub(super) model: String,
    /// The configured model catalog (`[models]`), used to build `/model`.
    pub(super) models: std::collections::BTreeMap<String, ModelDescriptor>,
    pub(super) configured_provider_names: Vec<String>,
    pub(super) refresh_service: Option<pluto_engine::models::RefreshService>,
    pub(super) reasoning_effort: Option<pluto_engine::config::ReasoningEffort>,
    /// Whether host approval is being resolved automatically for this run.
    pub(super) auto_approve: bool,
    /// The agent this run starts on, shown in the status line.
    pub(super) agent: String,
    /// Every agent the catalog offers, in cycle order, used to build `/agent`
    /// and the picker.
    pub(super) agents: Vec<AgentChoice>,
    /// Built-in providers the `/provider add` overlay can configure.
    pub(super) providers: Vec<ProviderOption>,
    /// What this run has to talk to. Anything but `Ready` starts onboarding
    /// instead of an agent loop whose first act is to fail validation.
    pub(super) provider_state: super::onboarding::ProviderState,
    pub(super) capability_report: pluto_engine::access::CapabilityReport,
    /// Rebuilds the provider registry when `/provider add` configures one
    /// mid-session, so the session becomes usable without a restart.
    pub(super) reloader: super::reload::ProviderReloader,
    /// CLI-local machine state (MRU lists). Owned by the effect executor, not
    /// by `ui/`.
    pub(super) cli_state: crate::state::CliState,
    /// Workspace root, the key `CliState` records the last agent against.
    pub(super) workspace: std::path::PathBuf,
    /// Whether this is the first session in this process and automatic model
    /// refresh is enabled. The service is cloned into the effect executor so
    /// the startup request follows the same reporting and cancellation path as
    /// picker and command refreshes.
    pub(super) startup_refresh: bool,
    /// A fresh-session handoff's first user prompt. Resume never supplies one.
    pub(super) initial_prompt: Option<crate::ui::contract::PlanArtifact>,
    /// Resolved once by bootstrap and copied into the fresh screen.
    /// Unknown labels are shown once below the session header, in addition to
    /// the bootstrap log warning that is useful outside the interactive TUI.
    pub(super) experiment_notices: &'a [ExperimentNotice],
    /// The startup theme that did not load, if one did not. Shown for every
    /// session in a `/resume` chain: the substitution is still in force, and a
    /// notice only the first session saw would leave the rest unexplained.
    pub(super) theme_fallback: Option<&'a crate::theme::ThemeFallback>,
    /// The state root bootstrap resolved.
    pub(super) layout: crate::paths::StateLayout,
    /// Draw the session header with ASCII lettering.
    pub(super) ascii_glyphs: bool,
}

#[derive(Debug)]
pub(crate) enum UiMessage {
    Agent(AgentEvent),
    Command(UiCommand),
    Tick,
}

const RESIZE_PREVIEW_INTERVAL: Duration = Duration::from_millis(16);
const RESIZE_FOLLOWUP_DELAY: Duration = Duration::from_millis(75);

const OVERSIZED_SELECTION_HINT: &str = "Run /model to choose a model with a larger context window, or /agent to choose a smaller agent.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopTimer {
    None,
    Preview,
    Reflow,
    FollowupRecheck,
}

pub(super) async fn run_app(args: RunAppArgs<'_>) -> Result<Option<SessionLaunch>> {
    let RunAppArgs {
        runtime_session,
        end_signals,
        session_id,
        db,
        cli_config,
        initial_theme,
        initial_selection,
        catalog,
        mock_mode,
        resumed,
        resumed_identified,
        resumed_subagents,
        context_limit,
        model,
        models,
        configured_provider_names,
        refresh_service,
        agent,
        agents,
        providers,
        provider_state,
        capability_report,
        reloader,
        cli_state,
        workspace,
        reasoning_effort,
        auto_approve,
        startup_refresh,
        initial_prompt,
        experiment_notices,
        theme_fallback,
        layout,
        ascii_glyphs,
    } = args;
    let mut configured_provider_names = configured_provider_names;
    let runner = Arc::clone(runtime_session.runner());
    let subagent_runtime = runtime_session.subagents().cloned();
    let event_rx = runtime_session.take_event_rx()?;

    let mut state = UiState::new(Arc::new(
        crate::ui::command::builtin_registry_with_providers(
            &catalog,
            &models,
            &agents,
            &configured_provider_names,
        )
        .map_err(|error| anyhow::anyhow!(error))?,
    ));
    state.apply_config(ConfigDefaults {
        layout: UiLayout::from_label(&cli_config.ui.layout),
        statusline: cli_config.ui.statusline.as_deref(),
        statusline_order: cli_config.ui.statusline_order.as_deref(),
        activity_detail: Some(
            ActivityDetail::from_label(&cli_config.ui.activity_detail).unwrap_or_default(),
        ),
    });
    // Tool-call rows drop this prefix; every path in the session shares it.
    state.set_workspace_root(workspace.clone());
    state.set_agent(agent);
    // Cloned rather than moved: rebuilding the command registry after a
    // provider reload needs the same agent list `builtin_registry` was first
    // built from, and re-deriving it from the catalog is how the two would
    // come to disagree.
    let agent_choices = agents.clone();
    state.set_agent_catalog(agents);
    state.set_provider_catalog(providers);
    state.set_model(model);
    state.set_model_catalog(&models);
    state.mark_model_listing(&models);
    state.set_model_provider_names(configured_provider_names.clone());
    // Decided once for the whole session and applied to every trigger: the
    // flag below gates `/model` opening, Ctrl+R and `/model refresh`, and the
    // same value gates the startup sweep further down.
    let live_discovery = live_model_discovery(mock_mode.as_ref());
    state.set_model_refresh_enabled(live_discovery);
    state.set_reasoning_effort(reasoning_effort);
    state.set_auto_approve(auto_approve);
    state.set_context_limit(context_limit);
    state.set_ascii_glyphs(ascii_glyphs);
    state.start_session(session_id);
    if let Some(fallback) = theme_fallback {
        state.note_session(&fallback.notice());
    }
    for problem in experiment_notices {
        state.note_session(&problem.notice());
    }
    for notice in provider_state.notices(&layout.config()) {
        state.note_session(&notice);
    }
    for line in capability_report.warning_lines() {
        state.note_session(&line);
    }
    if capability_report.request_budget.is_some() {
        state.note_session(OVERSIZED_SELECTION_HINT);
    }
    if let Some(notice) = sandbox_notice(
        auto_approve,
        runner.execution_context().policy().sandbox().is_available(),
    ) {
        state.note_session(notice);
    }
    // The notices above explain what happened; these stop a prompt being
    // accepted and put the remedy on screen — the form when there is no
    // provider, the picker when there is no model.
    if provider_state.needs_model() {
        state.begin_model_selection();
    } else if !provider_state.is_ready() {
        state.begin_provider_onboarding();
    }
    if !resumed_identified.is_empty() {
        state.restore_identified_transcript(
            &resumed_identified,
            super::bootstrap::RESUMED_BLOCKS_SHOWN,
        );
    } else if !resumed.is_empty() {
        state.restore_transcript(&resumed, super::bootstrap::RESUMED_BLOCKS_SHOWN);
    }
    state.restore_subagents(resumed_subagents);
    refresh_subagent_occupancy(&mut state, subagent_runtime.as_ref());
    crossterm::terminal::enable_raw_mode()?;
    let mut input_modes = InputModeGuard::entered();
    // Bracketed paste keeps a paste as one payload. Without it, crossterm's
    // raw-mode parser turns each pasted LF into Ctrl-J; the ordinary key path
    // then renders that control character as `j` and repaints once per byte.
    if let Err(error) = enable_bracketed_paste() {
        if let Err(restore) = input_modes.restore_raw_mode() {
            tracing::warn!(%restore, "could not leave raw mode after enabling bracketed paste failed");
        }
        return Err(error).context("failed to enable bracketed paste");
    }
    input_modes.paste_enabled();
    let (initial_width, initial_height) = crossterm::terminal::size().unwrap_or((80, 24));
    // Cursor position queries consume a terminal response. Perform this before
    // EventStream exists so the event reader cannot race that response.
    let (initial_cursor_col, initial_cursor_row) = crossterm::cursor::position().unwrap_or((0, 0));
    let mut terminal_events = crossterm::event::EventStream::new();
    reduce_without_effects(
        &mut state,
        UiEvent::Resize {
            width: initial_width,
            height: initial_height,
        },
    );
    let (width, height) = state.size();
    let mut host = HostState::new(
        ActiveRenderer::new(
            initial_theme,
            width,
            height,
            Position::new(initial_cursor_col, initial_cursor_row),
            cli_config.ui.resize_reflow_row_limit(),
        ),
        initial_selection,
        cli_state,
    );
    let report_status = std::io::stdout().is_terminal();
    if report_status {
        host.renderer.report_status(&state);
    }
    if let Err(error) = host
        .renderer
        .render(&mut state, width, height, FrameRequest::Update)
    {
        // Best-effort: `error` is what the caller needs, but a terminal left
        // in raw mode outlives this process, so a failure to restore it is
        // worth a line of its own rather than silence.
        if let Err(restore) = input_modes.restore_bracketed_paste() {
            tracing::warn!(%restore, "could not disable bracketed paste after a render failure");
        }
        if let Err(restore) = input_modes.restore_raw_mode() {
            tracing::warn!(%restore, "could not leave raw mode after a render failure");
        }
        return Err(error);
    }

    let mocked = mock_mode.is_some();
    let (ui_tx, mut ui_rx) = mpsc::channel::<UiMessage>(128);
    let (control_tx, control_rx) = mpsc::channel::<UiCommand>(16);
    let deps = EffectDeps::new(EffectParts {
        runner: Arc::clone(&runner),
        subagents: subagent_runtime.clone(),
        mcp: Arc::clone(runtime_session.mcp()),
        session_id: session_id.to_string(),
        catalog,
        workspace,
        control: control_tx.clone(),
        tasks: runtime_session.task_registrar(),
        refresh: refresh_service,
        layout,
    });
    if startup_refresh && live_discovery {
        state.begin_model_refresh();
        if let Some(service) = deps.refresh_service() {
            deps.spawn_model_refresh(
                service,
                pluto_engine::models::RefreshScope::All,
                pluto_engine::models::RefreshReason::Startup,
            );
        }
    }
    let cancel_signal = runtime_session.cancel_signal();
    // No agent loop while unconfigured. `run_loop` validates the agent's
    // provider before receiving anything, so starting it here would emit
    // `unknown provider` into a transcript whose next line already explains
    // that no provider has been chosen yet. Nothing sends on the input channel
    // either: the reducer refuses prompts in this state.
    //
    // The receiver is held rather than dropped: a provider configured through
    // the form reloads the registry and starts the loop then, on the same
    // channel the runner has been holding the sender for since it was built.
    let mut deferred_input_rx = Some(runtime_session.take_input_rx()?);
    ensure_agent_loop(AgentLoopStart {
        state: &state,
        runner: &runner,
        session: runtime_session,
        deferred_input_rx: &mut deferred_input_rx,
        control: &control_tx,
        session_id,
        mock_mode: mock_mode.clone(),
    });
    let bridge_task =
        spawn_message_bridge(event_rx, control_rx, ui_tx.clone(), cancel_signal.clone());
    runtime_session.own_task("event_bridge", bridge_task);
    let tick_task = spawn_tick_source(ui_tx.clone(), cancel_signal);
    runtime_session.own_task("tick_source", tick_task);
    if let Some(prompt) = initial_prompt {
        let text = prompt.markdown().to_string();
        let effects = state.reduce(UiEvent::App(PlutoEvent::Command(UiCommand::Prompt {
            text,
            dispatch: PromptDispatch::SubmitToRunner,
        })));
        execute_effects(
            effects,
            PromptDispatch::SubmitToRunner,
            &state,
            &deps,
            &mut host,
        )
        .await?;
    }
    drop(ui_tx);

    // Set when a `/resume` selection winds this run down so `run_app` (and,
    // through it, the bootstrap) restarts on the chosen session. Declared
    // outside the loop body because the loop's last act reads it back.
    let mut resume_next: Option<SessionLaunch> = None;

    let result = async {
        let mut resize_frames = tokio::time::interval_at(
            tokio::time::Instant::now() + RESIZE_PREVIEW_INTERVAL,
            RESIZE_PREVIEW_INTERVAL,
        );
        resize_frames.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut followup_recheck_at = None;
        let mut pending_model_refresh: Option<pluto_engine::models::RefreshReport> = None;

        loop {
            // This boundary also runs after branches that defer or omit a frame.
            if report_status {
                host.renderer.report_status(&state);
            }
            let resize_deadline = host
                .renderer
                .resize_deadline()
                .map(tokio::time::Instant::from_std);
            let was_busy = state.screen().turn().is_busy();
            let (mut needs_draw, outcome, timer) = tokio::select! {
                Some(Ok(event)) = terminal_events.next() => {
                    let (needs_draw, outcome) =
                        handle_terminal_event(event, &mut state, &deps, &mut host).await?;
                    (needs_draw, outcome, LoopTimer::None)
                }
                Some(message) = ui_rx.recv() => {
                    // Noted before the message is consumed: the reducer closes
                    // the overlay and cements the summary, and the registry is
                    // rebuilt immediately afterwards so the provider the user
                    // just configured is usable in this session.
                    let provider_added = matches!(
                        &message,
                        UiMessage::Command(UiCommand::ProviderSetupFinished(Ok(_)))
                    );
                    // The engine only accepts a switch it could resolve to a
                    // registered provider, so this is the moment a session
                    // held open for want of a selection becomes answerable.
                    let model_selected = matches!(
                        &message,
                        UiMessage::Agent(AgentEvent::ModelSwitchAccepted { .. })
                    );
                    let model_refresh = match &message {
                        UiMessage::Command(UiCommand::ModelCatalogRefreshed(report)) => {
                            report.outcomes.iter().any(|outcome| matches!(
                                outcome.status, pluto_engine::models::ProviderRefreshStatus::Updated(_)
                            )).then(|| report.clone())
                        }
                        UiMessage::Agent(_) | UiMessage::Command(_) | UiMessage::Tick => None,
                    };
                    let (mut needs_draw, outcome) =
                        handle_ui_message(message, &mut state, &deps, &mut host).await?;
                    if let Some(report) = model_refresh {
                        if state.screen().turn().is_busy() {
                            pending_model_refresh = Some(report);
                            state.note_session("Refresh complete; applying after this turn");
                        } else {
                            apply_model_refresh(ModelRefreshArgs {
                                report,
                                reloader: &reloader,
                                runner: &runner,
                                state: &mut state,
                                theme_catalog: deps.theme_catalog(),
                                agents: &agent_choices,
                                configured_provider_names: &configured_provider_names,
                                refresh_service: deps.refresh_service(),
                            })
                            .await;
                        }
                        needs_draw = true;
                    }
                    if model_selected {
                        ensure_agent_loop(AgentLoopStart {
                            state: &state,
                            runner: &runner,
                            session: runtime_session,
                            deferred_input_rx: &mut deferred_input_rx,
                            control: &control_tx,
                            session_id,
                            mock_mode: mock_mode.clone(),
                        });
                    }
                    if provider_added {
                        match deps.reconfigure_refresh().await {
                            Ok(Some(names)) => {
                                configured_provider_names = names;
                                state.set_model_provider_names(configured_provider_names.clone());
                            }
                            Ok(None) => {}
                            Err(error) => state.note_session(&format!(
                                "Could not update model refresh providers: {error:#}"
                            )),
                        }
                        apply_provider_reload(ProviderReloadArgs {
                            reloader: &reloader,
                            runner: &runner,
                            state: &mut state,
                            theme_catalog: deps.theme_catalog(),
                            agents: &agent_choices,
                            session: runtime_session,
                            deferred_input_rx: &mut deferred_input_rx,
                            control: &control_tx,
                            session_id,
                            mock_mode: mock_mode.clone(),
                            configured_provider_names: &configured_provider_names,
                        }).await;
                        needs_draw = true;
                    }
                    (needs_draw, outcome, LoopTimer::None)
                }
                _ = resize_frames.tick(), if host.renderer.resize_pending() => {
                    (false, ExecutionOutcome::Continue, LoopTimer::Preview)
                }
                _ = async {
                    match resize_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    (false, ExecutionOutcome::Continue, LoopTimer::Reflow)
                }
                _ = async {
                    match followup_recheck_at {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    (false, ExecutionOutcome::Continue, LoopTimer::FollowupRecheck)
                }
                _ = end_signals.received() => {
                    (false, ExecutionOutcome::Quit, LoopTimer::None)
                }
                else => break,
            };

            match &outcome {
                ExecutionOutcome::Continue => {}
                ExecutionOutcome::Quit => {
                    render_final_frame(&mut state, &mut host);
                    break;
                }
                // A resumed session needs the whole interactive run rebuilt
                // on its id, so this loop no longer has anything to do
                // except wind down and hand the id up to the bootstrap.
                ExecutionOutcome::LaunchSession(launch) => {
                    resume_next = Some(launch.clone());
                    break;
                }
            }

            if !state.screen().turn().is_busy()
                && let Some(report) = pending_model_refresh.take()
            {
                apply_model_refresh(ModelRefreshArgs {
                    report,
                    reloader: &reloader,
                    runner: &runner,
                    state: &mut state,
                    theme_catalog: deps.theme_catalog(),
                    agents: &agent_choices,
                    configured_provider_names: &configured_provider_names,
                    refresh_service: deps.refresh_service(),
                })
                .await;
                needs_draw = true;
            }

            if was_busy && !state.screen().turn().is_busy() {
                host.renderer.on_stream_finished();
            }
            if needs_draw && host.renderer.resize_pending() {
                host.renderer.mark_preview_dirty();
            }

            match timer {
                LoopTimer::Preview if host.renderer.preview_due(std::time::Instant::now()) => {
                    let (width, height) = state.size();
                    host.renderer
                        .render(&mut state, width, height, FrameRequest::ResizePreview)?;
                    host.renderer.mark_previewed();
                }
                LoopTimer::Reflow if host.renderer.reflow_due(std::time::Instant::now()) => {
                    let reported = crossterm::terminal::size().unwrap_or_else(|_| state.size());
                    if reported != state.size() {
                        reduce_without_effects(
                            &mut state,
                            UiEvent::Resize {
                                width: reported.0,
                                height: reported.1,
                            },
                        );
                        host.renderer.observe_resize(
                            reported.0,
                            reported.1,
                            state.screen().turn().is_busy(),
                            std::time::Instant::now(),
                        );
                        continue;
                    }
                    let outcome =
                        host.renderer
                            .reconstruct_now(&mut state, reported.0, reported.1)?;
                    match outcome {
                        // Nothing was replayed — an overlay filling the
                        // viewport, or a pane too narrow to lay a frame out.
                        // The coordinator keeps the request and decides when it
                        // becomes due again; recording a reconstruction here
                        // would discard it.
                        ReflowOutcome::Deferred => continue,
                        // One recheck per reconstruction: the reported size can
                        // still be stale at the moment the quiet period expires.
                        ReflowOutcome::Reconstructed => {
                            followup_recheck_at =
                                Some(tokio::time::Instant::now() + RESIZE_FOLLOWUP_DELAY);
                        }
                    }
                }
                LoopTimer::FollowupRecheck => {
                    followup_recheck_at = None;
                    let reported = crossterm::terminal::size().unwrap_or_else(|_| state.size());
                    if host.renderer.last_reflowed_size() != Some(Size::new(reported.0, reported.1))
                    {
                        reduce_without_effects(
                            &mut state,
                            UiEvent::Resize {
                                width: reported.0,
                                height: reported.1,
                            },
                        );
                        host.renderer.observe_resize(
                            reported.0,
                            reported.1,
                            state.screen().turn().is_busy(),
                            std::time::Instant::now(),
                        );
                    }
                    continue;
                }
                LoopTimer::None if needs_draw && !host.renderer.resize_pending() => {
                    let (width, height) = state.size();
                    host.renderer
                        .render(&mut state, width, height, FrameRequest::Update)?;
                }
                LoopTimer::None | LoopTimer::Preview | LoopTimer::Reflow => continue,
            }
            host.approval_keys
                .drawn(state.screen().modals(), std::time::Instant::now());
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;

    host.renderer.finish_status();

    // Runs whether the loop above returned via `Quit` or an error: either way
    // the actor/bridge/tick tasks this function spawned need a defined end
    // rather than being torn down by whatever drops `runtime_session` next
    // (today, the end of this function — tomorrow, wherever a caller happens
    // to stop holding it).
    // Refresh tasks own a second layer of provider futures inside the shared
    // service. Cancel those before joining the runtime tasks so quitting does
    // not wait for a detached provider deadline; the second pass below closes
    // a race with an effect task that was already waking during shutdown.
    if let Some(service) = deps.refresh_service() {
        service.cancel_all().await;
    }
    // Keep the event bridge's destination flowing while shutdown closes child
    // admission and drains each relay. The terminal loop has ended, so these
    // final events cannot change the departing frame; consuming them here keeps
    // a full UI queue from making durable child cleanup wait for its deadline.
    let mut shutdown_messages = ui_rx;
    let message_drain =
        tokio::spawn(async move { while shutdown_messages.recv().await.is_some() {} });
    let shutdown_report = runtime_session.shutdown().await;
    message_drain.abort();
    if let Err(error) = message_drain.await
        && !error.is_cancelled()
    {
        tracing::warn!(%error, "shutdown event drain task did not join cleanly");
    }
    if let Some(service) = deps.refresh_service() {
        service.cancel_all().await;
    }
    if shutdown_report.all_clean() {
        tracing::debug!(
            tasks = shutdown_report.tasks.len(),
            "runtime shut down cleanly"
        );
    } else {
        if let Some(report) = &shutdown_report.child_cleanup {
            for child in &report.children {
                log_child_shutdown(&child.id, &child.outcome);
            }
        }
        if let Some(report) = &shutdown_report.retained_children {
            for child in &report.children {
                log_child_shutdown(&child.id, &child.outcome);
            }
            for (id, drain) in &report.mutations {
                if *drain == MutationDrain::StillRunning {
                    tracing::warn!(subagent_id = %id, "child file mutations are still running after shutdown");
                }
            }
        }
        for task in &shutdown_report.tasks {
            match (&task.path, &task.failure) {
                (super::session::ShutdownPath::Joined, None) => {
                    tracing::debug!(task = task.name, "runtime task joined cleanly");
                }
                (path, failure) => {
                    tracing::warn!(
                        task = task.name,
                        ?path,
                        failure = failure.as_deref(),
                        "runtime task did not join cleanly during shutdown"
                    );
                }
            }
        }
    }

    // Restore terminal input modes here either way, so the bootstrap's next
    // `run_app` (for a resume) starts from a clean terminal. Whether the frame
    // is left behind in the scrollback depends on this being a real exit or a
    // restart.
    let bracketed_paste_result = input_modes.restore_bracketed_paste();
    let raw_mode_result = input_modes.restore_raw_mode();

    if resume_next.is_some() {
        // The user resumed a different session, so this run is being rebuilt
        // on `resume_id`. There is no composer row to step past — the next
        // iterate redraws the entire frame — and the parting hint would point
        // back at the session we are leaving, so both are skipped.
        result?;
        bracketed_paste_result?;
        raw_mode_result?;
        return Ok(resume_next);
    }

    // Printed before the error is propagated: a run that ended badly is exactly
    // when getting back into the session matters most.
    let hint = resume_hint(
        &db.list_sessions().await.unwrap_or_default(),
        session_id,
        mocked,
    );
    // Always printed, hint or none — see `exit_epilogue`. Ends in a newline, so
    // the line-buffered stdout flushes it without an explicit flush. `print!`
    // would panic if the terminal is gone.
    let epilogue = exit_epilogue(host.renderer.rows_below_cursor(), hint.as_deref());
    if let Err(error) = std::io::stdout().write_all(epilogue.as_bytes()) {
        tracing::warn!(%error, "could not write below the last frame");
    }
    result?;
    bracketed_paste_result?;
    raw_mode_result?;
    Ok(None)
}

fn log_child_shutdown(id: &SubagentId, outcome: &ChildCleanupOutcome) {
    match outcome {
        ChildCleanupOutcome::Finalized => {}
        ChildCleanupOutcome::FinalizationFailed(_) => {
            tracing::warn!(subagent_id = %id, "child result persistence is pending recovery");
        }
        ChildCleanupOutcome::Aborted => {
            tracing::warn!(subagent_id = %id, "child task was aborted during shutdown");
        }
        ChildCleanupOutcome::Panicked(_) => {
            tracing::warn!(subagent_id = %id, "child task panicked during shutdown");
        }
        ChildCleanupOutcome::Incomplete(reason) => match reason {
            CleanupIncompleteReason::ProducerStopPending => {
                tracing::warn!(subagent_id = %id, "child producer shutdown is still pending");
            }
            CleanupIncompleteReason::MutationsStillRunning => {
                tracing::warn!(subagent_id = %id, "child file mutations are still running after shutdown");
            }
            CleanupIncompleteReason::FinalizationPending => {
                tracing::warn!(subagent_id = %id, "child result persistence is pending recovery");
            }
            CleanupIncompleteReason::EventRelayPending => {
                tracing::warn!(subagent_id = %id, "child event relay did not drain before shutdown");
            }
        },
    }
}

/// Draw content cemented by the quit reducer before the terminal is released.
/// Session launches skip this draw because they immediately rebuild the terminal.
/// A final-frame failure is logged so it cannot prevent shutdown.
fn render_final_frame(state: &mut UiState, host: &mut HostState) {
    let (width, height) = state.size();
    if let Err(error) = host
        .renderer
        .render(state, width, height, FrameRequest::Update)
    {
        tracing::warn!(%error, "could not draw the final frame before exiting");
    }
}

/// The newlines are unconditional because the caret parks *inside* the
/// composer, several rows above the bottom of the frame. A process that exits
/// where it stands hands the shell a cursor mid-row: zsh marks the
/// unterminated line with a reverse-video `%` and starts its prompt on the
/// composer's bottom border, which makes the border look like it was never
/// drawn.
fn exit_epilogue(rows_below_cursor: u16, hint: Option<&str>) -> String {
    // This clearance keeps the shell prompt below the frame instead of
    // overwriting its bottom border when the process exits mid-frame.
    // One past the last frame row, since the terminal leaves no blank of its
    // own between the frame and whatever the shell prints next.
    let mut epilogue = "\n".repeat(rows_below_cursor as usize + 1);
    if let Some(hint) = hint {
        epilogue.push_str(hint);
        epilogue.push('\n');
    }
    epilogue
}

/// Whether this session may dial provider catalogs at all.
///
/// `--mock` replaces the provider actor with scripted events and deliberately
/// constructs no runtime providers, and its configured endpoint is usually a
/// placeholder, so live discovery would turn a provider-free scripted session
/// into a network failure. Four triggers depend on this — the startup sweep,
/// opening `/model`, Ctrl+R in the picker, and `/model refresh` — and they read
/// it from here rather than each re-deriving it from `mock_mode`.
///
/// `/provider add` is deliberately not gated: it enumerates only the provider
/// the user just added, and refusing that would leave the provider configured
/// with no catalog behind it.
fn live_model_discovery(mock_mode: Option<&mock::MockMode>) -> bool {
    mock_mode.is_none()
}

/// The parting line telling the user how to reopen this session, or `None` when
/// there is nothing to reopen: a session that recorded no messages, or a mock
/// run, whose store is thrown away with the process.
///
/// The invocation is echoed back as the user typed it (`cargo run --` and an
/// installed `pluto` are both common here), so the line can be copied as-is.
fn resume_hint(sessions: &[SessionSummary], session_id: &str, mocked: bool) -> Option<String> {
    if mocked {
        return None;
    }
    let recorded = sessions
        .iter()
        .any(|session| session.id == session_id && session.messages > 0);
    if !recorded {
        return None;
    }
    Some(format!(
        "\nresume: {} --resume {session_id}",
        program_name()
    ))
}

/// How this process was invoked, for a hint the user can paste back.
fn program_name() -> String {
    std::env::args()
        .next()
        .as_deref()
        .and_then(|path| std::path::Path::new(path).file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "pluto".to_string())
}

/// Everything a catalog publication touches. A struct because the operation
/// spans the engine generation and the UI registry, and a ten-argument
/// function hides which of them a change forgot.
struct ModelRefreshArgs<'a> {
    report: pluto_engine::models::RefreshReport,
    reloader: &'a super::reload::ProviderReloader,
    runner: &'a Arc<AgentRunner>,
    state: &'a mut UiState,
    theme_catalog: &'a ThemeCatalog,
    agents: &'a [AgentChoice],
    configured_provider_names: &'a [String],
    refresh_service: Option<pluto_engine::models::RefreshService>,
}

/// Publish one catalog generation after validating both runtime and command
/// registries. The report has already updated the cache; this step makes the
/// successful result usable by the current session.
async fn apply_model_refresh(args: ModelRefreshArgs<'_>) {
    let ModelRefreshArgs {
        report,
        reloader,
        runner,
        state,
        theme_catalog,
        agents,
        configured_provider_names,
        refresh_service,
    } = args;

    if let Some(service) = refresh_service
        && !service.generation_is_current(report.generation).await
    {
        state.note_session("Refresh result discarded because provider configuration changed");
        return;
    }

    let prepared = match reloader.prepare_catalog(&report.cache).await {
        Ok(prepared) => prepared,
        Err(error) => {
            state.note_session(&format!(
                "Could not apply refreshed model catalog: {error:#}"
            ));
            return;
        }
    };
    // Keep cached rows for providers whose network discovery failed, but do
    // not expose entries whose provider could not be constructed. This is the
    // same eligibility boundary used at startup and by provider reload.
    let models = super::onboarding::selectable(prepared.models.clone(), &prepared.failures);
    let registry = match builtin_registry_with_providers(
        theme_catalog,
        &models,
        agents,
        configured_provider_names,
    ) {
        Ok(registry) => registry,
        Err(error) => {
            state.note_session(&format!("Could not apply refreshed model catalog: {error}"));
            return;
        }
    };

    reloader.publish(runner, prepared);
    state.publish_model_catalog(Arc::new(registry), &models);
}

/// Everything `apply_provider_reload` touches. A struct because the operation
/// spans the three layers a mid-session reload has to keep in step — the
/// engine's registry, the UI's catalogs, and the actor loop — and a
/// ten-argument function hides which of them a change forgot.
struct ProviderReloadArgs<'a> {
    reloader: &'a super::reload::ProviderReloader,
    runner: &'a Arc<AgentRunner>,
    state: &'a mut UiState,
    theme_catalog: &'a ThemeCatalog,
    agents: &'a [AgentChoice],
    session: &'a mut RuntimeSession,
    /// The actor loop's receiver while no loop is running. Taken exactly once,
    /// when a reload finally makes a loop worth starting.
    deferred_input_rx: &'a mut Option<mpsc::Receiver<pluto_engine::agent::AgentInput>>,
    control: &'a mpsc::Sender<UiCommand>,
    session_id: &'a str,
    mock_mode: Option<mock::MockMode>,
    configured_provider_names: &'a [String],
}

/// Adopt a provider added mid-session: rebuild the registry, hand the new
/// catalog to the pickers, and start the actor loop if it was never started.
///
/// Every failure here is reported into the transcript rather than returned:
/// the session is running and usable-or-not, and unwinding `run_app` over a
/// provider that could not be reloaded would take the terminal down over
/// exactly the situation this whole path exists to keep survivable.
async fn apply_provider_reload(args: ProviderReloadArgs<'_>) {
    let ProviderReloadArgs {
        reloader,
        runner,
        state,
        theme_catalog,
        agents,
        session,
        deferred_input_rx,
        control,
        session_id,
        mock_mode,
        configured_provider_names,
    } = args;

    let outcome = match reloader.prepare().await {
        Ok(outcome) => outcome,
        Err(error) => {
            state.note_session(&format!("Could not load the new provider: {error:#}"));
            return;
        }
    };
    for failure in &outcome.failures {
        state.note_session(&super::onboarding::describe_failure(failure));
    }
    if !outcome.has_providers {
        // An empty or ineligible catalog leaves setup available for correction.
        state.note_session(
            "No eligible models yet for that provider — use /model refresh or verify \
             tool support in [models.*] in ~/.pluto/config.toml.",
        );
        return;
    }

    let models = super::onboarding::selectable(outcome.models.clone(), &outcome.failures);
    let registry = match builtin_registry_with_providers(
        theme_catalog,
        &models,
        agents,
        configured_provider_names,
    ) {
        Ok(registry) => registry,
        Err(error) => {
            // The old registry stays in place: a session whose `/model` lists
            // the previous catalog is worse than nothing only if the new
            // catalog also works, and here it does not.
            state.note_session(&format!("Could not rebuild the command list: {error}"));
            return;
        }
    };
    reloader.publish(runner, outcome);
    state.reload_providers(Arc::new(registry), &models);

    // Not started unconditionally: a reload that produced a working registry
    // still leaves nothing *selected*, and `reload_providers` has just opened
    // the model picker for exactly that reason.
    ensure_agent_loop(AgentLoopStart {
        state,
        runner,
        session,
        deferred_input_rx,
        control,
        session_id,
        mock_mode,
    });
}

/// What starting the actor loop needs.
struct AgentLoopStart<'a> {
    state: &'a UiState,
    runner: &'a Arc<AgentRunner>,
    session: &'a mut RuntimeSession,
    deferred_input_rx: &'a mut Option<mpsc::Receiver<pluto_engine::agent::AgentInput>>,
    control: &'a mpsc::Sender<UiCommand>,
    session_id: &'a str,
    mock_mode: Option<mock::MockMode>,
}

/// Start the actor loop the moment the session can actually answer a prompt,
/// and not one step before.
///
/// One predicate for all three callers — startup, a provider reload, a model
/// switch — because starting early is unrecoverable: `run_loop` validates the
/// active provider before receiving anything, fails when nothing is selected,
/// and consumes the input receiver on its way out, so no later attempt can
/// replace it. A reload, in particular, has a freshly built registry before any
/// model is chosen.
///
/// `Screen::prompt_block` is the predicate because it is already the one that
/// decides whether a prompt may be *submitted*. "May submit" and "may run"
/// must not be two different answers.
fn ensure_agent_loop(start: AgentLoopStart<'_>) {
    if start.state.screen().composer().block().is_some() {
        return;
    }
    let Some(input_rx) = start.deferred_input_rx.take() else {
        return;
    };
    let loop_task = spawn_agent_loop(
        start.mock_mode,
        Arc::clone(start.runner),
        start.session_id,
        input_rx,
        start.control.clone(),
    );
    start.session.own_task("actor_loop", loop_task);
}

fn spawn_agent_loop(
    mock_mode: Option<mock::MockMode>,
    runner: Arc<AgentRunner>,
    session_id: &str,
    input_rx: mpsc::Receiver<pluto_engine::agent::AgentInput>,
    control_tx: mpsc::Sender<UiCommand>,
) -> tokio::task::JoinHandle<()> {
    match mock_mode {
        None => {
            drop(control_tx);
            let session_id = session_id.to_string();
            let runner_for_loop = Arc::clone(&runner);
            tokio::spawn(async move {
                let result = runner_for_loop.run_loop(&session_id, input_rx).await;
                if let Err(error) = result
                    && let Err(send) = runner.emit(AgentEvent::Error(error.to_string())).await
                {
                    tracing::warn!(%send, "could not surface an error to the transcript");
                }
            })
        }
        Some(mode) => mock::spawn(mode, runner, input_rx, control_tx),
    }
}

/// Forwards agent events and control commands into the UI's message queue
/// until either side closes, or `shutdown` fires `cancel`.
///
/// Selecting on `cancel` is safe here specifically because this task owns
/// nothing that a mid-flight drop would orphan — it only relays messages
/// between channels, none of which it created. Compare `spawn_agent_loop`,
/// which deliberately does *not* race its work against `cancel` (see
/// `RuntimeSession::shutdown`'s doc comment).
fn spawn_message_bridge(
    mut event_rx: mpsc::Receiver<AgentEvent>,
    mut control_rx: mpsc::Receiver<UiCommand>,
    ui_tx: mpsc::Sender<UiMessage>,
    mut cancel: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                Some(event) = event_rx.recv() => {
                    if ui_tx.send(UiMessage::Agent(event)).await.is_err() {
                        break;
                    }
                }
                Some(control) = control_rx.recv() => {
                    while let Ok(event) = event_rx.try_recv() {
                        if ui_tx.send(UiMessage::Agent(event)).await.is_err() {
                            return;
                        }
                    }
                    if ui_tx.send(UiMessage::Command(control)).await.is_err() {
                        break;
                    }
                }
                _ = cancel.changed() => break,
                else => break,
            }
        }
    })
}

/// Ticks the UI clock until `shutdown` fires `cancel`. Nothing this task
/// holds is unsafe to drop mid-tick, so it races `cancel` directly like
/// `spawn_message_bridge`.
fn spawn_tick_source(
    ui_tx: mpsc::Sender<UiMessage>,
    mut cancel: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(TICK_INTERVAL);
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    if ui_tx.send(UiMessage::Tick).await.is_err() {
                        break;
                    }
                }
                _ = cancel.changed() => break,
            }
        }
    })
}

async fn handle_terminal_event(
    event: crossterm::event::Event,
    state: &mut UiState,
    deps: &EffectDeps,
    host: &mut HostState,
) -> Result<(bool, ExecutionOutcome)> {
    match translate_terminal_event(event) {
        Some(TerminalEvent::Input(input)) => {
            let modals = state.screen().modals();
            if host
                .approval_keys
                .holds_back(&input, modals, std::time::Instant::now())
            {
                return Ok((false, ExecutionOutcome::Continue));
            }
            let effects = state.reduce(*input);
            execute_effects(effects, PromptDispatch::SubmitToRunner, state, deps, host)
                .await
                .map(|outcome| (true, outcome))
        }
        Some(TerminalEvent::Resize { width, height }) => {
            reduce_without_effects(state, UiEvent::Resize { width, height });
            host.renderer.observe_resize(
                width,
                height,
                state.screen().turn().is_busy(),
                std::time::Instant::now(),
            );
            Ok((true, ExecutionOutcome::Continue))
        }
        None => Ok((false, ExecutionOutcome::Continue)),
    }
}

/// Translate terminal events at the application boundary. Bracketed paste must
/// remain one owned event so embedded newlines are data, not key sequences,
/// and a large paste causes one reducer/render pass rather than one pass per
/// character.
#[derive(Debug, PartialEq)]
enum TerminalEvent {
    Input(Box<UiEvent>),
    Resize { width: u16, height: u16 },
}

fn translate_terminal_event(event: crossterm::event::Event) -> Option<TerminalEvent> {
    match event {
        crossterm::event::Event::Key(key) if key.kind == crossterm::event::KeyEventKind::Press => {
            translate_key(key).map(|key| TerminalEvent::Input(Box::new(UiEvent::Key(key))))
        }
        crossterm::event::Event::Paste(text) => {
            Some(TerminalEvent::Input(Box::new(UiEvent::Paste(text))))
        }
        crossterm::event::Event::Resize(width, height) => {
            Some(TerminalEvent::Resize { width, height })
        }
        crossterm::event::Event::FocusGained
        | crossterm::event::Event::FocusLost
        | crossterm::event::Event::Mouse(_)
        | crossterm::event::Event::Key(_) => None,
    }
}

fn enable_bracketed_paste() -> std::io::Result<()> {
    let mut stdout = std::io::stdout();
    crossterm::execute!(stdout, crossterm::event::EnableBracketedPaste)
}

fn disable_bracketed_paste() -> std::io::Result<()> {
    let mut stdout = std::io::stdout();
    crossterm::execute!(stdout, crossterm::event::DisableBracketedPaste)
}

/// The terminal input modes this run turned on, and the drop that turns them
/// off again.
///
/// The ordinary exits in `run_app` restore both explicitly and propagate the
/// result, because a failed restore is worth reporting. This guard covers the
/// path they cannot reach: a panic in a key handler unwinds straight past
/// them, there is no `Drop` on the raw-mode itself, and a terminal left without
/// echo outlives the process until the user types `reset`. It acts only for a
/// mode an explicit restore did not already take back.
struct InputModeGuard {
    raw_mode: bool,
    bracketed_paste: bool,
}

impl InputModeGuard {
    /// Call immediately after `enable_raw_mode()` succeeds.
    fn entered() -> Self {
        Self {
            raw_mode: true,
            bracketed_paste: false,
        }
    }

    /// Call after `enable_bracketed_paste()` succeeds.
    fn paste_enabled(&mut self) {
        self.bracketed_paste = true;
    }

    /// The explicit restore, with its error returned to the caller.
    fn restore_raw_mode(&mut self) -> std::io::Result<()> {
        self.raw_mode = false;
        crossterm::terminal::disable_raw_mode()
    }

    /// The explicit restore, with its error returned to the caller.
    fn restore_bracketed_paste(&mut self) -> std::io::Result<()> {
        self.bracketed_paste = false;
        disable_bracketed_paste()
    }
}

impl Drop for InputModeGuard {
    fn drop(&mut self) {
        if self.bracketed_paste
            && let Err(error) = disable_bracketed_paste()
        {
            tracing::warn!(%error, "could not disable bracketed paste while unwinding");
        }
        if self.raw_mode
            && let Err(error) = crossterm::terminal::disable_raw_mode()
        {
            tracing::warn!(%error, "could not leave raw mode while unwinding");
        }
    }
}

async fn handle_ui_message(
    message: UiMessage,
    state: &mut UiState,
    deps: &EffectDeps,
    host: &mut HostState,
) -> Result<(bool, ExecutionOutcome)> {
    let occupancy_changed = refresh_subagent_occupancy(state, deps.subagents());
    let (effects, dispatch, needs_draw) = reduce_ui_message(message, state);

    execute_effects(effects, dispatch, state, deps, host)
        .await
        .map(|outcome| (needs_draw || occupancy_changed, outcome))
}

fn refresh_subagent_occupancy(
    state: &mut UiState,
    runtime: Option<&SubagentRuntimeHandle>,
) -> bool {
    let occupancy = runtime
        .map(SubagentRuntimeHandle::occupancy)
        .unwrap_or_default();
    state.update_subagent_occupancy(occupancy)
}

/// Reduce an event whose effects this call site has nowhere to send.
///
/// `Resize` and `Tick` are pure view updates today, so the effects they return
/// are empty and `let _ =` would look harmless. It is not: on the day one of
/// them emits an effect, that effect disappears here with no diagnostic at all.
/// The assertion states the expectation to the debug build; a release build
/// discards the effects.
fn reduce_without_effects(state: &mut UiState, event: UiEvent) {
    let effects = state.reduce(event);
    debug_assert!(
        effects.is_empty(),
        "a reduction this call site discards produced {} effect(s)",
        effects.len()
    );
    drop(effects);
}

pub(crate) fn reduce_ui_message(
    message: UiMessage,
    state: &mut UiState,
) -> (Vec<UiEffect>, PromptDispatch, bool) {
    // Retain queued chunks in order, but let the cancellation acknowledgement
    // reach the composer without reformatting the growing answer for each chunk.
    let defer_stream_draw = state.screen().turn().is_cancelling()
        && matches!(
            &message,
            UiMessage::Agent(AgentEvent::TextChunk(_) | AgentEvent::ReasoningChunk(_))
        );
    let (effects, dispatch, needs_draw) = match message {
        UiMessage::Agent(event) => (
            state.reduce(UiEvent::App(PlutoEvent::Agent(event))),
            PromptDispatch::SubmitToRunner,
            !defer_stream_draw,
        ),
        UiMessage::Command(command) => {
            // Exhaustive rather than a `_` arm: `PromptDispatch` exists so
            // double-submission is a type error instead of a boolean
            // discipline, and a catch-all defaulting it would hand a new
            // variant `SubmitToRunner` silently — which for anything that
            // carries a prompt is the double-submit this type prevents.
            // Only `Prompt` reaches a submitting effect; for the rest the
            // value is inert and any variant is equivalent.
            let dispatch = match &command {
                UiCommand::Prompt { dispatch, .. } => *dispatch,
                UiCommand::Cancel
                | UiCommand::Quit
                | UiCommand::ProviderSetupFinished(_)
                | UiCommand::ResumePicker(_)
                | UiCommand::PermissionsPicker(_)
                | UiCommand::BackgroundJobsSnapshot { .. }
                | UiCommand::GrantRevoked(_)
                | UiCommand::DiffScanned(_)
                | UiCommand::SubagentTranscriptLoaded { .. }
                | UiCommand::SubagentActionFinished { .. }
                | UiCommand::McpServers { .. }
                | UiCommand::ModelCatalogRefreshed(_) => PromptDispatch::SubmitToRunner,
            };
            (
                state.reduce(UiEvent::App(PlutoEvent::Command(command))),
                dispatch,
                true,
            )
        }
        UiMessage::Tick => {
            let needs_draw = state.tick_needs_draw();
            reduce_without_effects(state, UiEvent::Tick);
            (
                state.background_tick_refresh_effects(),
                PromptDispatch::SubmitToRunner,
                needs_draw,
            )
        }
    };

    (effects, dispatch, needs_draw)
}

async fn execute_effects(
    effects: Vec<UiEffect>,
    dispatch: PromptDispatch,
    state: &UiState,
    deps: &EffectDeps,
    host: &mut HostState,
) -> Result<ExecutionOutcome> {
    let outcome = ExecutionOutcome::Continue;
    for effect in effects {
        match deps.execute(effect, host, dispatch, state.screen()).await? {
            ExecutionOutcome::Continue => {}
            // Restart requests stop processing the current batch: a later
            // effect belongs to the session being left and must not mutate it.
            outcome @ (ExecutionOutcome::Quit | ExecutionOutcome::LaunchSession(_)) => {
                return Ok(outcome);
            }
        }
    }
    Ok(outcome)
}

/// Explain unsandboxed execution once at startup. Runner availability is
/// session-wide, so repeating the notice on each approval would add noise.
fn sandbox_notice(auto_approve: bool, has_runner: bool) -> Option<&'static str> {
    // Auto-approving sessions are never prompted, so there is nothing to
    // explain — and telling someone their commands need approval when they
    // will not be asked is worse than silence.
    if auto_approve || has_runner {
        return None;
    }
    Some(
        "No sandbox runner is configured, so bash commands run directly on this machine. \
         Each one will ask for approval.",
    )
}

#[cfg(test)]
mod external_approval_tests;

#[cfg(test)]
mod tests {
    use super::{
        RESIZE_FOLLOWUP_DELAY, RESIZE_PREVIEW_INTERVAL, TerminalEvent, exit_epilogue, resume_hint,
        sandbox_notice, translate_key, translate_terminal_event,
    };
    use crate::ui::contract::{Key, UiEvent};

    #[tokio::test]
    async fn cancellation_drains_queued_chunks_without_requesting_a_draw_per_chunk() {
        use super::{UiMessage, handle_terminal_event, handle_ui_message};
        use crate::paths::StateLayout;
        use crate::runtime::effects::{EffectDeps, EffectParts, ExecutionOutcome, HostState};
        use crate::runtime::renderer::ActiveRenderer;
        use crate::runtime::session::TaskRegistrar;
        use crate::state::CliState;
        use crate::theme::ThemeSelection;
        use crate::ui::command::test_registry;
        use crate::ui::contract::{Reducer, UiEffect};
        use crate::ui::state::UiState;
        use crate::ui::transcript::LiveContent;
        use pluto_engine::agent::{
            Agent, AgentEvent, AgentInput, AgentRunner, AgentSpec, PromptTurnBudget, ToolFilter,
        };
        use pluto_engine::history::History;
        use pluto_engine::registry::Registry;
        use pluto_engine::tools::ExecutionContext;
        use pluto_tui::geometry::Position;
        use pluto_tui::theme::{Theme, ThemeCatalog};
        use std::sync::Arc;
        use tokio::sync::mpsc;

        let workspace = tempfile::tempdir().unwrap();
        let store = Arc::new(History::in_memory().await.unwrap());
        let (event_tx, _event_rx) = mpsc::channel(16);
        let (input_tx, mut input_rx) = mpsc::channel(16);
        let runner = Arc::new(AgentRunner::new(
            store,
            Registry::new(),
            Registry::new(),
            ExecutionContext::with_test_policy(workspace.path().to_path_buf()),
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
        ));
        let (task_tx, _task_rx) = mpsc::unbounded_channel();
        let (control_tx, _control_rx) = mpsc::channel(16);
        let deps = EffectDeps::new(EffectParts {
            runner,
            subagents: None,
            mcp: Default::default(),
            session_id: "stream-cancel-regression".to_string(),
            catalog: ThemeCatalog::load(workspace.path()),
            workspace: workspace.path().to_path_buf(),
            control: control_tx,
            tasks: TaskRegistrar::for_test(task_tx),
            refresh: None,
            layout: StateLayout::at(workspace.path()),
        });
        let mut host = HostState::new(
            ActiveRenderer::new(Theme::dark(), 80, 24, Position::new(0, 0), None),
            ThemeSelection::Bundled("kanagawa".to_string()),
            CliState::default(),
        );
        let mut state = UiState::new(test_registry());
        let (draw, outcome) = handle_ui_message(
            UiMessage::Agent(AgentEvent::TextChunk("Visible answer: ".to_string())),
            &mut state,
            &deps,
            &mut host,
        )
        .await
        .unwrap();
        assert!(draw);
        assert_eq!(outcome, ExecutionOutcome::Continue);

        let (draw, _) = handle_terminal_event(
            crossterm::event::Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            &mut state,
            &deps,
            &mut host,
        )
        .await
        .unwrap();
        assert!(draw);
        assert!(matches!(
            input_rx.try_recv().unwrap(),
            AgentInput::CancelRequested
        ));

        let mut expected_text = "Visible answer: ".to_string();
        for index in 0..192 {
            let chunk = format!("piece{index:06} ");
            expected_text.push_str(&chunk);
            let (draw, outcome) = handle_ui_message(
                UiMessage::Agent(AgentEvent::TextChunk(chunk)),
                &mut state,
                &deps,
                &mut host,
            )
            .await
            .unwrap();
            assert!(!draw, "queued chunk {index} requested a redraw");
            assert_eq!(outcome, ExecutionOutcome::Continue);
            assert!(state.screen().turn().is_cancelling());
        }
        let (draw, _) = handle_ui_message(
            UiMessage::Agent(AgentEvent::ReasoningChunk("queued thought".to_string())),
            &mut state,
            &deps,
            &mut host,
        )
        .await
        .unwrap();
        assert!(!draw);
        let (draw, _) = handle_ui_message(UiMessage::Tick, &mut state, &deps, &mut host)
            .await
            .unwrap();
        assert!(draw);
        assert!(state.screen().turn().is_cancelling());

        let (draw, _) = handle_ui_message(
            UiMessage::Agent(AgentEvent::PromptTurnCancelled),
            &mut state,
            &deps,
            &mut host,
        )
        .await
        .unwrap();
        assert!(draw);
        assert!(!state.screen().turn().is_busy());
        let actual_text: String = state
            .screen()
            .transcript()
            .cemented()
            .iter()
            .filter_map(|item| match &item.content {
                LiveContent::Markdown(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(actual_text, expected_text);
        assert!(state.screen().transcript().cemented().iter().any(|item| {
            matches!(&item.content, LiveContent::Reasoning(reasoning) if reasoning.text() == "queued thought")
        }));
        state.reduce(UiEvent::Paste("reuse after acknowledgement".to_string()));
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::SubmitPrompt(
                "reuse after acknowledgement".to_string()
            )]
        );
    }

    #[tokio::test]
    async fn idle_tick_clears_stale_subagent_occupancy_and_redraws_once() {
        use super::{UiMessage, handle_ui_message};
        use crate::paths::StateLayout;
        use crate::runtime::effects::{EffectDeps, EffectParts, ExecutionOutcome, HostState};
        use crate::runtime::renderer::ActiveRenderer;
        use crate::runtime::session::TaskRegistrar;
        use crate::state::CliState;
        use crate::theme::ThemeSelection;
        use crate::ui::command::test_registry;
        use crate::ui::state::UiState;
        use pluto_engine::agent::{
            Agent, AgentRunner, AgentSpec, PromptTurnBudget, SubagentOccupancySnapshot, ToolFilter,
        };
        use pluto_engine::history::History;
        use pluto_engine::registry::Registry;
        use pluto_engine::tools::ExecutionContext;
        use pluto_tui::geometry::Position;
        use pluto_tui::theme::{Theme, ThemeCatalog};
        use std::sync::Arc;
        use tokio::sync::mpsc;

        let workspace = tempfile::tempdir().unwrap();
        let store = Arc::new(History::in_memory().await.unwrap());
        let (event_tx, _event_rx) = mpsc::channel(16);
        let (input_tx, _input_rx) = mpsc::channel(16);
        let runner = Arc::new(AgentRunner::new(
            store,
            Registry::new(),
            Registry::new(),
            ExecutionContext::with_test_policy(workspace.path().to_path_buf()),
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
        ));
        let (task_tx, _task_rx) = mpsc::unbounded_channel();
        let (control_tx, _control_rx) = mpsc::channel(16);
        let deps = EffectDeps::new(EffectParts {
            runner,
            subagents: None,
            mcp: Default::default(),
            session_id: "idle-occupancy-refresh".to_string(),
            catalog: ThemeCatalog::load(workspace.path()),
            workspace: workspace.path().to_path_buf(),
            control: control_tx,
            tasks: TaskRegistrar::for_test(task_tx),
            refresh: None,
            layout: StateLayout::at(workspace.path()),
        });
        let mut host = HostState::new(
            ActiveRenderer::new(Theme::dark(), 80, 24, Position::new(0, 0), None),
            ThemeSelection::Bundled("kanagawa".to_string()),
            CliState::default(),
        );
        let mut state = UiState::new(test_registry());
        let capacity = SubagentOccupancySnapshot::default().capacity;
        assert!(state.update_subagent_occupancy(SubagentOccupancySnapshot {
            capacity,
            operation_owned: usize::from(capacity > 0),
        }));

        let (draw, outcome) = handle_ui_message(UiMessage::Tick, &mut state, &deps, &mut host)
            .await
            .unwrap();
        assert!(draw);
        assert_eq!(outcome, ExecutionOutcome::Continue);
        assert_eq!(
            state.screen().subagent_occupancy(),
            SubagentOccupancySnapshot::default()
        );

        let (draw, outcome) = handle_ui_message(UiMessage::Tick, &mut state, &deps, &mut host)
            .await
            .unwrap();
        assert!(!draw);
        assert_eq!(outcome, ExecutionOutcome::Continue);
    }

    /// The full matrix, not just the interesting corner. Three of these four
    /// must stay silent, and each is silent for a different reason: a
    /// configured runner means the claim is false, and auto-approve means
    /// there are no prompts to explain.
    #[test]
    fn the_sandbox_notice_appears_only_when_it_is_both_true_and_useful() {
        let notice = sandbox_notice(false, false).expect("no runner and prompts are coming");
        assert!(
            notice.contains("run directly on this machine"),
            "the notice must say what happens, not name a config key: {notice:?}"
        );
        assert!(
            notice.contains("approval"),
            "the notice must say prompts are coming: {notice:?}"
        );

        assert_eq!(
            sandbox_notice(false, true),
            None,
            "with a runner configured the claim would be false"
        );
        assert_eq!(
            sandbox_notice(true, false),
            None,
            "auto-approve is never prompted, so there is nothing to explain"
        );
        assert_eq!(sandbox_notice(true, true), None);
    }

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use pluto_engine::history::SessionSummary;
    use std::time::Duration;

    fn session(id: &str, messages: usize) -> SessionSummary {
        SessionSummary {
            id: id.to_string(),
            messages,
            opening_prompt: "hello".to_string(),
            workspace: None,
            last_active_ms: None,
        }
    }

    #[test]
    fn backtab_is_preserved_at_the_terminal_boundary() {
        assert_eq!(
            translate_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT)),
            Some(Key::BackTab)
        );
    }

    #[test]
    fn shifted_vertical_arrows_are_preserved_at_the_terminal_boundary() {
        assert_eq!(
            translate_key(KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT)),
            Some(Key::ShiftUp)
        );
        assert_eq!(
            translate_key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT)),
            Some(Key::ShiftDown)
        );
    }

    #[test]
    fn bracketed_paste_is_forwarded_as_one_event_with_literal_newlines() {
        let pasted = "first line\nsecond line\nthird line";
        let event = crossterm::event::Event::Paste(pasted.to_string());

        assert_eq!(
            translate_terminal_event(event),
            Some(TerminalEvent::Input(Box::new(UiEvent::Paste(
                pasted.to_string()
            ))))
        );
    }

    /// The exit hint names the session that was actually just used, and only
    /// when there is something in it worth reopening.
    #[test]
    fn resume_hint_names_a_session_that_recorded_something() {
        let sessions = vec![session("older", 4), session("current", 2)];
        let hint = resume_hint(&sessions, "current", false).expect("session has messages");
        assert!(hint.contains("--resume current"), "{hint}");
        assert!(
            hint.starts_with('\n'),
            "hint must clear the composer: {hint:?}"
        );

        // Nothing said, nothing to resume — and a mock run's store is thrown
        // away with the process, so its id would never resolve.
        assert_eq!(
            resume_hint(&[session("current", 0)], "current", false),
            None
        );
        assert_eq!(resume_hint(&sessions, "current", true), None);
        assert_eq!(resume_hint(&sessions, "unknown", false), None);
    }

    /// The caret exits parked inside the composer. Whatever the shell prints
    /// next has to land below the frame, or it overwrites the composer's bottom
    /// border — and an unterminated final line earns zsh's reverse-video `%`.
    #[test]
    fn the_exit_epilogue_always_steps_past_the_frame() {
        // Two rows below the caret (bottom border, status line) plus the row
        // the shell prompt gets to itself.
        let bare = exit_epilogue(2, None);
        assert_eq!(bare, "\n\n\n");

        // A hint rides after the same clearance, and terminates its own line.
        let hinted = exit_epilogue(2, Some("\nresume: pluto --resume abc"));
        assert!(hinted.starts_with("\n\n\n"), "{hinted:?}");
        assert!(hinted.ends_with("--resume abc\n"), "{hinted:?}");

        // Even with the caret already on the frame's last row, the line the
        // process leaves behind is terminated.
        assert_eq!(exit_epilogue(0, None), "\n");
    }

    #[test]
    fn resize_timing_matches_the_inline_reflow_protocol() {
        assert_eq!(RESIZE_PREVIEW_INTERVAL, Duration::from_millis(16));
        assert_eq!(RESIZE_FOLLOWUP_DELAY, Duration::from_millis(75));
    }
}
