pub(crate) mod app;
pub(crate) mod config;
pub(crate) mod control;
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

/// Apply persisted mode/layout from config onto a fresh screen, falling back
/// to the screen defaults for unknown/blank values.
fn apply_ui_config(screen: &mut ui::model::Screen, config: &CliConfig) {
    if let Some(mode) = ui::model::Mode::from_label(&config.ui.mode) {
        screen.mode = mode;
    }
    if let Some(layout) = ui::model::UiLayout::from_label(&config.ui.layout) {
        screen.layout = layout;
    }
}

/// Write the current screen mode/layout and theme back to pluto.toml
/// (best-effort: persistence failures are logged, not fatal — the toggle still
/// applied).
fn persist_ui_config(screen: &ui::model::Screen, theme_name: &str) {
    if let Err(error) = CliConfig::persist_ui(
        "pluto.toml",
        screen.mode.label(),
        screen.layout.label(),
        theme_name,
    ) {
        tracing::warn!(%error, "failed to persist UI config");
    }
}

/// Intercept UI slash commands in the Enter handler before they can reach the
/// agent or the history db. Returns `true` when the input was a consumed UI
/// command (the input is cleared and no prompt is submitted).
///
/// Recognized commands: `/expand` (expand the most recent truncated tool) and
/// `/expand <n>` (expand the n-th truncated tool). A recognized command is
/// always consumed — even when it is a silent no-op (`expand_*` returned
/// `false` because nothing was truncated) — so it never leaks to the LLM.
/// Unknown commands (including `/expand` with a non-numeric argument) fall
/// through to a normal submit: the interactive prompt must keep working.
fn handle_slash_command(screen: &mut ui::model::Screen) -> bool {
    if !screen.input.trim_start().starts_with('/') {
        return false;
    }
    let trimmed = screen.input.trim();
    let recognized = match trimmed {
        "/expand" => true,
        _ => trimmed
            .strip_prefix("/expand ")
            .and_then(|rest| rest.trim().parse::<usize>().ok())
            .is_some(),
    };
    if !recognized {
        return false;
    }
    match trimmed {
        "/expand" => {
            screen.expand_latest_tool();
        }
        _ => {
            let n = trimmed
                .strip_prefix("/expand ")
                .and_then(|rest| rest.trim().parse::<usize>().ok())
                .expect("recognized means a valid ordinal");
            screen.expand_tool(n);
        }
    }
    screen.input.clear();
    // The input no longer starts with `/`; stay consistent with the
    // "palette open iff input starts with `/`" invariant (a stale palette
    // would render "no matching command" above the empty input).
    screen.palette_dismiss();
    true
}

enum UiMsg {
    Agent(AgentEvent),
    Command(control::UiCommand),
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

    run_app(RunAppArgs {
        app,
        runner,
        session_id: &session_id,
        db: &db,
        event_rx,
        input_rx,
        cli_config: &cli_config,
        mock_mode,
    })
    .await
}

/// Bundled dependencies for `run_app`, grouped to keep the UI-loop entry
/// signature narrow (clippy::too-many-arguments). Plain transport struct.
struct RunAppArgs<'a, H: HistoryStore + Send + Sync + 'static> {
    app: app::App,
    runner: Arc<AgentRunner<H>>,
    session_id: &'a str,
    db: &'a Arc<SqliteStore>,
    event_rx: mpsc::Receiver<AgentEvent>,
    input_rx: mpsc::Receiver<pluto_engine::agent::AgentInput>,
    cli_config: &'a CliConfig,
    mock_mode: Option<mock::MockMode>,
}

async fn run_app<H: HistoryStore + Send + Sync + 'static>(args: RunAppArgs<'_, H>) -> Result<()> {
    let RunAppArgs {
        mut app,
        runner,
        session_id,
        db,
        mut event_rx,
        input_rx,
        cli_config,
        mock_mode,
    } = args;
    let theme = Theme::from(&cli_config.theme);
    let mut renderer = ui::Renderer::new(theme);
    let mut screen = ui::model::Screen::new();
    apply_ui_config(&mut screen, cli_config);
    let mut theme_name = cli_config.theme.name.clone();

    crossterm::terminal::enable_raw_mode()?;
    let mut crossterm_events = crossterm::event::EventStream::new();
    let (width, height) = crossterm::terminal::size().unwrap_or((80, 24));
    renderer.draw(&mut screen, width, height)?;

    let (ui_tx, mut ui_rx) = mpsc::channel::<UiMsg>(128);
    let (control_tx, mut control_rx) = mpsc::channel::<control::UiCommand>(16);

    // Spawn the long-lived actor loop once at startup. The real engine's
    // `run_loop` is spawned directly here; all mock modes collapse to a
    // single `mock::spawn` seam. Fixture playback uses the same runner APIs
    // as the interactive mock; only its input source differs.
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
        Some(mode) => mock::spawn(mode, Arc::clone(&runner), input_rx, control_tx),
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
                    if bridge_ui_tx.send(UiMsg::Command(control)).await.is_err() {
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
        // Cached terminal size: read once, refresh only on `Resize`. Avoids an
        // `ioctl` syscall + full relayout on every keystroke (the renderer is
        // size-agnostic; width/height only change on an actual resize event).
        let mut size = crossterm::terminal::size().unwrap_or((80, 24));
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
                                crossterm::event::KeyCode::Char('t')
                                    if key.modifiers.contains(crossterm::event::KeyModifiers::CONTROL) => {
                                        screen.toggle_mode();
                                        persist_ui_config(&screen, &theme_name);
                                        needs_draw = true;
                                    }
                                crossterm::event::KeyCode::Char('l')
                                    if key.modifiers.contains(crossterm::event::KeyModifiers::CONTROL) => {
                                        screen.cycle_layout();
                                        persist_ui_config(&screen, &theme_name);
                                        needs_draw = true;
                                    }
                                crossterm::event::KeyCode::Char('o')
                                    if key.modifiers.contains(crossterm::event::KeyModifiers::CONTROL) => {
                                        // Expand the most recent truncated tool output by
                                        // cementing a new block. Silent no-op when nothing
                                        // is truncated.
                                        if screen.expand_latest_tool() {
                                            needs_draw = true;
                                        }
                                    }
                                crossterm::event::KeyCode::Up => {
                                    if screen.palette().is_some() {
                                        screen.palette_up();
                                        needs_draw = true;
                                    }
                                }
                                crossterm::event::KeyCode::Down => {
                                    if screen.palette().is_some() {
                                        screen.palette_down();
                                        needs_draw = true;
                                    }
                                }
                                crossterm::event::KeyCode::Esc => {
                                    if screen.palette().is_some() {
                                        screen.palette_dismiss();
                                        needs_draw = true;
                                    }
                                }
                                crossterm::event::KeyCode::Tab => {
                                    // Complete the selected command into the
                                    // input (`/name `), closing the palette so
                                    // a later Enter parses the full command.
                                    if screen.palette().is_some()
                                        && let Some(command) =
                                            screen.palette_selected_command()
                                    {
                                        screen.input = format!("/{} ", command.name);
                                        screen.palette_dismiss();
                                        needs_draw = true;
                                    }
                                }
                                crossterm::event::KeyCode::Enter => {
                                    // Slash-command palette: resolve a selection
                                    // or a raw command. Consumed locally — never
                                    // reaches the LLM or the history db.
                                    if let Some(effect) = screen.execute_selected_or_input() {
                                        screen.input.clear();
                                        screen.palette_dismiss();
                                        match effect {
                                            ui::model::CommandEffect::SetLayout(_) => {
                                                if screen.apply_effect(&effect) {
                                                    persist_ui_config(&screen, &theme_name);
                                                }
                                            }
                                            ui::model::CommandEffect::SetTheme(name) => {
                                                renderer.set_theme(Theme::by_name(name));
                                                theme_name = name.to_string();
                                                persist_ui_config(&screen, &theme_name);
                                            }
                                        }
                                        needs_draw = true;
                                    } else if handle_slash_command(&mut screen) {
                                        needs_draw = true;
                                    } else if let Some(input) = screen.submit_input() {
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
                        crossterm::event::Event::Resize(w, h) => {
                            size = (w, h);
                            needs_draw = true;
                        }
                        _ => {}
                    }
                }
                Some(message) = ui_rx.recv() => {
                    match message {
                        UiMsg::Agent(event) => {
                            screen.on_event(event);
                            needs_draw = true;
                        }
                        UiMsg::Command(control::UiCommand::Prompt(input)) => {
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
                        UiMsg::Command(control::UiCommand::Cancel) => {
                            screen.cancel();
                            needs_draw = true;
                        }
                        UiMsg::Command(control::UiCommand::Quit) => {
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
                let (width, height) = size;
                renderer.draw(&mut screen, width, height)?;
            }
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;

    crossterm::terminal::disable_raw_mode()?;
    result
}
