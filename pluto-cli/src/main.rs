pub(crate) mod app;
pub(crate) mod config;
pub(crate) mod mock;
pub(crate) mod theme;
pub(crate) mod ui;

use futures::StreamExt;
use std::path::Path;
use std::sync::Arc;
use std::{env, fs};
use tokio::sync::mpsc;

use anyhow::Result;
use dotenvy::dotenv;
use repomap::RepoMap;
use tracing_appender::non_blocking::WorkerGuard;

use tracing_subscriber::fmt::format::FmtSpan;
use pluto_engine::agent::{Agent, AgentEvent, AgentRunner, AgentSpec, ToolFilter};
use pluto_engine::config::EngineConfig;
use pluto_engine::providers;
use pluto_engine::store::{HistoryStore, Message, Role, SqliteStore};
use pluto_engine::tools::{self, ExecutionContext};

use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::config::CliConfig;
use crate::theme::Theme;

enum UiMsg {
    Agent(AgentEvent),
    Mock(mock::PlaybackControl),
    Tick,
}

fn init_tracing(logs_dir: impl AsRef<Path>, filter: &str, enable_console: bool) -> WorkerGuard {
    let logs_dir_path = logs_dir.as_ref();
    fs::create_dir_all(logs_dir_path).expect("Failed to create log directory");
    let file_appender = tracing_appender::rolling::never(logs_dir_path, "pluto.log");
    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);

    let file_layer = tracing_subscriber::fmt::layer()
        .with_writer(non_blocking)
        .with_ansi(false);

    let console_layer = if enable_console {
        Some(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_ansi(true)
                .compact()
                .with_target(false)
                .with_span_events(FmtSpan::CLOSE),
        )
    } else {
        None
    };

    tracing_subscriber::registry()
        .with(file_layer)
        .with(console_layer)
        .with(tracing_subscriber::EnvFilter::new(filter))
        .init();

    guard
}

async fn _add_repomap(db: Arc<dyn HistoryStore>, session_id: &str) -> Result<()> {
    tracing::info!("Assembling the context map. Please wait...");

    let llm_context = RepoMap::new(".").assemble();

    db.save_message(
        session_id,
        Message {
            role: Role::System,
            content: format!(
                "You are an expert software engineer. Here is the repository map:\n{}",
                llm_context
            ),
            tool_call_id: None,
        },
    )
    .await?;

    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenv().ok();
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let enable_console = args.iter().any(|arg| arg == "--verbose");
    // `--mock`: skip providers and the on-disk DB, and drive the UI from a
    // scripted mock engine (see mock.rs) instead of the real FSM run_loop.
    // For TUI development while the engine is still todo!() scaffolding.
    let mock_mode = mock::parse_mode(&args)?;
    let project_dirs = directories::ProjectDirs::from("", "", "pluto")
        .expect("Failed to determine application directories");
    let data_dir = project_dirs.data_dir();
    let config = EngineConfig::load("pluto.toml").expect("pluto.toml failed to load");
    let log_level_filter = config.log_level.as_deref().unwrap_or("pluto=debug");
    let _guard = init_tracing(data_dir.join("logs"), log_level_filter, enable_console);

    let db = if mock_mode.is_some() {
        // In-memory store: Enter still saves the user message, but nothing
        // touches pluto.db.
        Arc::new(SqliteStore::connect(":memory:").await?)
    } else {
        let db_path = env::current_dir()?.join("pluto.db");
        Arc::new(SqliteStore::connect(db_path.to_str().unwrap()).await?)
    };

    let llm_providers = if mock_mode.is_some() {
        // Empty registry — the mock engine never touches providers, and this
        // avoids requiring API keys for UI work.
        providers::LlmProviderRegistry::new()
    } else {
        providers::build_registry(&config.providers).await?
    };
    let tools_reg = tools::build_registry(&config.tools);

    let (event_tx, event_rx) = tokio::sync::mpsc::channel::<AgentEvent>(1024);
    let (input_tx, input_rx) = tokio::sync::mpsc::channel(256);

    // Resolve the agent spec: use the built-in "build" reserved agent.
    // TODO: support selecting from config.agents by name (config.agent.active).
    let spec: Arc<dyn Agent> = Arc::new(AgentSpec {
        name: "build".to_string(),
        provider: config.agent.active_provider.clone(),
        system_prompt: "You are an expert software engineer.".to_string(),
        tools: ToolFilter::All,
        max_turns: 80,
    });

    let runner = Arc::new(AgentRunner::new(
        db.clone(),
        llm_providers,
        tools_reg,
        ExecutionContext::new(env::current_dir()?),
        event_tx,
        input_tx,
        spec,
    ));

    let session_id = uuid::Uuid::new_v4().to_string();

    let cli_config = CliConfig::load("pluto.toml").unwrap_or_default();
    let app = app::App::new();

    run_app(
        app,
        runner,
        &session_id,
        &db,
        event_rx,
        input_rx,
        &cli_config,
        mock_mode,
    )
    .await
}

async fn run_app<H: HistoryStore + Send + Sync + 'static>(
    mut app: app::App,
    runner: Arc<AgentRunner<H>>,
    session_id: &str,
    db: &Arc<SqliteStore>,
    mut event_rx: mpsc::Receiver<AgentEvent>,
    input_rx: mpsc::Receiver<pluto_engine::agent::AgentInput>,
    cli_config: &CliConfig,
    mock_mode: Option<mock::MockMode>,
) -> Result<()> {
    let theme = Theme::from(&cli_config.theme);
    let mut renderer = ui::Renderer::new(theme);
    let mut screen = ui::model::Screen::new();

    crossterm::terminal::enable_raw_mode()?;
    let mut crossterm_events = crossterm::event::EventStream::new();
    let (width, height) = crossterm::terminal::size().unwrap_or((80, 24));
    renderer.draw(&mut screen, width, height)?;

    let (ui_tx, mut ui_rx) = mpsc::channel::<UiMsg>(128);
    let (control_tx, mut control_rx) = mpsc::channel::<mock::PlaybackControl>(16);

    // Spawn the long-lived actor loop once at startup. Fixture playback uses
    // the same runner APIs as the interactive mock; only its input source
    // differs.
    let _loop_task = match mock_mode {
        None => {
            drop(control_tx);
            let session_id_owned = session_id.to_string();
            let runner_for_loop = Arc::clone(&runner);
            let runner_for_err = Arc::clone(&runner);
            tokio::spawn(async move {
                let result = runner_for_loop.run_loop(&session_id_owned, input_rx).await;
                if let Err(e) = result {
                    let _ = runner_for_err.emit(AgentEvent::Error(e.to_string())).await;
                }
            })
        }
        Some(mock::MockMode::BuiltIn) => {
            drop(control_tx);
            let runner_for_mock = Arc::clone(&runner);
            tokio::spawn(async move {
                mock::mock_engine(runner_for_mock, input_rx).await;
            })
        }
        Some(mock::MockMode::Fixture(path)) => {
            let runner_for_fixture = Arc::clone(&runner);
            tokio::spawn(async move {
                mock::fixture_engine(runner_for_fixture, path, input_rx, control_tx).await;
            })
        }
        Some(mock::MockMode::Playback(path)) => {
            let runner_for_playback = Arc::clone(&runner);
            tokio::spawn(async move {
                mock::playback_fixture(runner_for_playback, path, input_rx, control_tx).await;
            })
        }
        Some(mock::MockMode::PlaybackAll) => {
            let runner_for_all = Arc::clone(&runner);
            tokio::spawn(async move {
                mock::playback_all_fixtures(runner_for_all, input_rx, control_tx).await;
            })
        }
    };

    let bridge_ui_tx = ui_tx.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                Some(event) = event_rx.recv() => {
                    if bridge_ui_tx.send(UiMsg::Agent(event)).await.is_err() {
                        break;
                    }
                }
                Some(control) = control_rx.recv() => {
                    // A playback control is sent only after its preceding
                    // runner event has been accepted by event_tx. Drain any
                    // already-queued events before forwarding the control so
                    // auto-quit cannot skip the fixture's final render.
                    while let Ok(event) = event_rx.try_recv() {
                        if bridge_ui_tx.send(UiMsg::Agent(event)).await.is_err() {
                            return;
                        }
                    }
                    if bridge_ui_tx.send(UiMsg::Mock(control)).await.is_err() {
                        break;
                    }
                }
                else => break,
            }
        }
    });
    let tick_ui_tx = ui_tx.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(80));
        loop {
            interval.tick().await;
            if tick_ui_tx.send(UiMsg::Tick).await.is_err() {
                break;
            }
        }
    });
    drop(ui_tx);

    let result = async {
        loop {
            let mut needs_draw = false;

            tokio::select! {
                Some(Ok(event)) = crossterm_events.next() => {
                    match event {
                        crossterm::event::Event::Key(key) => {
                            if key.kind != crossterm::event::KeyEventKind::Press {
                                continue;
                            }
                            match key.code {
                                crossterm::event::KeyCode::Char('c')
                                    if key.modifiers.contains(crossterm::event::KeyModifiers::CONTROL) => {
                                        if screen.is_busy() {
                                            runner.cancel().await?;
                                            screen.cancel();
                                            needs_draw = true;
                                        } else {
                                            app.should_quit = true;
                                        }
                                    }
                                crossterm::event::KeyCode::Enter => {
                                    if let Some(input) = screen.submit_input() {
                                        db.save_message(
                                            session_id,
                                            Message {
                                                role: Role::User,
                                                content: input.clone(),
                                                tool_call_id: None,
                                            },
                                        ).await?;
                                        runner.prompt(input).await?;
                                        needs_draw = true;
                                    }
                                }
                                crossterm::event::KeyCode::Char(character) => {
                                    screen.push_char(character);
                                    needs_draw = true;
                                }
                                crossterm::event::KeyCode::Backspace => {
                                    screen.pop_char();
                                    needs_draw = true;
                                }
                                _ => {}
                            }
                        }
                        crossterm::event::Event::Resize(_, _) => needs_draw = true,
                        _ => {}
                    }
                }
                Some(message) = ui_rx.recv() => {
                    match message {
                        UiMsg::Agent(event) => {
                            screen.on_event(event);
                            needs_draw = true;
                        }
                        UiMsg::Mock(mock::PlaybackControl::Prompt(input)) => {
                            screen.input = input.clone();
                            screen.submit_input();
                            db.save_message(
                                session_id,
                                Message {
                                    role: Role::User,
                                    content: input,
                                    tool_call_id: None,
                                },
                            ).await?;
                            needs_draw = true;
                        }
                        UiMsg::Mock(mock::PlaybackControl::Cancel) => {
                            screen.cancel();
                            needs_draw = true;
                        }
                        UiMsg::Mock(mock::PlaybackControl::Quit) => {
                            app.should_quit = true;
                        }
                        UiMsg::Tick => {
                            if screen.is_busy() {
                                screen.tick();
                                needs_draw = true;
                            }
                        }
                    }
                }
                else => break,
            }

            if app.should_quit {
                break;
            }

            if needs_draw {
                let (width, height) = crossterm::terminal::size().unwrap_or((80, 24));
                renderer.draw(&mut screen, width, height)?;
            }
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;

    crossterm::terminal::disable_raw_mode()?;
    result
}
