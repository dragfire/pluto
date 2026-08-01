pub(crate) mod app;
pub(crate) mod config;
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
use pluto_engine::agent::{Agent, AgentRunner, AgentEvent, AgentSpec, ToolFilter};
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
    let app = App::new(session_id.clone());

    run_app(app, runner, &session_id, &db, &mut event_rx, input_rx, &cli_config).await
}

async fn run_app<H: HistoryStore + Send + Sync + 'static>(
    mut app: app::App,
    runner: Arc<AgentRunner<H>>,
    session_id: &str,
    db: &Arc<SqliteStore>,
    event_rx: &mut mpsc::Receiver<AgentEvent>,
    input_rx: mpsc::Receiver<pluto_engine::agent::AgentInput>,
    cli_config: &CliConfig,
) -> Result<()> {
    let theme = Theme::from(&cli_config.theme);
    let mut renderer = ui::Renderer::new(theme);

    crossterm::terminal::enable_raw_mode()?;
    let mut crossterm_events = crossterm::event::EventStream::new();
    renderer.draw(&app)?;

    // Spawn the long-lived actor loop once at startup.
    let session_id_owned = session_id.to_string();
    let runner_for_loop = Arc::clone(&runner);
    let runner_for_err = Arc::clone(&runner);
    let loop_task = tokio::spawn(async move {
        let result = runner_for_loop.run_loop(&session_id_owned, input_rx).await;
        if let Err(e) = result {
            let _ = runner_for_err.emit(AgentEvent::Error(e.to_string())).await;
        }
    });
    app.agent_task = Some(loop_task.abort_handle());

    loop {
        let mut needs_draw = false;

        tokio::select! {
            Some(Ok(event)) = crossterm_events.next() => {
                if let crossterm::event::Event::Key(key) = event {
                    if key.kind != crossterm::event::KeyEventKind::Press { continue; }
                    match key.code {
                        crossterm::event::KeyCode::Char('c') if key.modifiers.contains(crossterm::event::KeyModifiers::CONTROL) => {
                            // Send CancelRequested to the actor loop via the
                            // public API. The loop fires the CancellationToken
                            // / aborts tool handles and transitions to Idle.
                            // The task abort in cancel_or_quit() is a forced
                            // fallback for when the run_loop itself is wedged.
                            let _ = runner.cancel().await;
                            app.cancel_or_quit();
                            if app.should_quit { break; }
                        }
                        crossterm::event::KeyCode::Enter => {
                            if let Some(input) = app.submit_input() {
                                renderer.cement_input()?;
                                db.save_message(
                                    session_id,
                                    pluto_engine::store::Message {
                                        role: pluto_engine::store::Role::User,
                                        content: input.clone(),
                                        tool_call_id: None,
                                    },
                                ).await?;
                                // Drive the FSM via the public prompt() API.
                                // No direct db.update_state — the run_loop
                                // owns state transitions now.
                                let _ = runner.prompt(input).await;
                            }
                        }
                        crossterm::event::KeyCode::Char(c) => app.push_char(c),
                        crossterm::event::KeyCode::Backspace => app.pop_char(),
                        _ => {}
                    }
                    needs_draw = true;
                }
            }
            Some(event) = event_rx.recv() => {
                if let Some(finalized) = app.handle_event(event) {
                    renderer.print_finalized(finalized)?;
                }
                needs_draw = true;
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(80)) => {
                if matches!(app.phase, app::AgentPhase::Thinking | app::AgentPhase::ToolRunning { .. }) {
                    renderer.tick();
                    needs_draw = true;
                }
            }
        }

        if needs_draw {
            renderer.draw(&app)?;
        }
    }

    crossterm::terminal::disable_raw_mode()?;
    Ok(())
}
