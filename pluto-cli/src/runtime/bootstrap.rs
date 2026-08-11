use std::collections::BTreeMap;
use std::env;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use dotenvy::dotenv;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::fmt::format::FmtSpan;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use pluto_engine::agent::{
    Agent, AgentCatalog, AgentSelection, AgentSource, AgentSpec, history_budget_bytes,
    history_budget_tokens,
};
use pluto_engine::config::{EngineConfig, ReasoningEffort};
use pluto_engine::providers;
use pluto_engine::store::{HistoryStore, SqliteStore};
use pluto_engine::tools::{
    self, ApprovalPolicy, ExecutionContext, ExecutionPolicy, ExternalRunnerConfig,
};

use super::event_loop::{RunAppArgs, run_app};
use super::session;
use crate::config::{CliConfig, ResumeTarget, agent_arg, agent_file_arg, resume_arg, sessions_arg};
use crate::mock;
use crate::paths::{
    agents_dir, config_path, db_path, migrate_workspace_config, state_path, pluto_home,
};
use crate::state::CliState;
use crate::theme::{ThemeSelection, selection_from_config, theme_file_arg};
use crate::ui;
use crate::ui::agent_picker::AgentChoice;
use crate::ui::model::DEFAULT_CONTEXT_LIMIT;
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

    let db = if mock_mode.is_some() {
        Arc::new(SqliteStore::connect(":memory:").await?)
    } else {
        let db_path = db_path()?;
        // `SqliteStore::connect` takes a `&str` because the value becomes a
        // SQLite URL; a non-UTF-8 path has no representation there, so it is
        // rejected with the path named rather than panicking on `unwrap`.
        let db_path = db_path
            .to_str()
            .with_context(|| format!("database path is not valid UTF-8: {}", db_path.display()))?;
        Arc::new(SqliteStore::connect(db_path).await?)
    };

    if sessions_arg(&args) {
        return print_sessions(&db).await;
    }

    let llm_providers = if mock_mode.is_some() {
        providers::LlmProviderRegistry::new()
    } else {
        providers::build_registry(&config.providers, &config.models).await?
    };
    // Asked before the registry is handed to the session, and before the
    // terminal is taken over, so a slow provider delays a still-quiet startup
    // rather than stalling a live frame.
    let cli_config = load_cli_config(&config_path);
    let active_model = config.active_model().to_string();
    let reasoning_effort = default_reasoning_effort(&config, &active_model);
    let context_limit = resolve_context_limit(
        &llm_providers,
        &active_model,
        cli_config.ui.context_limit,
        config
            .models
            .get(&active_model)
            .and_then(|entry| entry.max_context_size),
    )
    .await;

    let tools = tools::build_registry();
    let agent_file = agent_file_arg(&args)?;
    let catalog = Arc::new(load_agent_catalog(&config, agent_file.as_deref())?);
    let workspace = env::current_dir()?;
    let cli_state = CliState::load(&state_path()?);
    // `--agent-file` names the agent it just loaded, whatever its own name key
    // says, so the flag always starts on the file the user pointed at.
    let agent_file_name = agent_file
        .as_deref()
        .and_then(|path| path.file_stem())
        .and_then(|stem| stem.to_str())
        .filter(|stem| catalog.get(stem).is_some())
        .map(str::to_string);
    let active_agent = initial_agent(
        &config,
        &catalog,
        &cli_config,
        &cli_state,
        &workspace,
        agent_arg(&args)?.as_deref(),
        agent_file_name.as_deref(),
    )?;
    let agent_choices = agent_choices(&catalog);
    let spec: Arc<dyn Agent> = Arc::new(sized_agent(
        catalog.resolve(&active_agent, &active_model)?,
        context_limit,
    ));
    // Built from config rather than taken from `ExecutionPolicy::default()`,
    // whose 4 KiB output budget is sized for tests and truncated ordinary
    // source files mid-read, and whose empty exclusion list left the provider
    // credential readable by every `bash` command.
    let mut policy = ExecutionPolicy::new(
        Duration::from_secs(config.tools.command_timeout_secs),
        config.tools.max_output_bytes,
        providers::credential_environment(&config.providers, &config.models),
    )?
    .with_max_file_bytes(config.tools.max_file_bytes)?
    .with_approval(if yolo_requested {
        ApprovalPolicy::AutoApprove
    } else {
        config.tools.approval
    });
    if let Some(runner) = &config.tools.sandbox_runner {
        policy = policy.with_external_runner(ExternalRunnerConfig::new(
            &runner.executable,
            runner.args.clone(),
        )?);
    }
    let auto_approve = policy.approval() == ApprovalPolicy::AutoApprove;
    let runtime_session = session::assemble(
        Arc::clone(&db),
        llm_providers,
        tools,
        ExecutionContext::with_policy(workspace.clone(), policy),
        spec,
        spec_resolver(Arc::clone(&catalog), config.models.clone(), context_limit),
    );
    runtime_session
        .runner
        .set_reasoning_effort(reasoning_effort);

    // Resolved after the store is open, since both listing and "latest" need it.
    let (session_id, resumed) = match resume_arg(&args)? {
        Some(target) => {
            let id = resolve_session(db.as_ref(), target).await?;
            let state = db.get_state(&id).await?;
            if matches!(
                state,
                pluto_engine::agent::AgentState::AwaitingLlm { .. }
                    | pluto_engine::agent::AgentState::AwaitingApproval { .. }
                    | pluto_engine::agent::AgentState::ExecutingTools { .. }
            ) {
                let unresolved = match &state {
                    pluto_engine::agent::AgentState::AwaitingApproval { calls, .. } => {
                        calls.iter().map(|call| call.id.clone()).collect::<Vec<_>>()
                    }
                    pluto_engine::agent::AgentState::ExecutingTools { pending } => {
                        pending.iter().cloned().collect()
                    }
                    pluto_engine::agent::AgentState::AwaitingLlm { .. }
                    | pluto_engine::agent::AgentState::Faulted(_)
                    | pluto_engine::agent::AgentState::Idle => Vec::new(),
                };
                db.finalize_interruption(
                    &id,
                    &unresolved,
                    pluto_engine::store::InterruptionCause::ProcessEnded,
                )
                .await?;
            }
            let history = db.load_entries(&id).await?;
            (id, history)
        }
        None => (uuid::Uuid::new_v4().to_string(), Vec::new()),
    };
    let catalog = ThemeCatalog::load(env::current_dir()?);
    let (initial_theme, initial_selection) =
        resolve_initial_theme(&args, &cli_config, &catalog, &config_path)?;
    let model_descriptors = config.model_descriptors();

    run_app(RunAppArgs {
        runtime_session,
        session_id: &session_id,
        db: &db,
        cli_config: &cli_config,
        initial_theme,
        initial_selection,
        catalog,
        mock_mode,
        resumed,
        // The meter counts against the point where history starts being dropped,
        // not the model's raw window. Against the window a runaway session read
        // `24.2k/1M` — three percent full — while the engine was discarding most
        // of every request.
        context_limit: history_budget_tokens(context_limit),
        model: active_model,
        models: model_descriptors,
        agent: active_agent,
        agents: agent_choices,
        cli_state,
        workspace,
        reasoning_effort,
        auto_approve,
    })
    .await
}

/// Restore the configured effort, preferring the screenshot's conventional
/// `high` default when the active model advertises it. A model that has no
/// effort metadata receives no per-request override, leaving the endpoint's
/// own default in charge.
fn default_reasoning_effort(config: &EngineConfig, active_model: &str) -> Option<ReasoningEffort> {
    let model = config.models.get(active_model)?;
    let thinking = model.capabilities.iter().any(|capability| {
        matches!(
            capability,
            pluto_engine::config::ModelCapability::Thinking
                | pluto_engine::config::ModelCapability::AlwaysThinking
        )
    }) || !model.support_efforts.is_empty();
    if !thinking {
        return None;
    }
    let supported = if model.support_efforts.is_empty() {
        ReasoningEffort::ALL.as_slice()
    } else {
        model.support_efforts.as_slice()
    };
    config
        .default_reasoning_effort
        .filter(|effort| supported.contains(effort))
        .or_else(|| {
            supported
                .contains(&ReasoningEffort::High)
                .then_some(ReasoningEffort::High)
        })
        .or_else(|| supported.first().copied())
}

/// Give a spec a history budget matched to the window it will be talking to,
/// unless its author already chose one.
///
/// An explicit `[[agents]] max_history_bytes` is a decision and is left alone. A
/// `None` means nobody said, and the engine's floor (sized for a 32k model) is
/// the wrong guess for anything larger: it made a million-token model run on a
/// thirty-two-thousand-token prompt and re-read the same file twenty-eight
/// times.
fn sized_agent(mut spec: AgentSpec, context_tokens: u32) -> AgentSpec {
    spec.max_history_bytes
        .get_or_insert_with(|| history_budget_bytes(context_tokens));
    spec
}

/// Build the resolver that re-derives an `Arc<dyn Agent>` from an
/// [`AgentSelection`], enabling `set_model` and `set_agent` to hot-swap
/// mid-session.
///
/// It closes over the agent catalog and the model catalog — the two pieces a
/// selection has to be resolved against and that are not reachable from inside
/// the runner. Every catalog id is already registered in `LlmProviderRegistry`,
/// so the swapped spec's provider resolves.
pub(super) fn spec_resolver(
    catalog: Arc<AgentCatalog>,
    models: BTreeMap<String, pluto_engine::config::ModelConfig>,
    fallback_tokens: u32,
) -> pluto_engine::agent::SpecResolver {
    // The budget has to be re-derived per target, or a switch down to a small
    // model keeps the previous model's window and overflows it — the same class
    // of mismatch this sizing exists to remove. Only the catalog is consulted:
    // the resolver is synchronous, so the provider round-trip `resolve_context_limit`
    // can make at startup is not available here, and startup's answer stands in.
    Arc::new(move |selection: &AgentSelection| {
        let spec = catalog.resolve(&selection.agent, &selection.model)?;
        let window = models
            .get(&selection.model)
            .and_then(|entry| entry.max_context_size)
            .unwrap_or(fallback_tokens);
        Ok(Arc::new(sized_agent(spec, window)))
    })
}

/// Load every agent this run can choose between, in precedence order.
///
/// `--agent-file` comes last because it is the only source permitted to shadow
/// a built-in.
fn load_agent_catalog(config: &EngineConfig, agent_file: Option<&Path>) -> Result<AgentCatalog> {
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

/// Pick the agent this run starts on.
///
/// Precedence: `--agent-file`'s definition, then `--agent`, then the workspace's
/// last agent, then `[agent] active`. The legacy `[ui] mode` is consulted only
/// when `[agent] active` is still the default, so an install that sat on `plan`
/// keeps starting there once without overriding a real choice.
fn initial_agent(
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

/// How long to wait for a provider's model catalog. Startup is blocked on this,
/// so it is a courtesy timeout, not a retry budget: an unreachable endpoint
/// costs a moment and falls back rather than holding the terminal.
const CONTEXT_LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

/// Resolve the context meter's denominator: `[ui] context_limit` if set, then
/// the active model's catalog `max_context_size`, then whatever the provider
/// reports, then the default.
///
/// Configuration wins over the provider deliberately. The provider knows the
/// endpoint's limit, but a person who wrote a number into `config.toml` has a
/// reason — a self-imposed budget, or a gateway that truncates below what it
/// advertises — and silently overriding it would make the setting look broken.
/// The catalog entry sits between the two: it is configuration, but it
/// describes the model rather than this install, so an explicit `[ui]` value
/// still overrides it.
async fn resolve_context_limit(
    providers: &providers::LlmProviderRegistry,
    active_provider: &str,
    configured: Option<u32>,
    catalog: Option<u32>,
) -> u32 {
    if let Some(configured) = configured.or(catalog).filter(|limit| *limit > 0) {
        return configured;
    }
    let Some(provider) = providers.get(active_provider) else {
        return DEFAULT_CONTEXT_LIMIT;
    };
    let reported = tokio::time::timeout(CONTEXT_LOOKUP_TIMEOUT, provider.context_length())
        .await
        .unwrap_or_else(|_| {
            tracing::debug!(
                provider = active_provider,
                "context length lookup timed out"
            );
            None
        });
    choose_context_limit(configured, reported)
}

/// Pick between what was configured, what the provider reported, and the
/// built-in default, in that order.
fn choose_context_limit(configured: Option<u32>, reported: Option<u32>) -> u32 {
    configured
        .or(reported)
        .filter(|limit| *limit > 0)
        .unwrap_or(DEFAULT_CONTEXT_LIMIT)
}

/// Number of transcript blocks replayed when resuming.
///
/// The model receives the whole history regardless — that is `load_history`'s
/// job — but replaying every block would push thousands of rows into terminal
/// scrollback before the prompt appears. Visual replay and model context are
/// deliberately different lengths.
pub(super) const RESUMED_BLOCKS_SHOWN: usize = 12;

/// Turn a `--resume` target into a concrete session id.
async fn resolve_session(db: &SqliteStore, target: ResumeTarget) -> Result<String> {
    let sessions = db.list_sessions().await?;
    match target {
        ResumeTarget::Latest => sessions
            .first()
            .map(|session| session.id.clone())
            .context("no previous session to resume"),
        ResumeTarget::Id(id) => {
            anyhow::ensure!(
                sessions.iter().any(|session| session.id == id),
                "unknown session '{id}'; run --sessions to list them"
            );
            Ok(id)
        }
    }
}

/// Print stored sessions, most recent first, and exit.
async fn print_sessions(db: &SqliteStore) -> Result<()> {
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
            "{}  {:>4} msgs  {}",
            session.id,
            session.messages,
            if opening.chars().count() > 60 {
                format!("{preview}…")
            } else {
                preview.to_string()
            }
        );
    }
    Ok(())
}

fn load_cli_config(config_path: &Path) -> CliConfig {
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
fn init_tracing(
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
        AgentCatalog, CliConfig, CliState, DEFAULT_CONTEXT_LIMIT, EngineConfig, Path,
        choose_context_limit, initial_agent,
    };

    /// Configuration outranks the provider: a number someone wrote down is a
    /// decision, not a guess. Absent both, the meter keeps its default rather
    /// than dividing by an invented — or zero — window.
    #[test]
    fn configured_limit_outranks_the_reported_one() {
        assert_eq!(choose_context_limit(Some(65_536), Some(1_000_000)), 65_536);
        assert_eq!(choose_context_limit(None, Some(1_000_000)), 1_000_000);
        assert_eq!(choose_context_limit(None, None), DEFAULT_CONTEXT_LIMIT);
        assert_eq!(choose_context_limit(Some(0), None), DEFAULT_CONTEXT_LIMIT);
    }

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
