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
    Agent, AgentSpec, history_budget_bytes, history_budget_tokens, resolve_agent,
};
use pluto_engine::config::{EngineConfig, ReasoningEffort};
use pluto_engine::providers;
use pluto_engine::store::{HistoryStore, SqliteStore};
use pluto_engine::tools::{self, ExecutionContext, ExecutionPolicy, ExternalRunnerConfig};

use super::event_loop::{RunAppArgs, run_app};
use super::session;
use crate::config::{CliConfig, ResumeTarget, resume_arg, sessions_arg};
use crate::mock;
use crate::paths::{config_path, db_path, migrate_workspace_config, pluto_home};
use crate::theme::{Theme, ThemeCatalog, ThemeSelection, selection_from_config, theme_file_arg};
use crate::ui;
use crate::ui::model::DEFAULT_CONTEXT_LIMIT;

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
        .expect("Failed to determine application directories");
    let pluto_home = pluto_home().context("Failed to resolve ~/.pluto")?;
    std::fs::create_dir_all(&pluto_home).context("Failed to create ~/.pluto")?;
    let config_path = config_path()?;
    if migrate_workspace_config()? {
        tracing::info!("migrated workspace pluto.toml to ~/.pluto/config.toml");
    }
    let config = EngineConfig::load(config_path.to_str().unwrap())
        .expect("~/.pluto/config.toml failed to load");
    let log_level_filter = config.log_level.as_deref().unwrap_or("pluto=debug");
    let _guard = init_tracing(
        project_dirs.data_dir().join("logs"),
        log_level_filter,
        enable_console,
    );

    let db = if mock_mode.is_some() {
        Arc::new(SqliteStore::connect(":memory:").await?)
    } else {
        let db_path = db_path()?;
        Arc::new(SqliteStore::connect(db_path.to_str().unwrap()).await?)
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
    let spec: Arc<dyn Agent> = Arc::new(sized_agent(
        resolve_agent(&config.agent.active, &active_model, &config.agents)?,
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
    .with_max_file_bytes(config.tools.max_file_bytes)?;
    if let Some(runner) = &config.tools.sandbox_runner {
        policy = policy.with_external_runner(ExternalRunnerConfig::new(
            &runner.executable,
            runner.args.clone(),
        )?);
    }
    let runtime_session = session::assemble(
        Arc::clone(&db),
        llm_providers,
        tools,
        ExecutionContext::with_policy(env::current_dir()?, policy),
        spec,
        model_switch_resolver(&config, context_limit),
    );
    runtime_session
        .runner
        .set_reasoning_effort(reasoning_effort);

    // Resolved after the store is open, since both listing and "latest" need it.
    let (session_id, resumed) = match resume_arg(&args)? {
        Some(target) => {
            let id = resolve_session(db.as_ref(), target).await?;
            let history = db.load_history(&id).await?;
            // A session interrupted mid-turn has no tasks still running, so it
            // resumes idle rather than waiting on tools that died with it.
            db.update_state(&id, pluto_engine::agent::AgentState::Idle)
                .await?;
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
        reasoning_effort,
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

/// Build the resolver that re-derives an `Arc<dyn Agent>` from a model id,
/// enabling `AgentRunner::set_model` to hot-swap mid-session.
///
/// It must close over the pieces `resolve_agent` needs that aren't otherwise
/// reachable from inside the runner: the active agent's name and the configured
/// agent specs. Every catalog id is already registered in `LlmProviderRegistry`,
/// so the swapped spec's provider resolves.
pub(super) fn model_switch_resolver(
    config: &EngineConfig,
    fallback_tokens: u32,
) -> pluto_engine::agent::ModelSwitchResolver {
    // Resolve the spec for the selected catalog id: same call `resolve_agent`
    // used at bootstrap, just with the target provider swapped in. `resolve_agent`
    // validates the agent name and configured specs; every catalog id is already
    // a registered provider, so re-validating the id is the runner's job.
    let name = config.agent.active.clone();
    let agents = config.agents.clone();
    // The budget has to be re-derived per target, or a switch down to a small
    // model keeps the previous model's window and overflows it — the same class
    // of mismatch this sizing exists to remove. Only the catalog is consulted:
    // the resolver is synchronous, so the provider round-trip `resolve_context_limit`
    // can make at startup is not available here, and startup's answer stands in.
    let models = config.models.clone();
    Arc::new(move |id: &str| {
        let spec = resolve_agent(&name, id, &agents)?;
        let window = models
            .get(id)
            .and_then(|entry| entry.max_context_size)
            .unwrap_or(fallback_tokens);
        Ok(Arc::new(sized_agent(spec, window)))
    })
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
    match CliConfig::load(config_path.to_str().unwrap()) {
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
        let loaded = Theme::load_file(&path)?;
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

#[cfg(test)]
mod tests {
    use super::{DEFAULT_CONTEXT_LIMIT, choose_context_limit};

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
}
