use futures::StreamExt;
use std::path::Path;
use std::sync::Arc;
use std::{env, fs};
use tokio::sync::mpsc;

use anyhow::Result;
use dotenvy::dotenv;
use repomap::RepoMap;
use termimad::MadSkin;
use tracing_appender::non_blocking::WorkerGuard;

use tracing_subscriber::fmt::format::FmtSpan;
use pluto_engine::agent::{Agent, AgentEvent, AgentRunner, AgentSpec, ToolFilter};
use pluto_engine::config::EngineConfig;
use pluto_engine::providers;
use pluto_engine::store::{HistoryStore, Message, Role, SqliteStore};
use pluto_engine::tools::{self, ExecutionContext};

use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use pluto_cli::{app, control, mock, ui};

use pluto_cli::config::CliConfig;
use pluto_cli::theme::{
    Theme, ThemeCatalog, ThemeSelection, selection_from_config, theme_file_arg,
};
use pluto_cli::ui::Renderer;
use pluto_cli::ui::backend::CrosstermBackend;
use pluto_cli::ui::command::builtin_registry;
use pluto_cli::ui::contract::{
    Key, PromptDispatch, Reducer, TICK_INTERVAL, UiCommand, UiEffect, UiEvent,
};
use pluto_cli::ui::frame::FrameCompiler;
use pluto_cli::ui::geometry::Size;
use pluto_cli::ui::model::Screen;
use pluto_cli::ui::render::RenderFrame;
use pluto_cli::ui::shadow::ShadowController;
use pluto_cli::ui::state::UiState;
use pluto_cli::ui::term::{StdoutSink, TeeSink, VirtualTerminal};

/// Write the current screen mode/layout and theme back to pluto.toml
/// (best-effort: persistence failures are logged, not fatal — the toggle still
/// applied).
fn persist_ui_config(screen: &ui::model::Screen, selection: &ThemeSelection) {
    let ThemeSelection::Bundled(theme_name) = selection else {
        return;
    };
    if let Err(error) = CliConfig::persist_ui(
        "pluto.toml",
        screen.mode.label(),
        screen.layout.label(),
        theme_name,
    ) {
        tracing::warn!(%error, "failed to persist UI config");
    }
}

/// Whether runtime shadow mode is enabled: `--shadow-ui` flag or the
/// `PLUTO_UI_SHADOW` env var. Dev-only — the legacy renderer stays the live
/// oracle and the new pipeline only ever renders into an in-memory terminal.
fn shadow_mode_enabled(args: &[String]) -> bool {
    let flag = args.iter().any(|arg| arg == "--shadow-ui");
    let env = env::var("PLUTO_UI_SHADOW")
        .map(|value| {
            value == "1" || value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("on")
        })
        .unwrap_or(false);
    flag || env
}

/// Whether to retain the pre-framework renderer as an explicit rollback path.
/// The structured renderer is the default.
fn legacy_mode_enabled(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "--legacy-ui")
}

/// The active render pipeline. `New` is the production path; `Legacy` is an
/// explicit rollback. `Shadow` keeps legacy authoritative for stdout while
/// comparing it with the new pipeline in memory.
enum ActiveRenderer {
    New(Box<NewRenderer>),
    Legacy(Box<Renderer<StdoutSink>>),
    Shadow(Box<ShadowRenderer>),
}

struct NewRenderer {
    compiler: FrameCompiler,
    driver: crate::ui::shadow::NewDriver<CrosstermBackend<std::io::Stdout>>,
    previous: RenderFrame,
}

struct ShadowRenderer {
    renderer: Renderer<TeeSink>,
    controller: ShadowController,
}

impl ActiveRenderer {
    fn new(theme: Theme, width: u16, height: u16, legacy: bool, shadow: bool) -> Self {
        if shadow {
            let tee = TeeSink::new(StdoutSink::new(), VirtualTerminal::new(width, height));
            ActiveRenderer::Shadow(Box::new(ShadowRenderer {
                renderer: Renderer::with_sink(tee, theme.clone()),
                controller: ShadowController::new(theme, width, height),
            }))
        } else if legacy {
            ActiveRenderer::Legacy(Box::new(Renderer::with_sink(StdoutSink::new(), theme)))
        } else {
            ActiveRenderer::New(Box::new(NewRenderer {
                compiler: FrameCompiler::new(MadSkin::default(), theme),
                driver: crate::ui::shadow::NewDriver::new(CrosstermBackend::new()),
                previous: RenderFrame::default(),
            }))
        }
    }

    fn set_theme(&mut self, theme: Theme) {
        match self {
            ActiveRenderer::New(renderer) => renderer.compiler.set_theme(theme),
            ActiveRenderer::Legacy(renderer) => renderer.set_theme(theme),
            ActiveRenderer::Shadow(shadow) => {
                shadow.renderer.set_theme(theme.clone());
                shadow.controller.set_theme(theme);
            }
        }
    }

    /// Clear-and-repaint resize: both pipelines forget previous geometry so the
    /// next draw is a full redraw (the terminal reflowed; the legacy surgical
    /// path assumes its previous frame still matches the screen).
    fn on_resize(&mut self, width: u16, height: u16) {
        match self {
            ActiveRenderer::New(renderer) => renderer.previous = RenderFrame::default(),
            ActiveRenderer::Legacy(renderer) => renderer.reset_previous(),
            ActiveRenderer::Shadow(shadow) => {
                shadow.renderer.reset_previous();
                shadow
                    .renderer
                    .sink_mut()
                    .shadow_mut()
                    .resize(width, height);
                shadow.controller.on_resize(width, height);
            }
        }
    }

    /// Normalize/cement once, then emit through the selected pipeline. Shadow
    /// mode keeps legacy output authoritative; normal mode uses the new
    /// structured backend unless the explicit legacy fallback is selected.
    fn render(&mut self, state: &mut UiState, width: u16, height: u16) -> Result<()> {
        let frame = match self {
            ActiveRenderer::New(renderer) => {
                let normalized = state.render_frame(
                    renderer.compiler.skin(),
                    renderer.compiler.theme(),
                    width,
                    height,
                );
                let frame = renderer
                    .compiler
                    .compile_layout(normalized, Size::new(width, height));
                renderer.driver.render(&frame, &renderer.previous)?;
                renderer.previous = frame;
                return Ok(());
            }
            ActiveRenderer::Legacy(renderer) => {
                state.render_frame(renderer.skin(), renderer.theme(), width, height)
            }
            ActiveRenderer::Shadow(shadow) => state.render_frame(
                shadow.renderer.skin(),
                shadow.renderer.theme(),
                width,
                height,
            ),
        };
        match self {
            ActiveRenderer::New(_) => unreachable!("new renderer returns after rendering"),
            ActiveRenderer::Legacy(renderer) => renderer.draw_frame(frame, height)?,
            ActiveRenderer::Shadow(shadow) => {
                shadow.renderer.draw_frame(frame, height)?;
                shadow.controller.observe(
                    state.screen(),
                    Size::new(width, height),
                    shadow.renderer.sink().shadow(),
                    state.registry(),
                );
            }
        }
        Ok(())
    }
}

/// Bundled mutable dependencies for `execute_effect`, constructed per effect
/// batch so the event loop keeps `app`/`renderer`/`theme_name` borrowable
/// between effect execution and rendering. Plain transport struct.
struct ExecuteCtx<'a, H: HistoryStore + Send + Sync + 'static> {
    app: &'a mut app::App,
    runner: &'a Arc<AgentRunner<H>>,
    db: &'a Arc<SqliteStore>,
    session_id: &'a str,
    renderer: &'a mut ActiveRenderer,
    active_theme: &'a mut ThemeSelection,
    catalog: &'a ThemeCatalog,
}

/// Execute one `UiEffect` returned by the reducer. External side effects live
/// here and nowhere else; the reducer only mutates UI state. `dispatch` decides
/// whether `SubmitPrompt` also calls `runner.prompt` (direct user submit) or
/// only persists (bridge drivers pre-submit).
async fn execute_effect<H: HistoryStore + Send + Sync + 'static>(
    effect: UiEffect,
    dispatch: PromptDispatch,
    ctx: &mut ExecuteCtx<'_, H>,
    screen: &Screen,
) -> Result<()> {
    match effect {
        UiEffect::SubmitPrompt(text) => {
            ctx.db
                .save_message(
                    ctx.session_id,
                    Message {
                        role: Role::User,
                        content: text.clone(),
                        tool_call_id: None,
                    },
                )
                .await?;
            if dispatch == PromptDispatch::SubmitToRunner {
                ctx.runner.prompt(text).await?;
            }
        }
        UiEffect::CancelAgent => {
            ctx.runner.cancel().await?;
        }
        UiEffect::SetTheme { slug } => {
            if let Ok(loaded) = ctx.catalog.resolve(ThemeSelection::Bundled(slug.clone())) {
                ctx.renderer.set_theme(loaded.theme);
                *ctx.active_theme = ThemeSelection::Bundled(slug);
            } else {
                tracing::warn!("theme switch rejected");
            }
        }
        UiEffect::SetLayout(_) => {
            // Model already mutated by the reducer; nothing external to do.
        }
        UiEffect::PersistPreferences => {
            persist_ui_config(screen, ctx.active_theme);
        }
        UiEffect::Quit => {
            ctx.app.should_quit = true;
        }
    }
    Ok(())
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
    if args.iter().any(|arg| arg == "--profile-renderers") {
        ui::profile::run_renderer_comparison()?;
        return Ok(());
    }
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

    let catalog = ThemeCatalog::load(env::current_dir()?);
    let cli_config = match CliConfig::load("pluto.toml") {
        Ok(config) => config,
        Err(error) => {
            tracing::warn!(%error, "unable to load pluto.toml; using default theme");
            CliConfig::default()
        }
    };
    let (initial_theme, initial_selection) = match theme_file_arg(&args)? {
        Some(path) => {
            let loaded = Theme::load_file(&path)?;
            (loaded.theme, ThemeSelection::File(path))
        }
        None => {
            let selection = selection_from_config(&cli_config.theme, "pluto.toml");
            let resolution = (catalog.resolve(selection.clone()), selection);
            match resolution {
                (Ok(loaded), selection) => (loaded.theme, selection),
                (Err(error), _) => {
                    tracing::warn!(%error, "configured theme unavailable; falling back to kanagawa-wave");
                    match catalog.resolve(ThemeSelection::Bundled("kanagawa-wave".into())) {
                        Ok(loaded) => (
                            loaded.theme,
                            ThemeSelection::Bundled("kanagawa-wave".into()),
                        ),
                        Err(error) => {
                            tracing::warn!(%error, "bundled fallback unavailable; using hard-coded dark theme");
                            (
                                Theme::dark(),
                                ThemeSelection::Bundled("kanagawa-wave".into()),
                            )
                        }
                    }
                }
            }
        }
    };
    let app = app::App::new();

    run_app(RunAppArgs {
        app,
        runner,
        session_id: &session_id,
        db: &db,
        event_rx,
        input_rx,
        cli_config: &cli_config,
        initial_theme,
        initial_selection,
        catalog,
        mock_mode,
        shadow_mode: shadow_mode_enabled(&args),
        legacy_mode: legacy_mode_enabled(&args),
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
    initial_theme: Theme,
    initial_selection: ThemeSelection,
    catalog: ThemeCatalog,
    mock_mode: Option<mock::MockMode>,
    shadow_mode: bool,
    legacy_mode: bool,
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
        ui::model::Mode::from_label(&cli_config.ui.mode),
        ui::model::UiLayout::from_label(&cli_config.ui.layout),
    );
    let mut active_theme = initial_selection;
    let catalog = &catalog;

    crossterm::terminal::enable_raw_mode()?;
    let mut crossterm_events = crossterm::event::EventStream::new();
    // Seed the reducer with the real terminal size; UiState is the sole owner
    // of size, updated only by `UiEvent::Resize`.
    let (init_width, init_height) = crossterm::terminal::size().unwrap_or((80, 24));
    let _ = state.reduce(UiEvent::Resize {
        width: init_width,
        height: init_height,
    });
    let (width, height) = state.size();
    let mut renderer = ActiveRenderer::new(initial_theme, width, height, legacy_mode, shadow_mode);
    renderer.render(&mut state, width, height)?;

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
        let mut interval = tokio::time::interval(TICK_INTERVAL);
        loop {
            interval.tick().await;
            if tick_ui_tx.send(UiMsg::Tick).await.is_err() {
                break;
            }
        }
    });
    drop(ui_tx);

    let result = async {
        // Cached terminal size lives in UiState (sole owner), updated only by
        // `UiEvent::Resize` through the reducer; avoids a syscall + full
        // relayout on every keystroke (the renderer is size-agnostic; width and
        // height only change on an actual resize event).
        loop {
            let mut needs_draw = false;

            tokio::select! {
                Some(Ok(event)) = crossterm_events.next() => {
                    match event {
                        crossterm::event::Event::Key(key) => {
                            if key.kind != crossterm::event::KeyEventKind::Press {
                                continue;
                            }
                            let effects = state.reduce(UiEvent::Key(translate_key(key)));
                            let mut ctx = ExecuteCtx {
                                app: &mut app,
                                runner: &runner,
                                db,
                                session_id,
                                renderer: &mut renderer,
                                active_theme: &mut active_theme,
                                catalog,
                            };
                            for effect in effects {
                                execute_effect(
                                    effect,
                                    PromptDispatch::SubmitToRunner,
                                    &mut ctx,
                                    state.screen(),
                                )
                                .await?;
                            }
                            needs_draw = true;
                        }
                        crossterm::event::Event::Resize(w, h) => {
                            // Reducer records the new size; both renderers draw
                            // from the post-reduction state.
                            let _ = state.reduce(UiEvent::Resize { width: w, height: h });
                            // Clear-and-repaint: both pipelines forget their
                            // previous frame so the next draw is a full redraw.
                            renderer.on_resize(w, h);
                            needs_draw = true;
                        }
                        _ => {}
                    }
                }
                Some(message) = ui_rx.recv() => {
                    match message {
                        UiMsg::Agent(event) => {
                            // Sole mutation path: the reducer receives the event
                            // exactly once; both renderers below consume the
                            // post-reduction state (never a separate Screen).
                            let effects = state.reduce(UiEvent::Agent(event));
                            if !effects.is_empty() {
                                let mut ctx = ExecuteCtx {
                                    app: &mut app,
                                    runner: &runner,
                                    db,
                                    session_id,
                                    renderer: &mut renderer,
                                    active_theme: &mut active_theme,
                                    catalog,
                                };
                                for effect in effects {
                                    execute_effect(
                                        effect,
                                        PromptDispatch::SubmitToRunner,
                                        &mut ctx,
                                        state.screen(),
                                    )
                                    .await?;
                                }
                            }
                            needs_draw = true;
                        }
                        UiMsg::Command(control_command) => {
                            let command = UiCommand::from(control_command);
                            // Bridge drivers (the mock) pre-submit to the runner
                            // before sending the command; the executor must not
                            // double-submit. Direct key submits dispatch as
                            // SubmitToRunner instead.
                            let dispatch = match &command {
                                UiCommand::Prompt { dispatch, .. } => *dispatch,
                                _ => PromptDispatch::SubmitToRunner,
                            };
                            let effects = state.reduce(UiEvent::Command(command));
                            let mut ctx = ExecuteCtx {
                                app: &mut app,
                                runner: &runner,
                                db,
                                session_id,
                                renderer: &mut renderer,
                                active_theme: &mut active_theme,
                                catalog,
                            };
                            for effect in effects {
                                execute_effect(effect, dispatch, &mut ctx, state.screen())
                                    .await?;
                            }
                            needs_draw = true;
                        }
                        UiMsg::Tick => {
                            let busy = state.screen().is_busy();
                            let _ = state.reduce(UiEvent::Tick);
                            needs_draw = busy;
                        }
                    }
                }
                else => break,
            }

            if app.should_quit {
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
