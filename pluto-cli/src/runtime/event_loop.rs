use std::sync::Arc;

use anyhow::Result;
use futures::StreamExt;
use tokio::sync::mpsc;
use pluto_engine::agent::{AgentEvent, AgentRunner};
use pluto_engine::store::{HistoryStore, SqliteStore};

use super::effects::{ExecuteContext, ExecutionOutcome};
use super::renderer::ActiveRenderer;
use crate::config::CliConfig;
use crate::control;
use crate::mock;
use crate::theme::{Theme, ThemeCatalog, ThemeSelection};
use crate::ui::command::builtin_registry;
use crate::ui::contract::{Key, PromptDispatch, Reducer, TICK_INTERVAL, UiCommand, UiEvent};
use crate::ui::model::{Mode, UiLayout};
use crate::ui::state::UiState;

/// Dependencies for the interactive UI loop.
pub(super) struct RunAppArgs<'a, H: HistoryStore + Send + Sync + 'static> {
    pub(super) runner: Arc<AgentRunner<H>>,
    pub(super) session_id: &'a str,
    pub(super) db: &'a Arc<SqliteStore>,
    pub(super) event_rx: mpsc::Receiver<AgentEvent>,
    pub(super) input_rx: mpsc::Receiver<pluto_engine::agent::AgentInput>,
    pub(super) cli_config: &'a CliConfig,
    pub(super) initial_theme: Theme,
    pub(super) initial_selection: ThemeSelection,
    pub(super) catalog: ThemeCatalog,
    pub(super) mock_mode: Option<mock::MockMode>,
    pub(super) shadow_mode: bool,
    pub(super) legacy_mode: bool,
}

enum UiMessage {
    Agent(AgentEvent),
    Command(control::UiCommand),
    Tick,
}

pub(super) async fn run_app<H: HistoryStore + Send + Sync + 'static>(
    args: RunAppArgs<'_, H>,
) -> Result<()> {
    let RunAppArgs {
        runner,
        session_id,
        db,
        event_rx,
        input_rx,
        cli_config,
        initial_theme,
        initial_selection,
        catalog,
        mock_mode,
        shadow_mode,
        legacy_mode,
    } = args;

    let mut state = UiState::new(Arc::new(
        builtin_registry(&catalog).map_err(|error| anyhow::anyhow!(error))?,
    ));
    state.apply_config(
        Mode::from_label(&cli_config.ui.mode),
        UiLayout::from_label(&cli_config.ui.layout),
    );
    let mut active_theme = initial_selection;

    crossterm::terminal::enable_raw_mode()?;
    let mut terminal_events = crossterm::event::EventStream::new();
    let (initial_width, initial_height) = crossterm::terminal::size().unwrap_or((80, 24));
    let _ = state.reduce(UiEvent::Resize {
        width: initial_width,
        height: initial_height,
    });
    let (width, height) = state.size();
    let mut renderer = ActiveRenderer::new(initial_theme, width, height, legacy_mode, shadow_mode);
    renderer.render(&mut state, width, height)?;

    let (ui_tx, mut ui_rx) = mpsc::channel::<UiMessage>(128);
    let (control_tx, control_rx) = mpsc::channel::<control::UiCommand>(16);
    let _loop_task = spawn_agent_loop(
        mock_mode,
        Arc::clone(&runner),
        session_id,
        input_rx,
        control_tx,
    );
    spawn_message_bridge(event_rx, control_rx, ui_tx.clone());
    spawn_tick_source(ui_tx.clone());
    drop(ui_tx);

    let result = async {
        loop {
            let (needs_draw, outcome) = tokio::select! {
                Some(Ok(event)) = terminal_events.next() => {
                    handle_terminal_event(
                        event,
                        &mut state,
                        &runner,
                        db,
                        session_id,
                        &mut renderer,
                        &mut active_theme,
                        &catalog,
                    ).await?
                }
                Some(message) = ui_rx.recv() => {
                    handle_ui_message(
                        message,
                        &mut state,
                        &runner,
                        db,
                        session_id,
                        &mut renderer,
                        &mut active_theme,
                        &catalog,
                    ).await?
                }
                else => break,
            };

            if outcome == ExecutionOutcome::Quit {
                break;
            }
            if needs_draw {
                let (width, height) = state.size();
                renderer.render(&mut state, width, height)?;
            }
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;

    crossterm::terminal::disable_raw_mode()?;
    result
}

fn spawn_agent_loop<H: HistoryStore + Send + Sync + 'static>(
    mock_mode: Option<mock::MockMode>,
    runner: Arc<AgentRunner<H>>,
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

fn spawn_message_bridge(
    mut event_rx: mpsc::Receiver<AgentEvent>,
    mut control_rx: mpsc::Receiver<control::UiCommand>,
    ui_tx: mpsc::Sender<UiMessage>,
) {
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
                else => break,
            }
        }
    });
}

fn spawn_tick_source(ui_tx: mpsc::Sender<UiMessage>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(TICK_INTERVAL);
        loop {
            interval.tick().await;
            if ui_tx.send(UiMessage::Tick).await.is_err() {
                break;
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
async fn handle_terminal_event<H: HistoryStore + Send + Sync + 'static>(
    event: crossterm::event::Event,
    state: &mut UiState,
    runner: &Arc<AgentRunner<H>>,
    db: &Arc<SqliteStore>,
    session_id: &str,
    renderer: &mut ActiveRenderer,
    active_theme: &mut ThemeSelection,
    catalog: &ThemeCatalog,
) -> Result<(bool, ExecutionOutcome)> {
    match event {
        crossterm::event::Event::Key(key) if key.kind == crossterm::event::KeyEventKind::Press => {
            let effects = state.reduce(UiEvent::Key(translate_key(key)));
            execute_effects(
                effects,
                PromptDispatch::SubmitToRunner,
                state,
                runner,
                db,
                session_id,
                renderer,
                active_theme,
                catalog,
            )
            .await
            .map(|outcome| (true, outcome))
        }
        crossterm::event::Event::Resize(width, height) => {
            let _ = state.reduce(UiEvent::Resize { width, height });
            renderer.on_resize(width, height);
            Ok((true, ExecutionOutcome::Continue))
        }
        _ => Ok((false, ExecutionOutcome::Continue)),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_ui_message<H: HistoryStore + Send + Sync + 'static>(
    message: UiMessage,
    state: &mut UiState,
    runner: &Arc<AgentRunner<H>>,
    db: &Arc<SqliteStore>,
    session_id: &str,
    renderer: &mut ActiveRenderer,
    active_theme: &mut ThemeSelection,
    catalog: &ThemeCatalog,
) -> Result<(bool, ExecutionOutcome)> {
    let (effects, dispatch, needs_draw) = match message {
        UiMessage::Agent(event) => (
            state.reduce(UiEvent::Agent(event)),
            PromptDispatch::SubmitToRunner,
            true,
        ),
        UiMessage::Command(control_command) => {
            let command = UiCommand::from(control_command);
            let dispatch = match &command {
                UiCommand::Prompt { dispatch, .. } => *dispatch,
                _ => PromptDispatch::SubmitToRunner,
            };
            (state.reduce(UiEvent::Command(command)), dispatch, true)
        }
        UiMessage::Tick => {
            let busy = state.screen().is_busy();
            let _ = state.reduce(UiEvent::Tick);
            (Vec::new(), PromptDispatch::SubmitToRunner, busy)
        }
    };

    execute_effects(
        effects,
        dispatch,
        state,
        runner,
        db,
        session_id,
        renderer,
        active_theme,
        catalog,
    )
    .await
    .map(|outcome| (needs_draw, outcome))
}

#[allow(clippy::too_many_arguments)]
async fn execute_effects<H: HistoryStore + Send + Sync + 'static>(
    effects: Vec<crate::ui::contract::UiEffect>,
    dispatch: PromptDispatch,
    state: &UiState,
    runner: &Arc<AgentRunner<H>>,
    db: &Arc<SqliteStore>,
    session_id: &str,
    renderer: &mut ActiveRenderer,
    active_theme: &mut ThemeSelection,
    catalog: &ThemeCatalog,
) -> Result<ExecutionOutcome> {
    let mut context = ExecuteContext::new(runner, db, session_id, renderer, active_theme, catalog);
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
    match key.code {
        KeyCode::Char('c') if key.modifiers.contains(control) => Key::Ctrl('c'),
        KeyCode::Char('t') if key.modifiers.contains(control) => Key::Ctrl('t'),
        KeyCode::Char('l') if key.modifiers.contains(control) => Key::Ctrl('l'),
        KeyCode::Char('o') if key.modifiers.contains(control) => Key::Ctrl('o'),
        KeyCode::Char(character) => Key::Char(character),
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Enter => Key::Enter,
        KeyCode::Esc => Key::Esc,
        KeyCode::Tab => Key::Tab,
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::Left => Key::Left,
        KeyCode::Right => Key::Right,
        _ => Key::Noop,
    }
}
