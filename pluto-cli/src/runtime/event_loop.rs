use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use futures::StreamExt;
use tokio::sync::{mpsc, watch};
use pluto_engine::agent::{AgentEvent, AgentRunner};
use pluto_engine::config::ModelDescriptor;
use pluto_engine::history::{History, HistoryEntry, SessionSummary};

use super::effects::{ExecuteContext, ExecutionOutcome};
use super::renderer::ActiveRenderer;
use super::session::RuntimeSession;
use crate::config::CliConfig;
use crate::control;
use crate::mock;
use crate::theme::ThemeSelection;
use crate::ui::agent_picker::AgentChoice;
use crate::ui::command::builtin_registry;
use crate::ui::contract::{
    Key, PromptDispatch, Reducer, TICK_INTERVAL, UiCommand, UiEffect, UiEvent, PlutoEvent,
};
use crate::ui::model::{ActivityDetail, UiLayout};
use crate::ui::provider_setup::ProviderOption;
use crate::ui::state::UiState;
use pluto_tui::geometry::{Position, Size, inline_content_width};
use pluto_tui::render::RenderIntent;
use pluto_tui::theme::{Theme, ThemeCatalog};

/// Dependencies for the interactive UI loop.
pub(super) struct RunAppArgs<'a> {
    pub(super) runtime_session: RuntimeSession,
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
    /// Context window the status meter counts against, in tokens.
    pub(super) context_limit: u32,
    /// The active model id, shown in the status line and persisted on switch.
    pub(super) model: String,
    /// The configured model catalog (`[models]`), used to build `/model`.
    pub(super) models: std::collections::BTreeMap<String, ModelDescriptor>,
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
    /// CLI-local machine state (MRU lists). Owned by the effect executor, not
    /// by `ui/`.
    pub(super) cli_state: crate::state::CliState,
    /// Workspace root, the key `CliState` records the last agent against.
    pub(super) workspace: std::path::PathBuf,
}

enum UiMessage {
    Agent(AgentEvent),
    Command(control::UiCommand),
    Tick,
}

const RESIZE_PREVIEW_INTERVAL: Duration = Duration::from_millis(16);
const RESIZE_FOLLOWUP_DELAY: Duration = Duration::from_millis(75);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopTimer {
    None,
    Preview,
    Reflow,
    FollowupRecheck,
}

pub(super) async fn run_app(args: RunAppArgs<'_>) -> Result<()> {
    let RunAppArgs {
        mut runtime_session,
        session_id,
        db,
        cli_config,
        initial_theme,
        initial_selection,
        catalog,
        mock_mode,
        resumed,
        context_limit,
        model,
        models,
        agent,
        agents,
        providers,
        cli_state,
        workspace,
        reasoning_effort,
        auto_approve,
    } = args;
    let mut cli_state = cli_state;
    let runner = Arc::clone(runtime_session.runner());
    let event_rx = runtime_session.take_event_rx()?;
    let input_rx = runtime_session.take_input_rx()?;

    let mut state = UiState::new(Arc::new(
        builtin_registry(&catalog, &models, &agents).map_err(|error| anyhow::anyhow!(error))?,
    ));
    state.apply_config_with_activity_detail(
        UiLayout::from_label(&cli_config.ui.layout),
        cli_config.ui.statusline.as_deref(),
        cli_config.ui.statusline_order.as_deref(),
        Some(ActivityDetail::from_label(&cli_config.ui.activity_detail).unwrap_or_default()),
    );
    // Tool-call rows drop this prefix; every path in the session shares it.
    state.set_workspace_root(workspace.clone());
    state.set_agent(agent);
    state.set_agent_catalog(agents);
    state.set_provider_catalog(providers);
    state.set_model(model);
    state.set_model_catalog(&models);
    state.set_reasoning_effort(reasoning_effort);
    state.set_auto_approve(auto_approve);
    state.set_context_limit(context_limit);
    state.start_session(session_id)?;
    if !resumed.is_empty() {
        state.restore_transcript(&resumed, super::bootstrap::RESUMED_BLOCKS_SHOWN);
    }
    let mut active_theme = initial_selection;

    crossterm::terminal::enable_raw_mode()?;
    let (initial_width, initial_height) = crossterm::terminal::size().unwrap_or((80, 24));
    // Cursor position queries consume a terminal response. Perform this before
    // EventStream exists so the event reader cannot race that response.
    let (initial_cursor_col, initial_cursor_row) = crossterm::cursor::position().unwrap_or((0, 0));
    let mut terminal_events = crossterm::event::EventStream::new();
    let _ = state.reduce(UiEvent::Resize {
        width: initial_width,
        height: initial_height,
    });
    let (width, height) = state.size();
    let mut renderer = ActiveRenderer::new(
        initial_theme,
        width,
        height,
        Position::new(initial_cursor_col, initial_cursor_row),
        cli_config.ui.resize_reflow_row_limit(),
    );
    if let Err(error) = renderer.render(&mut state, width, height, RenderIntent::Update) {
        let _ = crossterm::terminal::disable_raw_mode();
        return Err(error);
    }

    let mocked = mock_mode.is_some();
    let (ui_tx, mut ui_rx) = mpsc::channel::<UiMessage>(128);
    let (control_tx, control_rx) = mpsc::channel::<control::UiCommand>(16);
    let effect_control_tx = control_tx.clone();
    let cancel_signal = runtime_session.cancel_signal();
    let loop_task = spawn_agent_loop(
        mock_mode,
        Arc::clone(&runner),
        session_id,
        input_rx,
        control_tx,
    );
    runtime_session.own_task("actor_loop", loop_task);
    let bridge_task =
        spawn_message_bridge(event_rx, control_rx, ui_tx.clone(), cancel_signal.clone());
    runtime_session.own_task("event_bridge", bridge_task);
    let tick_task = spawn_tick_source(ui_tx.clone(), cancel_signal);
    runtime_session.own_task("tick_source", tick_task);
    drop(ui_tx);

    let result = async {
        let mut resize_frames = tokio::time::interval_at(
            tokio::time::Instant::now() + RESIZE_PREVIEW_INTERVAL,
            RESIZE_PREVIEW_INTERVAL,
        );
        resize_frames.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut followup_recheck_at = None;

        loop {
            let resize_deadline = renderer
                .resize_deadline()
                .map(tokio::time::Instant::from_std);
            let was_busy = state.screen().is_busy();
            let (needs_draw, outcome, timer) = tokio::select! {
                Some(Ok(event)) = terminal_events.next() => {
                    let (needs_draw, outcome) = handle_terminal_event(
                        event,
                        &mut state,
                        &runner,
                        session_id,
                        &mut renderer,
                        &mut active_theme,
                        &catalog,
                        &mut cli_state,
                        &workspace,
                        &effect_control_tx,
                    ).await?;
                    (needs_draw, outcome, LoopTimer::None)
                }
                Some(message) = ui_rx.recv() => {
                    let (needs_draw, outcome) = handle_ui_message(
                        message,
                        &mut state,
                        &runner,
                        session_id,
                        &mut renderer,
                        &mut active_theme,
                        &catalog,
                        &mut cli_state,
                        &workspace,
                        &effect_control_tx,
                    ).await?;
                    (needs_draw, outcome, LoopTimer::None)
                }
                _ = resize_frames.tick(), if renderer.resize_pending() => {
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
                else => break,
            };

            if outcome == ExecutionOutcome::Quit {
                break;
            }

            if was_busy && !state.screen().is_busy() {
                renderer.on_stream_finished();
            }
            if needs_draw && renderer.resize_pending() {
                renderer.mark_preview_dirty();
            }

            match timer {
                LoopTimer::Preview if renderer.preview_due(std::time::Instant::now()) => {
                    let (width, height) = state.size();
                    renderer.render(&mut state, width, height, RenderIntent::ResizePreview)?;
                    renderer.mark_previewed();
                }
                LoopTimer::Reflow if renderer.reflow_due(std::time::Instant::now()) => {
                    let reported = crossterm::terminal::size().unwrap_or_else(|_| state.size());
                    if reported != state.size() {
                        let _ = state.reduce(UiEvent::Resize {
                            width: reported.0,
                            height: reported.1,
                        });
                        renderer.observe_resize(
                            reported.0,
                            reported.1,
                            state.screen().is_busy(),
                            std::time::Instant::now(),
                        );
                        continue;
                    }
                    if inline_content_width(reported.0).is_none() {
                        renderer.postpone_reflow(std::time::Instant::now());
                        continue;
                    }
                    renderer.render(
                        &mut state,
                        reported.0,
                        reported.1,
                        RenderIntent::ResizeReflow,
                    )?;
                    renderer.mark_reflowed(Size::new(reported.0, reported.1));
                    if renderer.take_followup_recheck() {
                        followup_recheck_at =
                            Some(tokio::time::Instant::now() + RESIZE_FOLLOWUP_DELAY);
                    }
                }
                LoopTimer::FollowupRecheck => {
                    followup_recheck_at = None;
                    let reported = crossterm::terminal::size().unwrap_or_else(|_| state.size());
                    if renderer.last_reflowed_size() != Some(Size::new(reported.0, reported.1)) {
                        let _ = state.reduce(UiEvent::Resize {
                            width: reported.0,
                            height: reported.1,
                        });
                        renderer.observe_resize(
                            reported.0,
                            reported.1,
                            state.screen().is_busy(),
                            std::time::Instant::now(),
                        );
                    }
                }
                LoopTimer::None if needs_draw && !renderer.resize_pending() => {
                    let (width, height) = state.size();
                    renderer.render(&mut state, width, height, RenderIntent::Update)?;
                }
                LoopTimer::None | LoopTimer::Preview | LoopTimer::Reflow => {}
            }
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;

    // Runs whether the loop above returned via `Quit` or an error: either way
    // the actor/bridge/tick tasks this function spawned need a defined end
    // rather than being torn down by whatever drops `runtime_session` next
    // (today, the end of this function — tomorrow, wherever a caller happens
    // to stop holding it).
    let shutdown_report = runtime_session.shutdown().await;
    if shutdown_report.all_clean() {
        tracing::debug!(
            tasks = shutdown_report.tasks.len(),
            "runtime shut down cleanly"
        );
    } else {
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

    let raw_mode_result = crossterm::terminal::disable_raw_mode();
    // Printed before the error is propagated: a run that ended badly is exactly
    // when getting back into the session matters most.
    let hint = resume_hint(
        &db.list_sessions().await.unwrap_or_default(),
        session_id,
        mocked,
    );
    // Always printed, hint or none — see `exit_epilogue`. Ends in a newline, so
    // the line-buffered stdout flushes it without an explicit flush.
    print!(
        "{}",
        exit_epilogue(renderer.rows_below_cursor(), hint.as_deref())
    );
    result?;
    raw_mode_result?;
    Ok(())
}

/// What the process prints once the UI is down: enough newlines to step past
/// the rest of the frame, then the resume hint when there is one.
///
/// The newlines are unconditional, and that is the whole point. The caret is
/// parked *inside* the composer, several rows above the bottom of the frame, so
/// a process that exits where it stands hands the shell a cursor mid-row: zsh
/// marks the unterminated line with a reverse-video `%` and then starts its
/// prompt on the next row — which is the composer's bottom border. The border
/// looks like it was never drawn. Emitting the clearance whether or not there
/// is a hint costs one row and leaves the frame intact behind a prompt that
/// starts below it.
///
/// The mock runs are how this surfaced: `resume_hint` returns `None` for them
/// (`mocked`), so playback was the one exit path that printed nothing at all.
fn exit_epilogue(rows_below_cursor: u16, hint: Option<&str>) -> String {
    // One past the last frame row, since the terminal leaves no blank of its
    // own between the frame and whatever the shell prints next.
    let mut epilogue = "\n".repeat(rows_below_cursor as usize + 1);
    if let Some(hint) = hint {
        epilogue.push_str(hint);
        epilogue.push('\n');
    }
    epilogue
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

fn spawn_agent_loop(
    mock_mode: Option<mock::MockMode>,
    runner: Arc<AgentRunner>,
    session_id: &str,
    input_rx: mpsc::Receiver<pluto_engine::agent::AgentInput>,
    control_tx: mpsc::Sender<control::UiCommand>,
) -> tokio::task::JoinHandle<()> {
    match mock_mode {
        None => {
            drop(control_tx);
            let session_id = session_id.to_string();
            let runner_for_loop = Arc::clone(&runner);
            tokio::spawn(async move {
                let result = runner_for_loop.run_loop(&session_id, input_rx).await;
                if let Err(error) = result {
                    let _ = runner.emit(AgentEvent::Error(error.to_string())).await;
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
    mut control_rx: mpsc::Receiver<control::UiCommand>,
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

#[allow(clippy::too_many_arguments)]
async fn handle_terminal_event(
    event: crossterm::event::Event,
    state: &mut UiState,
    runner: &Arc<AgentRunner>,
    session_id: &str,
    renderer: &mut ActiveRenderer,
    active_theme: &mut ThemeSelection,
    catalog: &ThemeCatalog,
    cli_state: &mut crate::state::CliState,
    workspace: &std::path::Path,
    control: &mpsc::Sender<control::UiCommand>,
) -> Result<(bool, ExecutionOutcome)> {
    match event {
        crossterm::event::Event::Key(key) if key.kind == crossterm::event::KeyEventKind::Press => {
            let effects = state.reduce(UiEvent::Key(translate_key(key)));
            execute_effects(
                effects,
                PromptDispatch::SubmitToRunner,
                state,
                runner,
                session_id,
                renderer,
                active_theme,
                catalog,
                cli_state,
                workspace,
                control,
            )
            .await
            .map(|outcome| (true, outcome))
        }
        crossterm::event::Event::Resize(width, height) => {
            let _ = state.reduce(UiEvent::Resize { width, height });
            renderer.observe_resize(
                width,
                height,
                state.screen().is_busy(),
                std::time::Instant::now(),
            );
            Ok((true, ExecutionOutcome::Continue))
        }
        _ => Ok((false, ExecutionOutcome::Continue)),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_ui_message(
    message: UiMessage,
    state: &mut UiState,
    runner: &Arc<AgentRunner>,
    session_id: &str,
    renderer: &mut ActiveRenderer,
    active_theme: &mut ThemeSelection,
    catalog: &ThemeCatalog,
    cli_state: &mut crate::state::CliState,
    workspace: &std::path::Path,
    control: &mpsc::Sender<control::UiCommand>,
) -> Result<(bool, ExecutionOutcome)> {
    let (effects, dispatch, needs_draw) = match message {
        UiMessage::Agent(event) => (
            state.reduce(UiEvent::App(PlutoEvent::Agent(event))),
            PromptDispatch::SubmitToRunner,
            true,
        ),
        UiMessage::Command(control_command) => {
            let command = UiCommand::from(control_command);
            let dispatch = match &command {
                UiCommand::Prompt { dispatch, .. } => *dispatch,
                _ => PromptDispatch::SubmitToRunner,
            };
            (
                state.reduce(UiEvent::App(PlutoEvent::Command(command))),
                dispatch,
                true,
            )
        }
        UiMessage::Tick => {
            let needs_draw = state.screen().is_busy() || state.screen().exit_confirmation_visible();
            let _ = state.reduce(UiEvent::Tick);
            (Vec::new(), PromptDispatch::SubmitToRunner, needs_draw)
        }
    };

    execute_effects(
        effects,
        dispatch,
        state,
        runner,
        session_id,
        renderer,
        active_theme,
        catalog,
        cli_state,
        workspace,
        control,
    )
    .await
    .map(|outcome| (needs_draw, outcome))
}

#[allow(clippy::too_many_arguments)]
async fn execute_effects(
    effects: Vec<UiEffect>,
    dispatch: PromptDispatch,
    state: &UiState,
    runner: &Arc<AgentRunner>,
    session_id: &str,
    renderer: &mut ActiveRenderer,
    active_theme: &mut ThemeSelection,
    catalog: &ThemeCatalog,
    cli_state: &mut crate::state::CliState,
    workspace: &std::path::Path,
    control: &mpsc::Sender<control::UiCommand>,
) -> Result<ExecutionOutcome> {
    let mut context = ExecuteContext::new(
        runner,
        session_id,
        renderer,
        active_theme,
        catalog,
        cli_state,
        workspace,
        control.clone(),
    );
    let mut outcome = ExecutionOutcome::Continue;
    for effect in effects {
        if context.execute(effect, dispatch, state.screen()).await? == ExecutionOutcome::Quit {
            outcome = ExecutionOutcome::Quit;
        }
    }
    Ok(outcome)
}

/// Translate a crossterm key event into the UI's owned key representation.
fn translate_key(key: crossterm::event::KeyEvent) -> Key {
    use crossterm::event::{KeyCode, KeyModifiers};

    let control = KeyModifiers::CONTROL;
    let alt = KeyModifiers::ALT;
    let shift = KeyModifiers::SHIFT;
    match key.code {
        KeyCode::Char('c') if key.modifiers.contains(control) => Key::Ctrl('c'),
        KeyCode::Char('t') if key.modifiers.contains(control) => Key::Ctrl('t'),
        KeyCode::Char('l') if key.modifiers.contains(control) => Key::Ctrl('l'),
        KeyCode::Char('o') if key.modifiers.contains(control) => Key::Ctrl('o'),
        KeyCode::Char(character) if key.modifiers.contains(alt) => Key::Alt(character),
        KeyCode::Char(character) => Key::Char(character),
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Enter => Key::Enter,
        KeyCode::Esc => Key::Esc,
        KeyCode::Tab => Key::Tab,
        KeyCode::BackTab => Key::BackTab,
        KeyCode::Up if key.modifiers.contains(shift) => Key::ShiftUp,
        KeyCode::Down if key.modifiers.contains(shift) => Key::ShiftDown,
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::Left => Key::Left,
        KeyCode::Right => Key::Right,
        _ => Key::Noop,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        RESIZE_FOLLOWUP_DELAY, RESIZE_PREVIEW_INTERVAL, exit_epilogue, resume_hint, translate_key,
    };
    use crate::ui::contract::Key;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::time::Duration;
    use pluto_engine::history::SessionSummary;

    fn session(id: &str, messages: usize) -> SessionSummary {
        SessionSummary {
            id: id.to_string(),
            messages,
            opening_prompt: "hello".to_string(),
        }
    }

    #[test]
    fn backtab_is_preserved_at_the_terminal_boundary() {
        assert_eq!(
            translate_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT)),
            Key::BackTab
        );
    }

    #[test]
    fn shifted_vertical_arrows_are_preserved_at_the_terminal_boundary() {
        assert_eq!(
            translate_key(KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT)),
            Key::ShiftUp
        );
        assert_eq!(
            translate_key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT)),
            Key::ShiftDown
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
