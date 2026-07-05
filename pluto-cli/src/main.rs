pub(crate) mod app;
pub(crate) mod config;
pub(crate) mod theme;
pub(crate) mod ui;

use futures::StreamExt;
use ratatui::Terminal;
use ratatui::prelude::Backend;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use std::{env, fs, hint};
use tokio::sync::mpsc;

use anyhow::Result;
use dotenvy::dotenv;
use repomap::RepoMap;
use tracing_appender::non_blocking::WorkerGuard;

use tracing_subscriber::fmt::format::FmtSpan;
use pluto_engine::agent::{Agent, AgentEvent, AgentState};
use pluto_engine::config::EngineConfig;
use pluto_engine::providers;
use pluto_engine::store::{HistoryStore, Message, Role, SqliteStore};
use pluto_engine::tools::{self, ExecutionContext};

use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::app::App;
use crate::config::CliConfig;
use crate::theme::Theme;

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
    let enable_console = std::env::args().any(|arg| arg == "--verbose");
    let project_dirs = directories::ProjectDirs::from("", "", "pluto")
        .expect("Failed to determine application directories");
    let data_dir = project_dirs.data_dir();
    let config = EngineConfig::load("pluto.toml").expect("pluto.toml failed to load");
    let log_level_filter = config.log_level.as_deref().unwrap_or("pluto=debug");
    let _guard = init_tracing(data_dir.join("logs"), log_level_filter, enable_console);

    let db_path = env::current_dir()?.join("pluto.db");

    let db = Arc::new(SqliteStore::connect(db_path.to_str().unwrap()).await?);

    let llm_providers = providers::build_registry(&config.providers).await?;
    let tools_reg = tools::build_registry(&config.tools);

    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<AgentEvent>(1024);
    let agent = Arc::new(Agent {
        history_store: db.clone(),
        llm_providers,
        active_provider_id: config.agent.active_provider.clone(),
        tools: tools_reg,
        execution_context: ExecutionContext::new(env::current_dir()?),
        event_tx,
    });

    let session_id = uuid::Uuid::new_v4().to_string();
    // add_repomap(db.clone(), &session_id).await?;
    crossterm::terminal::enable_raw_mode()?;
    crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture)?;
    let mut terminal = ratatui::init();
    let cli_config = CliConfig::load("pluto.toml").unwrap_or_default();
    let theme = Theme::from(&cli_config.theme);
    let app = App::new(session_id.clone(), theme);

    let result = run_app(&mut terminal, app, agent, &session_id, &db, &mut event_rx).await;

    ratatui::restore();
    crossterm::execute!(std::io::stdout(), crossterm::event::DisableMouseCapture)?;
    crossterm::terminal::disable_raw_mode()?;
    result
}

async fn run_app<H: HistoryStore + Send + Sync + 'static, B: Backend>(
    terminal: &mut Terminal<B>,
    mut app: app::App,
    agent: Arc<Agent<H>>,
    session_id: &str,
    db: &Arc<SqliteStore>,
    event_rx: &mut mpsc::Receiver<AgentEvent>,
) -> Result<()>
where
    <B as Backend>::Error: Send + Sync + 'static,
{
    let mut crossterm_events = crossterm::event::EventStream::new();

    loop {
        terminal.draw(|frame| ui::render(frame, &mut app))?;

        tokio::select! {
            // Branch 1: terminal keypresses
            Some(Ok(event)) = crossterm_events.next() => {
                match event {
                    crossterm::event::Event::Key(key) => {
                        if key.kind != crossterm::event::KeyEventKind::Press {
                            continue;
                        }

                        match key.code {
                            crossterm::event::KeyCode::Char('c')
                                if key.modifiers.contains(crossterm::event::KeyModifiers::CONTROL) =>
                            {
                                app.cancel_or_quit();
                            }

                            crossterm::event::KeyCode::Enter => {
                                if let Some(input) = app.submit_input() {
                                    db.save_message(
                                        session_id,
                                        Message {
                                            role: Role::User,
                                            content: input,
                                            tool_call_id: None,
                                        },
                                    )
                                    .await?;

                                    db.update_state(session_id, AgentState::Thinking).await?;

                                    let agent_clone = Arc::clone(&agent);
                                    let session_id_clone = session_id.to_string();

                                    let task = tokio::spawn(async move {
                                        if let Err(e) = agent_clone.run_loop(&session_id_clone).await {
                                            tracing::error!(error = %e, "run_loop failed");
                                            let _ = agent_clone
                                                .emit(AgentEvent::Error(e.to_string()))
                                                .await;
                                        }
                                    });
                                    app.agent_task = Some(task.abort_handle());
                                }
                            }

                            crossterm::event::KeyCode::Char(c) => {
                                app.push_char(c);
                            }

                            crossterm::event::KeyCode::Backspace => {
                                app.pop_char();
                            }

                            crossterm::event::KeyCode::PageUp => {
                                app.scroll_up(10);
                            }

                            crossterm::event::KeyCode::PageDown => {
                                app.scroll_down(10);
                            }

                            crossterm::event::KeyCode::Up => {
                                app.scroll_up(1);
                            }

                            crossterm::event::KeyCode::Down => {
                                app.scroll_down(1);
                            }

                            _ => {}
                        }
                    }

                    crossterm::event::Event::Mouse(mouse) => {
                        match mouse.kind {
                            crossterm::event::MouseEventKind::ScrollUp => {
                                app.scroll_up(3);
                            }
                            crossterm::event::MouseEventKind::ScrollDown => {
                                app.scroll_down(3);
                            }
                            _ => {}
                        }
                    }

                    // Ratatui handles resize on next draw — no action needed
                    crossterm::event::Event::Resize(_, _) => {}

                    _ => {}
                }
            }

            // Branch 2: agent events from the engine
            Some(event) = event_rx.recv() => {
                app.handle_event(event);
            }
             _ = tokio::time::sleep(Duration::from_millis(80)) => {
            app.tick();  // only redraws when Thinking/ToolRunning
        }

        }

        if app.should_quit() {
            break;
        }
    }

    Ok(())
}
