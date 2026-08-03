use std::env;
use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use dotenvy::dotenv;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::fmt::format::FmtSpan;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use pluto_engine::agent::{Agent, AgentEvent, AgentRunner, AgentSpec, ToolFilter};
use pluto_engine::config::EngineConfig;
use pluto_engine::providers;
use pluto_engine::store::SqliteStore;
use pluto_engine::tools::{self, ExecutionContext};

use super::event_loop::{RunAppArgs, run_app};
use crate::config::CliConfig;
use crate::mock;
use crate::theme::{Theme, ThemeCatalog, ThemeSelection, selection_from_config, theme_file_arg};
use crate::ui;

pub async fn run() -> Result<()> {
    dotenv().ok();
    let args = env::args().skip(1).collect::<Vec<_>>();
    if args.iter().any(|arg| arg == "--profile-renderers") {
        ui::profile::run_renderer_comparison()?;
        return Ok(());
    }

    let enable_console = args.iter().any(|arg| arg == "--verbose");
    let mock_mode = mock::parse_mode(&args)?;
    let project_dirs = directories::ProjectDirs::from("", "", "pluto")
        .expect("Failed to determine application directories");
    let config = EngineConfig::load("pluto.toml").expect("pluto.toml failed to load");
    let log_level_filter = config.log_level.as_deref().unwrap_or("pluto=debug");
    let _guard = init_tracing(
        project_dirs.data_dir().join("logs"),
        log_level_filter,
        enable_console,
    );

    let db = if mock_mode.is_some() {
        Arc::new(SqliteStore::connect(":memory:").await?)
    } else {
        let db_path = env::current_dir()?.join("pluto.db");
        Arc::new(SqliteStore::connect(db_path.to_str().unwrap()).await?)
    };

    let llm_providers = if mock_mode.is_some() {
        providers::LlmProviderRegistry::new()
    } else {
        providers::build_registry(&config.providers).await?
    };
    let tools = tools::build_registry(&config.tools);
    let (event_tx, event_rx) = tokio::sync::mpsc::channel::<AgentEvent>(1024);
    let (input_tx, input_rx) = tokio::sync::mpsc::channel(256);

    // TODO: support selecting from config.agents by name (config.agent.active).
    let spec: Arc<dyn Agent> = Arc::new(AgentSpec {
        name: "build".to_string(),
        provider: config.agent.active_provider.clone(),
        system_prompt: "You are an expert software engineer.".to_string(),
        tools: ToolFilter::All,
        max_turns: 80,
    });
    let runner = Arc::new(AgentRunner::new(
        Arc::clone(&db),
        llm_providers,
        tools,
        ExecutionContext::new(env::current_dir()?),
        event_tx,
        input_tx,
        spec,
    ));

    let session_id = uuid::Uuid::new_v4().to_string();
    let catalog = ThemeCatalog::load(env::current_dir()?);
    let cli_config = load_cli_config();
    let (initial_theme, initial_selection) = resolve_initial_theme(&args, &cli_config, &catalog)?;

    run_app(RunAppArgs {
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

fn load_cli_config() -> CliConfig {
    match CliConfig::load("pluto.toml") {
        Ok(config) => config,
        Err(error) => {
            tracing::warn!(%error, "unable to load pluto.toml; using default theme");
            CliConfig::default()
        }
    }
}

fn resolve_initial_theme(
    args: &[String],
    config: &CliConfig,
    catalog: &ThemeCatalog,
) -> Result<(Theme, ThemeSelection)> {
    if let Some(path) = theme_file_arg(args)? {
        let loaded = Theme::load_file(&path)?;
        return Ok((loaded.theme, ThemeSelection::File(path)));
    }

    let selection = selection_from_config(&config.theme, "pluto.toml");
    match catalog.resolve(selection.clone()) {
        Ok(loaded) => Ok((loaded.theme, selection)),
        Err(error) => {
            tracing::warn!(
                %error,
                "configured theme unavailable; falling back to kanagawa-wave"
            );
            let fallback = ThemeSelection::Bundled("kanagawa-wave".into());
            match catalog.resolve(fallback.clone()) {
                Ok(loaded) => Ok((loaded.theme, fallback)),
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "bundled fallback unavailable; using hard-coded dark theme"
                    );
                    Ok((Theme::dark(), fallback))
                }
            }
        }
    }
}

fn shadow_mode_enabled(args: &[String]) -> bool {
    let flag = args.iter().any(|arg| arg == "--shadow-ui");
    let env = env::var("PLUTO_UI_SHADOW")
        .map(|value| {
            value == "1" || value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("on")
        })
        .unwrap_or(false);
    flag || env
}

fn legacy_mode_enabled(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "--legacy-ui")
}

fn init_tracing(logs_dir: impl AsRef<Path>, filter: &str, enable_console: bool) -> WorkerGuard {
    let logs_dir = logs_dir.as_ref();
    std::fs::create_dir_all(logs_dir).expect("Failed to create log directory");
    let file_appender = tracing_appender::rolling::never(logs_dir, "pluto.log");
    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
    let file_layer = tracing_subscriber::fmt::layer()
        .with_writer(non_blocking)
        .with_ansi(false);
    let console_layer = enable_console.then(|| {
        tracing_subscriber::fmt::layer()
            .with_writer(std::io::stderr)
            .with_ansi(true)
            .compact()
            .with_target(false)
            .with_span_events(FmtSpan::CLOSE)
    });

    tracing_subscriber::registry()
        .with(file_layer)
        .with(console_layer)
        .with(tracing_subscriber::EnvFilter::new(filter))
        .init();
    guard
}
