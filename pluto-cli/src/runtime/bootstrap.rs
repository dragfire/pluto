use std::env;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use dotenvy::dotenv;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::fmt::format::FmtSpan;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use pluto_engine::agent::{AgentCatalog, AgentSource};
use pluto_engine::config::EngineConfig;
use pluto_engine::history::{History, SessionSelector, WorkspaceKey};
use pluto_engine::runtime::{self, RuntimeOptions};

use super::event_loop::{RunAppArgs, run_app};
use super::home_relative;
use super::session;
use crate::config::{
    CliConfig, ResumeTarget, agent_arg, agent_file_arg, ensure_config_file, resume_arg,
    sessions_arg,
};
use crate::mock;
use crate::paths::{
    agents_dir, config_path, credentials_path, db_path, migrate_workspace_config, models_path,
    state_path, pluto_home,
};
use crate::state::CliState;
use crate::theme::{ThemeSelection, selection_from_config, theme_file_arg};
use crate::ui;
use crate::ui::agent_picker::AgentChoice;
use crate::ui::contract::SessionLaunch;
use crate::ui::experiments::{ExperimentNotice, Experiments};
use crate::ui::provider_setup::ProviderOption;
use pluto_tui::theme::{Theme, ThemeCatalog};

pub async fn run() -> Result<()> {
    dotenv().ok();
    let args = env::args().skip(1).collect::<Vec<_>>();
    if args
        .iter()
        .any(|arg| arg == "--profile-renderers" || arg == "--profile-resize")
    {
        ui::profile::run_resize_profiler()?;
        return Ok(());
    }

    let enable_console = args.iter().any(|arg| arg == "--verbose");
    let mock_mode = mock::parse_mode(&args)?;
    let project_dirs = directories::ProjectDirs::from("", "", "pluto")
        .context("failed to determine application directories (no home directory)")?;
    let pluto_home = pluto_home().context("Failed to resolve ~/.pluto")?;
    std::fs::create_dir_all(&pluto_home).context("Failed to create ~/.pluto")?;
    let config_path = config_path()?;
    if migrate_workspace_config()? {
        tracing::info!("migrated workspace pluto.toml to ~/.pluto/config.toml");
    }
    let created_config = ensure_config_file(&config_path)?;
    // No path in this context line: `ConfigError` already names the file it
    // failed on, and repeating it here printed the same long path twice in the
    // one message the user actually reads.
    let config = EngineConfig::load(&config_path).context("startup failed")?;
    let yolo_requested = args.iter().any(|arg| arg == "--yolo");
    let log_level_filter = config.log_level.as_deref().unwrap_or("pluto=debug");
    let _guard = init_tracing(
        project_dirs.data_dir().join("logs"),
        log_level_filter,
        enable_console,
    )?;
    if created_config {
        tracing::info!(path = %config_path.display(), "created default configuration");
    }

    let db = if mock_mode.is_some() {
        Arc::new(History::in_memory().await?)
    } else {
        let db_path = db_path()?;
        Arc::new(History::connect(db_path).await?)
    };

    if sessions_arg(&args) {
        return print_sessions(&db).await;
    }

    let cli_config = load_cli_config(&config_path);
    let (experiments, experiment_notices) = Experiments::resolve(
        cli_config.ui.experiments.as_deref(),
        env::var("PLUTO_UI_EXPERIMENTS").ok().as_deref(),
    );
    // Only an unrecognised label is worth a log line. A retired one is a
    // config that outlived its flag, which the session notice explains.
    for problem in experiment_notices
        .iter()
        .filter_map(ExperimentNotice::as_unknown)
    {
        tracing::warn!(%problem, "ignoring unknown UI experiment");
    }
    let active_model = config.active_model().to_string();
    let agent_file = agent_file_arg(&args)?;
    let catalog = Arc::new(load_agent_catalog(&config, agent_file.as_deref())?);
    let workspace = env::current_dir()?;
    let cli_state = CliState::load(&state_path()?);
    // `--agent-file` names the agent it just loaded, whatever its own name key
    // says, so the flag always starts on the file the user pointed at.
    let agent_file_name = agent_file
        .as_deref()
        .and_then(|path| explicit_agent_name(&catalog, path));
    let mut active_agent = initial_agent(
        &config,
        &catalog,
        &cli_config,
        &cli_state,
        &workspace,
        agent_arg(&args)?.as_deref(),
        agent_file_name.as_deref(),
    )?;
    let agent_choices = agent_choices(&catalog);
    // One read, one merge, one map: the picker, the provider registry and the
    // context meter all select from the same catalog, so deriving it twice is
    // how they would come to disagree about what a model supports.
    let model_cache = pluto_engine::models::load(models_path()?);
    let model_descriptors = config.model_descriptors_with(&model_cache);
    // Hoisted once: how this process was launched — mode, theme, provider
    // picks, and the MRU they are built from — and reused verbatim across a
    // `/resume` chain. The runtime parts below, whose channels a run consumes,
    // are rebuilt per iteration, because a resumed session gets a fresh runner.
    let theme_catalog = ThemeCatalog::load(env::current_dir()?);
    // Hoisted for the same reason: the process working directory does not move
    // between iterations, so every session in a `/resume` chain is scoped to,
    // and bound to, the one workspace this process was launched in.
    let workspace_key = WorkspaceKey::new(&workspace);
    let (initial_theme, initial_selection) =
        resolve_initial_theme(&args, &cli_config, &theme_catalog, &config_path)?;
    let providers = provider_choices(&config);

    // `None` is a plain exit; a `/resume` selection re-enters the loop on that
    // session, resolving it through the same `db.resume` path `--resume <id>`
    // takes at launch — which also reconciles an interrupted previous session.
    let mut resume_pending = resume_arg(&args)?;
    let mut fresh_pending: Option<SessionLaunch> = None;
    let mut first_iteration = true;
    loop {
        // Resolved after the store is open, since both listing and "latest"
        // also need it.
        let (session_id, resumed, iteration_agent, initial_prompt) = if let Some(
            SessionLaunch::Fresh {
                session_id,
                agent,
                initial_prompt,
            },
        ) = fresh_pending.take()
        {
            active_agent = agent;
            (
                session_id,
                Vec::new(),
                active_agent.clone(),
                Some(initial_prompt),
            )
        } else {
            let (session_id, resumed) = match resume_pending {
                Some(target) => {
                    let selector = match target {
                        ResumeTarget::Latest => SessionSelector::LatestIn(workspace_key.clone()),
                        ResumeTarget::Id(id) => SessionSelector::Id(id),
                    };
                    let resumed = db.resume(selector).await?;
                    // The process working directory stays authoritative — `bash`,
                    // the fs sandbox and the system prompt already agree on it, and
                    // relocating the agent under a transcript the user is about to
                    // read would be a larger surprise than the mismatch. Say so.
                    if let Some(origin) = resumed
                        .workspace
                        .as_ref()
                        .filter(|it| **it != workspace_key)
                    {
                        tracing::warn!(
                            session_id = %resumed.id,
                            %origin,
                            workspace = %workspace_key,
                            "resuming a session recorded in another workspace"
                        );
                        // Only before the first run_app: from the second iteration
                        // on, the alternate screen is in play and a raw write to
                        // stderr would land on top of the rendered frame.
                        if first_iteration {
                            eprintln!(
                                "warning: session {} was recorded in {origin}\n         \
                             resuming it here, in {workspace_key}; tools will act on this directory",
                                resumed.id
                            );
                        }
                    }
                    (resumed.id, resumed.entries)
                }
                None => (uuid::Uuid::new_v4().to_string(), Vec::new()),
            };
            (session_id, resumed, active_agent.clone(), None)
        };
        // Bound before the UI starts, so the binding is in place when the first
        // message lands. A session only *lists* once it has a message —
        // otherwise every abandoned launch would become a resumable entry — so
        // this is about ordering, not about listing empty sessions.
        db.register_session(&session_id, &workspace_key).await?;

        // Providers that cannot be built no longer fail this call: they arrive
        // on `RuntimeParts` as failures, so a bad section degrades to a line in
        // the transcript instead of an abort before the terminal is even set up.
        let run_agent = iteration_agent.clone();
        let mut runtime_options = RuntimeOptions::new(
            Arc::clone(&db),
            workspace.clone(),
            Arc::clone(&catalog),
            iteration_agent,
            active_model.clone(),
        )
        .with_context_limit(cli_config.ui.context_limit)
        .with_auto_approve(yolo_requested)
        .with_compaction_mode(config.context.compaction)
        .with_models(model_descriptors.clone())
        .with_credentials(pluto_engine::credentials::load(credentials_path()?));
        if mock_mode.is_some() {
            runtime_options = runtime_options.without_providers();
        }
        let runtime_parts = runtime::build(&config, runtime_options).await?;
        let provider_state = super::onboarding::ProviderState::classify(&config, &runtime_parts);
        // The pickers select from what can be dialed, not from what the config
        // mentions: an entry whose provider failed to build is a choice that
        // every switch would reject.
        let models = super::onboarding::selectable(
            model_descriptors.clone(),
            &runtime_parts.provider_failures,
        );
        let context_limit = runtime_parts.context_tokens;
        let reloader = super::reload::ProviderReloader::new(
            Arc::clone(&catalog),
            cli_config.ui.context_limit,
            context_limit,
            super::reload::ReloadPaths {
                config: config_path.clone(),
                models: models_path()?,
                credentials: credentials_path()?,
            },
        );
        let reasoning_effort = runtime_parts.reasoning_effort;
        let auto_approve = runtime_parts.auto_approve;
        let runtime_session = session::RuntimeSession::new(runtime_parts);
        // The catalog refresh is for the *next* launch; one background fetch
        // per process is enough, so only the first iteration spawns it.
        let catalog_refresh = if first_iteration {
            spawn_catalog_refresh(&model_cache, runtime_session.cancel_signal())
        } else {
            None
        };
        first_iteration = false;

        let next = run_app(RunAppArgs {
            runtime_session,
            session_id: &session_id,
            db: &db,
            cli_config: &cli_config,
            initial_theme: initial_theme.clone(),
            initial_selection: initial_selection.clone(),
            catalog: theme_catalog.clone(),
            mock_mode: mock_mode.clone(),
            resumed,
            context_limit,
            model: active_model.clone(),
            models,
            agent: run_agent,
            agents: agent_choices.clone(),
            providers: providers.clone(),
            provider_state,
            reloader,
            cli_state: CliState::load(&state_path()?),
            workspace: workspace.clone(),
            reasoning_effort,
            auto_approve,
            catalog_refresh,
            initial_prompt,
            experiments,
            experiment_notices: &experiment_notices,
        })
        .await?;

        match next {
            Some(SessionLaunch::Resume { session_id }) => {
                resume_pending = Some(ResumeTarget::Id(session_id));
                fresh_pending = None;
            }
            Some(launch @ SessionLaunch::Fresh { .. }) => {
                fresh_pending = Some(launch);
                resume_pending = None;
            }
            None => return Ok(()),
        }
    }
}

/// Refresh a stale model catalog in the background, for the *next* launch.
///
/// Best-effort. It deliberately does not swap the running session's catalog:
/// the provider registry is built once from those descriptors, so offering
/// newly-synced models mid-session would put entries in the picker that the
/// registry cannot resolve and that every switch would reject. Writing the
/// cache and letting the next launch pick it up is the version of this that
/// cannot be wrong. `pluto models sync` remains the way to refresh on demand.
///
/// Startup never waits on it. Fetching the catalog synchronously at launch is
/// exactly the three-second network dependency this change removed.
///
/// The handle is returned rather than dropped so `run_app` can hand it to
/// `RuntimeSession::own_task`. It used to be detached, which let a quit report
/// a clean shutdown while this was still fetching and writing.
///
/// It races `cancel` for the same reason the message bridge and tick source do,
/// and here the reason is user-visible: quit runs `shutdown` *before*
/// `disable_raw_mode`, so a task that ignored the signal would hold the
/// terminal in raw mode for the whole `SHUTDOWN_JOIN_TIMEOUT` and then be
/// reported as an unclean abort on an ordinary quit. Dropping the fetch
/// mid-flight costs nothing: the refresh is for the *next* launch, and
/// `models::store` writes through a temporary and persists, so an abandoned
/// refresh leaves the previous cache intact.
///
/// The config is re-read inside the task rather than borrowed: `EngineConfig`
/// is not `Clone`, and one more file read is nothing beside the request that
/// follows it.
fn spawn_catalog_refresh(
    cache: &pluto_engine::models::ModelsFile,
    mut cancel: tokio::sync::watch::Receiver<bool>,
) -> Option<tokio::task::JoinHandle<()>> {
    if !cache.is_stale(crate::runtime::models::STALE_AFTER) {
        return None;
    }
    Some(tokio::spawn(async move {
        let Ok(path) = config_path() else {
            return;
        };
        let Ok(config) = EngineConfig::load(&path) else {
            return;
        };
        tokio::select! {
            refreshed = crate::runtime::models::refresh_if_stale(&config) => {
                if refreshed.is_some() {
                    tracing::info!(
                        "model catalog refreshed; the new models appear on next launch"
                    );
                }
            }
            _ = cancel.changed() => {
                tracing::debug!("model catalog refresh abandoned at shutdown");
            }
        }
    }))
}

/// Load every agent this run can choose between, in precedence order.
///
/// `--agent-file` comes last because it is the only source permitted to shadow
/// a built-in.
pub(super) fn load_agent_catalog(
    config: &EngineConfig,
    agent_file: Option<&Path>,
) -> Result<AgentCatalog> {
    let agents_dir = agents_dir().context("Failed to resolve ~/.pluto/agents")?;
    let mut builder = AgentCatalog::builder()
        .with_builtins()
        .with_config_agents(&config.agents)
        .context("failed to load [[agents]] from config.toml")?
        .with_directory(&agents_dir)
        .with_context(|| format!("failed to load agents from {}", agents_dir.display()))?;
    if let Some(path) = agent_file {
        builder = builder
            .with_file(path)
            .with_context(|| format!("failed to load agent file {}", path.display()))?;
    }
    Ok(builder.build())
}

/// Return the definition loaded from an explicit file. The frontmatter name
/// is authoritative; deriving it from the path would select the wrong agent
/// when `/tmp/reviewer.md` declares `name = "code-review"`.
pub(super) fn explicit_agent_name(catalog: &AgentCatalog, path: &Path) -> Option<String> {
    catalog.entries().find_map(|definition| {
        matches!(definition.source(), AgentSource::File(source) if source == path)
            .then(|| definition.name().to_string())
    })
}

/// Flatten the catalog into the display-only shape `ui/` consumes, so no engine
/// catalog type crosses into the UI layer.
fn agent_choices(catalog: &AgentCatalog) -> Vec<AgentChoice> {
    catalog
        .entries()
        .map(|definition| {
            let source = match definition.source() {
                AgentSource::BuiltIn => "built-in",
                AgentSource::Config => "config",
                AgentSource::Markdown(_) => "file",
                AgentSource::File(_) => "file",
            };
            AgentChoice::new(
                definition.name(),
                definition.description().map(str::to_string),
                source,
            )
        })
        .collect()
}

/// Flatten the built-in provider table into the display-only shape consumed by
/// the setup overlay. Custom endpoints remain available through the CLI form;
/// the overlay deliberately asks only questions it can answer without another
/// URL and environment-variable field.
fn provider_choices(config: &EngineConfig) -> Vec<ProviderOption> {
    crate::runtime::providers::BUILT_IN_PROVIDERS
        .into_iter()
        .map(|choice| {
            ProviderOption::new(
                choice.name,
                choice.description,
                choice.needs_key,
                config.providers.has_endpoint(choice.name),
            )
        })
        .collect()
}

/// Pick the agent this run starts on.
///
/// Precedence: `--agent-file`'s definition, then `--agent`, then the workspace's
/// last agent, then `[agent] active`. The legacy `[ui] mode` is consulted only
/// when `[agent] active` is still the default, so an install that sat on `plan`
/// keeps starting there once without overriding a real choice.
pub(super) fn initial_agent(
    config: &EngineConfig,
    catalog: &AgentCatalog,
    cli_config: &CliConfig,
    state: &CliState,
    workspace: &Path,
    agent_flag: Option<&str>,
    agent_file_name: Option<&str>,
) -> Result<String> {
    let chosen = agent_file_name
        .map(str::to_string)
        .or_else(|| agent_flag.map(str::to_string))
        .or_else(|| {
            state
                .last_agent(workspace)
                .filter(|name| catalog.get(name).is_some())
                .map(str::to_string)
        })
        .unwrap_or_else(|| {
            let active = config.agent.active.clone();
            if active == "build"
                && let Some(legacy) = cli_config.ui.mode.as_deref()
                && legacy != active
                && catalog.get(legacy).is_some()
            {
                tracing::info!(
                    agent = legacy,
                    "migrated the deprecated [ui] mode preference to the active agent"
                );
                return legacy.to_string();
            }
            active
        });
    if catalog.get(&chosen).is_none() {
        anyhow::bail!("unknown agent: {chosen}");
    }
    Ok(chosen)
}

/// Number of transcript blocks replayed when resuming.
///
/// The model receives the whole history regardless — that is `load_history`'s
/// job — but replaying every block would push thousands of rows into terminal
/// scrollback before the prompt appears. Visual replay and model context are
/// deliberately different lengths.
pub(super) const RESUMED_BLOCKS_SHOWN: usize = 12;

/// Print stored sessions, most recent first, and exit.
async fn print_sessions(db: &History) -> Result<()> {
    let sessions = db.list_sessions().await?;
    if sessions.is_empty() {
        println!("no sessions recorded yet");
        return Ok(());
    }
    for session in sessions {
        let opening = session.opening_prompt.replace('\n', " ");
        let opening = opening.trim();
        let preview: String = opening.chars().take(60).collect();
        println!(
            "{}  {:>4} msgs  {:<28}  {}",
            session.id,
            session.messages,
            session
                .workspace
                .as_ref()
                .map_or_else(|| "-".to_string(), |it| home_relative(it.as_path())),
            if opening.chars().count() > 60 {
                format!("{preview}…")
            } else {
                preview.to_string()
            }
        );
    }
    Ok(())
}

pub(super) fn load_cli_config(config_path: &Path) -> CliConfig {
    // `CliConfig::load` takes `&str`. A non-UTF-8 config path is unreadable by
    // that API, and this function's contract is already "fall back to defaults
    // and say why", so it degrades here on the same terms as a parse failure.
    let Some(path) = config_path.to_str() else {
        tracing::warn!(
            path = %config_path.display(),
            "config path is not valid UTF-8; using default theme"
        );
        return CliConfig::default();
    };
    match CliConfig::load(path) {
        Ok(config) => config,
        Err(error) => {
            tracing::warn!(%error, "unable to load ~/.pluto/config.toml; using default theme");
            CliConfig::default()
        }
    }
}

fn resolve_initial_theme(
    args: &[String],
    config: &CliConfig,
    catalog: &ThemeCatalog,
    config_path: &Path,
) -> Result<(Theme, ThemeSelection)> {
    if let Some(path) = theme_file_arg(args)? {
        let loaded = Theme::load_file(&path)
            .with_context(|| format!("failed to load theme file {}", path.display()))?;
        return Ok((loaded.theme, ThemeSelection::File(path)));
    }

    let selection = selection_from_config(&config.theme, config_path);
    match catalog.resolve(selection.clone()) {
        Ok(loaded) => Ok((loaded.theme, selection)),
        Err(error) if matches!(&selection, ThemeSelection::Bundled(slug) if slug != "dark" && slug != "kanagawa-wave") => {
            Err(error).context("configured theme name is unavailable")
        }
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

/// Fails rather than degrading: this runs before any subscriber exists, so a
/// warning here would have nowhere to go, and a missing log directory means the
/// whole session's diagnostics are silently lost — the one thing a user needs
/// when they come back to report what went wrong.
pub(super) fn init_tracing(
    logs_dir: impl AsRef<Path>,
    filter: &str,
    enable_console: bool,
) -> Result<WorkerGuard> {
    let logs_dir = logs_dir.as_ref();
    std::fs::create_dir_all(logs_dir)
        .with_context(|| format!("failed to create log directory {}", logs_dir.display()))?;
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
    Ok(guard)
}

#[cfg(test)]
mod tests {
    use super::{
        AgentCatalog, CliConfig, CliState, EngineConfig, Path, Theme, ThemeCatalog, ThemeSelection,
        initial_agent, resolve_initial_theme,
    };

    fn engine_config(active: &str) -> EngineConfig {
        let toml = format!(
            "[agent]\nactive = \"{active}\"\nactive_provider = \"openrouter/test\"\n\n             [providers.openrouter]\napi_key_env = \"OPENROUTER_API_KEY\"\n"
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, toml).expect("write config");
        EngineConfig::load(&path).expect("load config")
    }

    fn cli_config(mode: Option<&str>) -> CliConfig {
        let mut config = CliConfig::default();
        config.ui.mode = mode.map(str::to_string);
        config
    }

    fn catalog_with(dir: &Path) -> AgentCatalog {
        AgentCatalog::builder()
            .with_builtins()
            .with_directory(dir)
            .expect("directory")
            .build()
    }

    #[test]
    fn flags_outrank_config_and_a_file_outranks_the_flag() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("reviewer.md"), "+++\n+++\nReview.\n").expect("write");
        let catalog = catalog_with(dir.path());
        let config = engine_config("build");
        let state = CliState::default();
        let workspace = dir.path();

        let from_config = initial_agent(
            &config,
            &catalog,
            &cli_config(None),
            &state,
            workspace,
            None,
            None,
        )
        .expect("config agent");
        assert_eq!(from_config, "build");

        let from_flag = initial_agent(
            &config,
            &catalog,
            &cli_config(None),
            &state,
            workspace,
            Some("reviewer"),
            None,
        )
        .expect("flag agent");
        assert_eq!(from_flag, "reviewer");

        let from_file = initial_agent(
            &config,
            &catalog,
            &cli_config(None),
            &state,
            workspace,
            Some("plan"),
            Some("reviewer"),
        )
        .expect("file agent");
        assert_eq!(from_file, "reviewer");
    }

    #[test]
    fn an_unknown_agent_is_rejected_at_startup_rather_than_silently_falling_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let catalog = catalog_with(dir.path());
        let error = initial_agent(
            &engine_config("build"),
            &catalog,
            &cli_config(None),
            &CliState::default(),
            dir.path(),
            Some("ghost"),
            None,
        )
        .expect_err("unknown agent");
        assert!(error.to_string().contains("ghost"), "{error}");
    }

    #[test]
    fn an_unknown_theme_is_rejected_at_startup_rather_than_silently_falling_back() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crate manifest dir always has a workspace parent");
        let catalog = ThemeCatalog::load(root);
        let mut config = CliConfig::default();
        config.theme.name = Some("does-not-exist".into());

        let error = resolve_initial_theme(&[], &config, &catalog, &root.join("pluto.toml"))
            .expect_err("unknown theme");
        assert!(
            error
                .chain()
                .any(|cause| cause.to_string().contains("unknown bundled theme"))
        );
    }

    #[test]
    fn the_default_theme_uses_the_hard_coded_startup_fallback_without_bundled_assets() {
        let root = tempfile::tempdir().expect("tempdir");
        let catalog = ThemeCatalog::load(root.path());
        let config = CliConfig::default();

        let (theme, selection) =
            resolve_initial_theme(&[], &config, &catalog, &root.path().join("pluto.toml"))
                .expect("default fallback");
        assert_eq!(theme, Theme::dark());
        assert_eq!(selection, ThemeSelection::Bundled("kanagawa-wave".into()));
    }

    /// The one-time `[ui] mode` migration: an install that sat on the cosmetic
    /// plan toggle starts on the plan agent, but only while `[agent] active` is
    /// still the untouched default.
    #[test]
    fn the_legacy_mode_preference_migrates_only_when_the_active_agent_is_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        let catalog = catalog_with(dir.path());
        let state = CliState::default();

        let migrated = initial_agent(
            &engine_config("build"),
            &catalog,
            &cli_config(Some("plan")),
            &state,
            dir.path(),
            None,
            None,
        )
        .expect("migrated");
        assert_eq!(migrated, "plan");

        // A real choice in `[agent] active` is not a default, so the legacy key
        // must not override it.
        let explicit = initial_agent(
            &engine_config("plan"),
            &catalog,
            &cli_config(Some("build")),
            &state,
            dir.path(),
            None,
            None,
        )
        .expect("explicit");
        assert_eq!(explicit, "plan");
    }

    #[test]
    fn the_workspace_s_last_agent_wins_over_the_configured_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("reviewer.md"), "+++\n+++\nReview.\n").expect("write");
        let catalog = catalog_with(dir.path());
        let mut state = CliState::default();
        state.touch_agent("reviewer", dir.path());

        let resolved = initial_agent(
            &engine_config("build"),
            &catalog,
            &cli_config(None),
            &state,
            dir.path(),
            None,
            None,
        )
        .expect("workspace agent");
        assert_eq!(resolved, "reviewer");
    }

    /// A recorded agent that has since been deleted must not stop the TUI.
    #[test]
    fn a_stale_workspace_agent_falls_back_to_the_configured_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        let catalog = catalog_with(dir.path());
        let mut state = CliState::default();
        state.touch_agent("deleted", dir.path());

        let resolved = initial_agent(
            &engine_config("build"),
            &catalog,
            &cli_config(None),
            &state,
            dir.path(),
            None,
            None,
        )
        .expect("falls back");
        assert_eq!(resolved, "build");
    }
}
