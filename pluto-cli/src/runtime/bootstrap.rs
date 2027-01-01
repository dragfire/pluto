use std::collections::BTreeSet;
use std::env;
use std::io::IsTerminal;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use crossterm::terminal::{Clear, ClearType};
use dotenvy::dotenv;
use pluto_engine::access::{ApprovalPrompts, ReadScopeDisplay};
use pluto_engine::agent::{AgentCatalog, AgentSource};
use pluto_engine::config::EngineConfig;
use pluto_engine::history::{History, SessionSelector, SubagentRecord, WorkspaceKey};
use pluto_engine::mcp::{McpProjectConfig, McpRuntimeInput, is_library_log};
use pluto_engine::runtime::{self, RuntimeOptions};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::filter::{EnvFilter, filter_fn};
use tracing_subscriber::fmt::format::FmtSpan;
use tracing_subscriber::layer::{Layer, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;

use super::end_signals::EndSignals;
use super::event_loop::{RunAppArgs, run_app};
use super::{session, start_with_notice};
use crate::config::{
    CliConfig, ResumeTarget, agent_arg, agent_file_arg, ensure_config_file, resume_arg,
    sessions_arg,
};
use crate::mock;
use crate::paths::HostPaths;
use crate::paths::StateLayout;
use crate::paths::home_relative;
use crate::state::CliState;
use crate::theme::{
    AppliedTheme, ThemeFallback, ThemeSelection, selection_from_config, theme_file_arg,
};
use crate::ui;
use crate::ui::agent_picker::AgentChoice;
use crate::ui::contract::SessionLaunch;
use crate::ui::experiments::ExperimentNotice;
use crate::ui::provider_setup::ProviderOption;
use pluto_tui::theme::{Theme, ThemeCatalog};

enum ProjectMcpAdmission {
    Ready(McpRuntimeInput),
    Exit(i32),
}

struct ProjectMcpContext<'a> {
    config: &'a EngineConfig,
    workspace: &'a Path,
    workspace_key: &'a WorkspaceKey,
    state_path: &'a Path,
    session_approvals: &'a mut BTreeSet<(String, String, String)>,
    can_prompt: bool,
    may_start: bool,
    theme: &'a Theme,
    end_signals: &'a mut Option<EndSignals>,
}

async fn project_mcp_input(context: ProjectMcpContext<'_>) -> Result<ProjectMcpAdmission> {
    let ProjectMcpContext {
        config,
        workspace,
        workspace_key,
        state_path,
        session_approvals,
        can_prompt,
        may_start,
        theme,
        end_signals,
    } = context;
    let project = McpProjectConfig::read(workspace, &config.mcp);
    let state = CliState::load(state_path);
    let workspace_name = workspace_key.to_string();
    let candidates = project
        .trust_candidates(&config.mcp)
        .map(|server| {
            server
                .trust_fingerprint()
                .map(|fingerprint| (server, fingerprint))
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut approved = BTreeSet::new();
    for (server, fingerprint) in &candidates {
        let name = server.key().as_str();
        let persisted =
            state.mcp_project_fingerprint(workspace, name) == Some(fingerprint.as_str());
        let in_session = session_approvals.contains(&(
            workspace_name.clone(),
            name.to_string(),
            fingerprint.clone(),
        ));
        if persisted || in_session {
            approved.insert((name.to_string(), fingerprint.clone()));
        }
    }
    let pending_names = candidates
        .iter()
        .filter_map(|(server, fingerprint)| {
            let name = server.key().as_str();
            (!approved.contains(&(name.to_string(), fingerprint.clone()))).then(|| name.to_string())
        })
        .collect::<BTreeSet<_>>();
    let needs_prompt = can_prompt && !pending_names.is_empty();
    if end_signals.is_none() && needs_prompt {
        *end_signals = Some(EndSignals::listen(true));
    }
    if needs_prompt {
        let signals = end_signals
            .as_ref()
            .context("MCP approval needs an active signal listener")?;
        if let Some(prompt) =
            super::project_mcp::prompt(project.servers(), &pending_names, theme, signals).await?
        {
            match prompt {
                super::project_mcp::ProjectTrustPromptResult::Interrupted(code) => {
                    return Ok(ProjectMcpAdmission::Exit(code));
                }
                super::project_mcp::ProjectTrustPromptResult::Chosen(decisions) => {
                    apply_project_trust_decisions(
                        &project,
                        decisions,
                        &workspace_name,
                        &mut approved,
                        session_approvals,
                        |updates| {
                            CliState::record_mcp_project_trust(state_path, &workspace_name, updates)
                        },
                    )?;
                }
            }
        }
    }
    let input =
        McpRuntimeInput::with_project(&config.mcp, project, approved)?.with_enabled(may_start);
    if end_signals.is_none() && may_start && input.starts_servers() {
        *end_signals = Some(EndSignals::listen(true));
    }
    Ok(ProjectMcpAdmission::Ready(input))
}

fn apply_project_trust_decisions(
    project: &McpProjectConfig,
    decisions: Vec<(String, super::project_mcp::ProjectTrustChoice)>,
    workspace_name: &str,
    approved: &mut BTreeSet<(String, String)>,
    session_approvals: &mut BTreeSet<(String, String, String)>,
    save: impl FnOnce(&[(String, String)]) -> Result<()>,
) -> Result<()> {
    let mut persistent = Vec::new();
    for (name, choice) in decisions {
        if choice == super::project_mcp::ProjectTrustChoice::Skip {
            continue;
        }
        let server = project
            .servers()
            .iter()
            .find(|server| server.key().as_str() == name)
            .context("approved project MCP entry disappeared from its snapshot")?;
        let fingerprint = server.trust_fingerprint()?;
        approved.insert((name.clone(), fingerprint.clone()));
        session_approvals.insert((
            workspace_name.to_string(),
            name.clone(),
            fingerprint.clone(),
        ));
        if choice == super::project_mcp::ProjectTrustChoice::Always {
            persistent.push((name, fingerprint));
        }
    }
    if !persistent.is_empty()
        && let Err(error) = save(&persistent)
    {
        super::report(format_args!(
            "warning: could not save project MCP approvals; they will last only until Pluto exits: {error:#}"
        ));
    }
    Ok(())
}

/// The interactive host. Returns the exit status.
pub(super) async fn run(args: Vec<String>) -> Result<i32> {
    dotenv().ok();
    if args
        .iter()
        .any(|arg| arg == "--profile-renderers" || arg == "--profile-resize")
    {
        ui::profile::run_resize_profiler()?;
        return Ok(0);
    }

    let enable_console = args.iter().any(|arg| arg == "--verbose");
    let mock_mode = mock::parse_mode(&args)?;
    let project_dirs = directories::ProjectDirs::from("", "", "pluto")
        .context("failed to determine application directories (no home directory)")?;
    let layout = StateLayout::from_home()?;
    layout.ensure_root()?;
    let host_paths = HostPaths::from_home()?;
    let config_path = layout.config();
    let created_config = ensure_config_file(&config_path)?;
    // No path in this context line: `ConfigError` already names the file it
    // failed on, and repeating it here printed the same long path twice in the
    // one message the user actually reads.
    let config = EngineConfig::load(&config_path).context("startup failed")?;
    let yolo_requested = args.iter().any(|arg| arg == "--yolo");
    // The only glyph choice. Unicode is the default; this exists for
    // terminals without box-drawing glyphs, not as a logo setting.
    let ascii_glyphs = args.iter().any(|arg| arg == "--ascii");
    let log_level_filter = config.log_level.as_deref().unwrap_or(DEFAULT_LOG_FILTER);
    let _guard = init_tracing(
        project_dirs.data_dir().join("logs"),
        log_level_filter,
        enable_console,
    )?;
    if created_config {
        tracing::info!(path = %config_path.display(), "created default configuration");
    }
    // After `init_tracing`, or the warning goes nowhere.

    let db = if mock_mode.is_some() {
        Arc::new(History::in_memory().await?)
    } else {
        let db_path = layout.db();
        Arc::new(History::connect(db_path).await?)
    };

    if sessions_arg(&args) {
        print_sessions(&db).await?;
        return Ok(0);
    }

    let cli_config = load_cli_config(&config_path);
    let experiment_notices = crate::ui::experiments::classify(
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
    let catalog = Arc::new(load_agent_catalog(&config, &layout, agent_file.as_deref())?);
    let workspace = env::current_dir()?;
    let cli_state = CliState::load(&layout.state());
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
    let model_cache = pluto_engine::models::load(layout.models());
    let model_descriptors = config.model_descriptors_with(&model_cache);
    // Hoisted once: how this process was launched — mode, theme, provider
    // picks, and the MRU they are built from — and reused verbatim across a
    // `/resume` chain. The runtime parts below, whose channels a run consumes,
    // are rebuilt per iteration, because a resumed session gets a fresh runner.
    let theme_catalog = ThemeCatalog::bundled();
    // Hoisted for the same reason: the process working directory does not move
    // between iterations, so every session in a `/resume` chain is scoped to,
    // and bound to, the one workspace this process was launched in.
    let workspace_key = WorkspaceKey::new(&workspace);
    let (initial_theme, initial_selection, theme_fallback) =
        resolve_initial_theme(&args, &cli_config, &theme_catalog, &config_path)?;
    let providers = provider_choices(&config);

    // `None` is a plain exit; a `/resume` selection re-enters the loop on that
    // session, resolving it through the same `db.resume` path `--resume <id>`
    // takes at launch — which also reconciles an interrupted previous session.
    let mut resume_pending = resume_arg(&args)?;
    let mut fresh_pending: Option<SessionLaunch> = None;
    let mut first_iteration = true;
    let mut session_project_approvals = BTreeSet::<(String, String, String)>::new();
    // For all sessions, so that a signal between two of them counts too.
    let mut end_signals = None;
    loop {
        // Resolved after the store is open, since both listing and "latest"
        // also need it.
        let (
            session_id,
            resumed,
            resumed_identified,
            resumed_subagents,
            iteration_agent,
            initial_prompt,
        ) = if let Some(SessionLaunch::Fresh {
            session_id,
            agent,
            initial_prompt,
        }) = fresh_pending.take()
        {
            active_agent = agent;
            (
                session_id,
                Vec::new(),
                Vec::new(),
                Vec::new(),
                active_agent.clone(),
                Some(initial_prompt),
            )
        } else {
            let (session_id, resumed, resumed_identified, resumed_subagents) = match resume_pending
            {
                Some(target) => {
                    let selector = match target {
                        ResumeTarget::Latest => SessionSelector::LatestIn(workspace_key.clone()),
                        ResumeTarget::Id(id) => SessionSelector::Id(id),
                    };
                    let resumed = db.resume(selector).await?;
                    let resumed_identified = match db.load_identified_entries(&resumed.id).await {
                        Ok(entries) => entries,
                        Err(error) => {
                            tracing::error!(%error, session_id = %resumed.id, "could not load identified rows for restored child attachments");
                            Vec::new()
                        }
                    };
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
                    let subagents = load_subagents(&db, &resumed.id).await;
                    (resumed.id, resumed.entries, resumed_identified, subagents)
                }
                None => (
                    uuid::Uuid::new_v4().to_string(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                ),
            };
            (
                session_id,
                resumed,
                resumed_identified,
                resumed_subagents,
                active_agent.clone(),
                None,
            )
        };
        // Bound before the UI starts, so the binding is in place when the first
        // message lands. A session only *lists* once it has a message —
        // otherwise every abandoned launch would become a resumable entry — so
        // this is about ordering, not about listing empty sessions.
        db.register_session(&session_id, &workspace_key).await?;

        // Providers that cannot be built do not fail this call: they arrive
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
        .with_credentials(pluto_engine::credentials::load(layout.credentials()))
        .with_protected_roots(host_paths.protected_roots.clone())
        .with_prompt_sources(host_paths.prompt_sources.clone())
        // `ui::components::external_approval` shows what a session answer
        // covers.
        .with_approval_prompts(ApprovalPrompts::Interactive {
            read_scope: ReadScopeDisplay::Shown,
        });
        runtime_options =
            runtime_options.with_delegation_capability(
                pluto_engine::tools::subagent::DelegationCapability::full(),
            );
        if mock_mode.is_some() {
            runtime_options = runtime_options.without_providers();
        }
        // Before the build, so that an error leaves no MCP server to stop.
        let credentials = pluto_engine::credentials::load(layout.credentials());
        let refresh_service =
            super::models::refresh_service(&config, layout.models(), &credentials)?;

        let mcp = match project_mcp_input(ProjectMcpContext {
            config: &config,
            workspace: &workspace,
            workspace_key: &workspace_key,
            state_path: &layout.state(),
            session_approvals: &mut session_project_approvals,
            can_prompt: config.mcp.enabled
                && mock_mode.is_none()
                && std::io::stdin().is_terminal()
                && std::io::stdout().is_terminal(),
            may_start: mock_mode.is_none(),
            theme: &initial_theme,
            end_signals: &mut end_signals,
        })
        .await?
        {
            ProjectMcpAdmission::Ready(input) => input,
            ProjectMcpAdmission::Exit(code) => return Ok(code),
        };

        runtime_options = runtime_options.with_mcp(mcp.clone());
        let starts_servers = runtime_options.starts_mcp_servers();
        if end_signals.is_none() && starts_servers {
            end_signals = Some(EndSignals::listen(true));
        }
        let no_server_signals = EndSignals::listen(false);
        let end_signals = end_signals.as_ref().unwrap_or(&no_server_signals);
        let notice = if starts_servers {
            mcp.startup_notice()
        } else {
            None
        };
        // The frame of the session before is still there, with the cursor in it.
        let notice = notice.map(|notice| {
            if first_iteration || !std::io::stderr().is_terminal() {
                notice
            } else {
                format!("\r{}{notice}", Clear(ClearType::FromCursorDown))
            }
        });
        let runtime_parts = tokio::select! {
            biased;
            signal = end_signals.received() => return Ok(signal.exit_code()),
            parts = start_with_notice(notice, runtime::build(&config, runtime_options)) => parts?,
        };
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
                models: layout.models(),
                credentials: layout.credentials(),
            },
        );
        let configured_provider_names = config
            .providers
            .iter()
            .map(|(name, _)| name.to_string())
            .collect::<Vec<_>>();
        let reasoning_effort = runtime_parts.reasoning_effort;
        let auto_approve = runtime_parts.auto_approve;
        let capability_report = runtime_parts.capability_report.clone();
        let mut runtime_session = session::RuntimeSession::new(runtime_parts);
        let _exit_limit = end_signals.limit_exit(runtime_session.mcp());
        // One startup refresh per process is enough. It is started by the
        // event loop after the terminal bridge exists, so its report can be
        // applied to this session as well as persisted for the next launch.
        // Whether live discovery is *permitted* is not decided here: the event
        // loop owns that for every trigger at once.
        let startup_refresh =
            startup_refresh_requested(first_iteration, config.model_catalog.auto_refresh);
        first_iteration = false;

        let next = run_app(RunAppArgs {
            runtime_session: &mut runtime_session,
            end_signals,
            session_id: &session_id,
            db: &db,
            cli_config: &cli_config,
            initial_theme: initial_theme.clone(),
            initial_selection: initial_selection.clone(),
            catalog: theme_catalog.clone(),
            mock_mode: mock_mode.clone(),
            resumed,
            resumed_identified,
            resumed_subagents,
            context_limit,
            model: active_model.clone(),
            models,
            configured_provider_names,
            refresh_service: Some(refresh_service),
            agent: run_agent,
            agents: agent_choices.clone(),
            providers: providers.clone(),
            provider_state,
            capability_report,
            reloader,
            cli_state: CliState::load(&layout.state()),
            workspace: workspace.clone(),
            reasoning_effort,
            auto_approve,
            startup_refresh,
            initial_prompt,
            experiment_notices: &experiment_notices,
            theme_fallback: theme_fallback.as_ref(),
            layout: layout.clone(),
            ascii_glyphs,
        })
        .await;
        if next.is_err() {
            // An error before the event loop skips the shutdown in `run_app`.
            runtime_session.shutdown().await;
        }
        if let Some(signal) = end_signals.arrived() {
            // After a hangup the error is only that the terminal is gone.
            if let Err(error) = next {
                tracing::warn!(%error, ?signal, "the session ended with an error after a signal");
            }
            return Ok(signal.exit_code());
        }

        match next? {
            Some(SessionLaunch::Resume { session_id }) => {
                resume_pending = Some(ResumeTarget::Id(session_id));
                fresh_pending = None;
            }
            Some(launch @ SessionLaunch::Fresh { .. }) => {
                fresh_pending = Some(launch);
                resume_pending = None;
            }
            None => return Ok(0),
        }
    }
}

async fn load_subagents(db: &History, parent_session_id: &str) -> Vec<SubagentRecord> {
    let mut records = Vec::new();
    let mut after = None;
    let mut high_water = None;
    loop {
        let page = match db
            .list_subagents_page(
                parent_session_id,
                after,
                high_water,
                pluto_engine::history::MAX_SUBAGENT_PAGE_SIZE,
            )
            .await
        {
            Ok(page) => page,
            Err(_) => {
                tracing::warn!(
                    parent_session_id,
                    "child records could not be enumerated; root transcript will still resume"
                );
                break;
            }
        };
        high_water.get_or_insert(page.high_water_ordinal);
        let has_more = page.has_more;
        let mut last_ordinal = after;
        for entry in page.entries {
            let ordinal = entry.ordinal();
            let subagent_id = entry
                .id()
                .map(|id| id.as_str())
                .unwrap_or("<invalid>")
                .to_string();
            last_ordinal = Some(ordinal);
            match entry.into_record() {
                Ok(record) => records.push(record),
                Err(_) => tracing::warn!(
                    parent_session_id,
                    subagent_id = %subagent_id,
                    ordinal,
                    "child row failed validation; leaving it available for later recovery"
                ),
            }
        }
        if !has_more {
            break;
        }
        if last_ordinal == after {
            tracing::warn!(
                parent_session_id,
                "child page made no ordinal progress; stopping enumeration"
            );
            break;
        }
        after = last_ordinal;
    }
    records
}

/// Load every agent this run can choose between, in precedence order.
///
/// `--agent-file` comes last because it is the only source permitted to shadow
/// a built-in.
pub(super) fn load_agent_catalog(
    config: &EngineConfig,
    layout: &StateLayout,
    agent_file: Option<&Path>,
) -> Result<AgentCatalog> {
    let agents_dir = layout.agents();
    let mut builder = AgentCatalog::builder()
        .with_builtins()
        .with_config_agents(&config.agents)
        .context("failed to load [[agents]] from config.toml")?
        .with_directory(&agents_dir)
        .with_context(|| format!("failed to load agents from {}", agents_dir.display()))?;
    for rejected in &config.rejected_agents {
        tracing::warn!(reason = %rejected, "skipping a configured agent");
        eprintln!("pluto: skipping a configured agent: {rejected}");
    }
    // Discovered files fail individually. Editing an unused agent must not
    // stop the default one launching, so each is reported and the rest stay
    // usable — a requested one that is broken still fails below.
    for failure in builder.failures() {
        tracing::warn!(path = %failure.path.display(), reason = %failure.reason, "skipping an agent file");
        eprintln!(
            "pluto: skipping agent file {}: {}",
            failure.path.display(),
            failure.reason
        );
    }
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

/// The last theme tried before the hard-coded one. Deliberately not the product
/// default: when `ember-dark` is what failed, substituting it for itself would
/// leave the session unthemed, so the last resort is a *different* palette.
const FALLBACK_THEME: &str = "kanagawa-wave";

/// The theme to start on, and the substitution to announce if the selected one
/// did not load.
///
/// A theme is cosmetic, so no selection is fatal: refusing to start over a
/// `[theme] name` typed months ago is disproportionate, and the failure the
/// user most needs to fix — an unreadable `--theme-file` — would otherwise
/// abort before the terminal exists to report it in. The fallback is never
/// silent: it reaches the session as a notice as well as the log.
///
/// Argument *syntax* still aborts. `--theme-file` with no path, or given twice,
/// is a malformed command line rather than an unavailable theme, and it is
/// reported the way every other argument error here is.
fn resolve_initial_theme(
    args: &[String],
    config: &CliConfig,
    catalog: &ThemeCatalog,
    config_path: &Path,
) -> Result<(Theme, ThemeSelection, Option<ThemeFallback>)> {
    let selection = match theme_file_arg(args)? {
        Some(path) => ThemeSelection::File(path),
        None => selection_from_config(&config.theme, config_path),
    };
    let error = match catalog.resolve(selection.clone()) {
        Ok(loaded) => return Ok((loaded.theme, selection, None)),
        Err(error) => error,
    };
    tracing::warn!(%error, "selected theme unavailable; falling back");

    // A fixed-size candidate list, so the chain terminates by construction
    // rather than by each arm remembering not to retry. The product default
    // comes first, except when it is the selection that just failed; falling
    // back to the theme that failed is not a fallback.
    let default_name = crate::config::ThemeConfig::default_name();
    let failed_default =
        matches!(&selection, ThemeSelection::Bundled(slug) if *slug == default_name);
    let candidates = [
        (!failed_default).then_some(default_name),
        Some(FALLBACK_THEME.to_string()),
    ];
    for slug in candidates.into_iter().flatten() {
        let candidate = ThemeSelection::Bundled(slug);
        match catalog.resolve(candidate.clone()) {
            Ok(loaded) => {
                return Ok((
                    loaded.theme,
                    candidate.clone(),
                    Some(ThemeFallback::new(
                        selection,
                        error,
                        AppliedTheme::Resolved(candidate),
                    )),
                ));
            }
            Err(fallback_error) => {
                tracing::warn!(%fallback_error, "fallback theme unavailable");
            }
        }
    }

    // Nothing in the catalog loaded — an installation with no usable themes at
    // all. The framework's own dark theme needs no assets, so the session still
    // starts. The notice must say so: naming the last candidate here would
    // report a theme that failed to load as the one in force.
    tracing::warn!("no bundled fallback available; using the hard-coded dark theme");
    Ok((
        Theme::dark(),
        // The slug the rest of the session reports for its selection. It has no
        // catalog entry to name, and `ThemeFallback` — not this — is what tells
        // the user which palette actually painted the screen.
        ThemeSelection::Bundled(FALLBACK_THEME.to_string()),
        Some(ThemeFallback::new(selection, error, AppliedTheme::BuiltIn)),
    ))
}

/// Whether this launch *wants* a startup catalog refresh.
///
/// Deliberately ignorant of scripted-session policy. Whether live discovery is
/// permitted at all gates four triggers — this sweep, opening `/model`, Ctrl+R,
/// and `/model refresh` — and it is decided once in `event_loop`. Asking the
/// same question in two modules is two chances to change only one of them.
fn startup_refresh_requested(first_iteration: bool, auto_refresh: bool) -> bool {
    first_iteration && auto_refresh
}

/// Days of logs kept. Long enough to describe a problem reported the next
/// morning, short enough that a diagnostic copy of conversations is not
/// indefinite.
const RETAINED_LOG_FILES: usize = 7;

/// The default log filter.
///
/// `info`, not `debug`: the debug level is where payload-adjacent detail
/// lives, and a default that records it makes every install keep a second
/// copy of its conversations. `log_level = "pluto=debug"` in config, or
/// `PLUTO_LOG_PAYLOADS` for the provider payloads themselves, are the opt-ins.
pub(super) const DEFAULT_LOG_FILTER: &str = "pluto=info";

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
    pluto_engine::persist::create_private_dir(logs_dir)
        .with_context(|| format!("failed to create log directory {}", logs_dir.display()))?;
    // Rotated and expired: a log can hold conversation payloads, and `never`
    // rotation would keep them for the life of the install.
    let file_appender = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("pluto")
        .filename_suffix("log")
        .max_log_files(RETAINED_LOG_FILES)
        .build(logs_dir)
        .with_context(|| format!("failed to open the log in {}", logs_dir.display()))?;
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
        .with(log_filter(filter))
        .init();
    Ok(guard)
}

/// What the user configured, except that nothing makes the MCP library log.
/// A directive cannot say that: the user's own can be more specific.
fn log_filter<S: tracing::Subscriber>(directives: &str) -> impl Layer<S> {
    let allowed = filter_fn(|metadata| !is_library_log(metadata.target()));
    EnvFilter::new(directives).and_then(allowed)
}

#[cfg(test)]
mod tests {
    use super::{
        AgentCatalog, AppliedTheme, CliConfig, CliState, EngineConfig, Path, ProjectMcpAdmission,
        ProjectMcpContext, Theme, ThemeCatalog, ThemeSelection, apply_project_trust_decisions,
        initial_agent, project_mcp_input, resolve_initial_theme, startup_refresh_requested,
    };
    use std::collections::BTreeSet;

    /// The scripted-session half of this rule moved to
    /// `event_loop::live_model_discovery`, which gates every trigger rather
    /// than this one. What is left here is the launch's own request.
    #[test]
    fn a_startup_refresh_is_requested_once_per_process_and_only_when_configured() {
        assert!(startup_refresh_requested(true, true));
        assert!(!startup_refresh_requested(false, true));
        assert!(!startup_refresh_requested(true, false));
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

    /// The configured name is a typo, not a reason to refuse to start. The
    /// session runs on the product default and says so.
    #[test]
    fn an_unknown_configured_theme_starts_on_the_default_with_a_visible_notice() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut config = CliConfig::default();
        config.theme.name = Some("does-not-exist".into());

        let (theme, selection, fallback) = resolve_initial_theme(
            &[],
            &config,
            &ThemeCatalog::bundled(),
            &root.path().join("config.toml"),
        )
        .expect("unknown names do not abort startup");

        let fallback = fallback.expect("a substituted theme is announced");
        assert_eq!(
            selection,
            ThemeSelection::Bundled(crate::config::ThemeConfig::default_name())
        );
        assert_eq!(
            fallback.applied(),
            &AppliedTheme::Resolved(selection.clone())
        );
        assert_eq!(
            fallback.requested(),
            &ThemeSelection::Bundled("does-not-exist".into())
        );
        assert_ne!(theme, Theme::dark(), "fell through to the last resort");
        let notice = fallback.notice();
        assert!(notice.contains("does-not-exist"), "{notice}");
        assert!(notice.contains("ember-dark"), "{notice}");
        assert!(notice.starts_with('⚠'), "{notice}");
    }

    /// The same policy through the flag. An unreadable `--theme-file` must not
    /// abort before the terminal exists, which would put the failure somewhere
    /// the user cannot act on it.
    #[test]
    fn an_unloadable_theme_file_starts_on_the_default_with_a_visible_notice() {
        let root = tempfile::tempdir().expect("tempdir");
        let path = root.path().join("invalid.json");
        std::fs::write(&path, "{broken").expect("write invalid theme");
        let config_path = root.path().join("config.toml");

        let mut from_config = CliConfig::default();
        from_config.theme.name = None;
        from_config.theme.file = Some("invalid.json".into());
        let flag = vec!["--theme-file".to_string(), path.display().to_string()];

        for (args, config) in [
            (Vec::new(), from_config),
            (flag, CliConfig::default()),
            (
                vec![format!("--theme-file={}", path.display())],
                CliConfig::default(),
            ),
        ] {
            let (theme, selection, fallback) =
                resolve_initial_theme(&args, &config, &ThemeCatalog::bundled(), &config_path)
                    .expect("an unreadable theme file does not abort startup");

            let fallback = fallback.expect("a substituted theme is announced");
            assert_eq!(
                selection,
                ThemeSelection::Bundled(crate::config::ThemeConfig::default_name())
            );
            assert_eq!(fallback.requested(), &ThemeSelection::File(path.clone()));
            assert_ne!(theme, Theme::dark(), "fell through to the last resort");
            let notice = fallback.notice();
            assert!(notice.contains("failed to parse theme file"), "{notice}");
            assert!(notice.contains("ember-dark"), "{notice}");
        }
    }

    /// A malformed command line is not an unavailable theme. Only the *load*
    /// degrades; argument validation still reports and stops.
    #[test]
    fn theme_file_argument_errors_still_abort_rather_than_falling_back() {
        let root = tempfile::tempdir().expect("tempdir");
        let config_path = root.path().join("config.toml");
        for args in [
            vec!["--theme-file".to_string()],
            vec![
                "--theme-file=one.json".to_string(),
                "--theme-file=two.json".to_string(),
            ],
        ] {
            let error = resolve_initial_theme(
                &args,
                &CliConfig::default(),
                &ThemeCatalog::bundled(),
                &config_path,
            )
            .expect_err("argument validation still fails");
            assert!(error.to_string().contains("--theme-file"), "{error}");
        }
    }

    #[test]
    fn the_default_theme_uses_the_hard_coded_startup_fallback_without_bundled_assets() {
        let root = tempfile::tempdir().expect("tempdir");
        let catalog = ThemeCatalog::load(root.path());
        let config = CliConfig::default();

        let (theme, selection, fallback) =
            resolve_initial_theme(&[], &config, &catalog, &root.path().join("config.toml"))
                .expect("default fallback");
        assert_eq!(theme, Theme::dark());
        assert_eq!(selection, ThemeSelection::Bundled("kanagawa-wave".into()));
        let fallback = fallback.expect("the hard-coded theme is still a substitution");
        assert_eq!(
            fallback.requested(),
            &ThemeSelection::Bundled(crate::config::ThemeConfig::default_name())
        );
        // Not `kanagawa-wave`: that candidate is exactly what failed here, so
        // naming it as the applied theme would make the notice a false report.
        assert_eq!(fallback.applied(), &AppliedTheme::BuiltIn);
        let notice = fallback.notice();
        assert!(notice.contains("the built-in dark theme"), "{notice}");
        assert!(!notice.contains("kanagawa-wave"), "{notice}");
    }

    /// The chain is finite and each candidate is tried once: with an empty
    /// catalog every step fails, and the call still returns.
    #[test]
    fn a_failed_non_default_selection_exhausts_its_candidates_and_still_starts() {
        let root = tempfile::tempdir().expect("tempdir");
        let catalog = ThemeCatalog::load(root.path());
        let mut config = CliConfig::default();
        config.theme.name = Some("does-not-exist".into());

        let (theme, selection, fallback) =
            resolve_initial_theme(&[], &config, &catalog, &root.path().join("config.toml"))
                .expect("an empty catalog still starts");
        assert_eq!(theme, Theme::dark());
        assert_eq!(selection, ThemeSelection::Bundled("kanagawa-wave".into()));
        let fallback = fallback.expect("announced");
        assert_eq!(fallback.applied(), &AppliedTheme::BuiltIn);
        let notice = fallback.notice();
        assert!(notice.contains("does-not-exist"), "{notice}");
        assert!(
            notice.contains("the built-in dark theme") && !notice.contains("kanagawa-wave"),
            "every candidate failed, so no candidate may be reported as applied: {notice}"
        );
    }

    /// What actually ships: the catalog is compiled in, so the default resolves
    /// to real Ember rather than the empty-catalog fallback above.
    #[test]
    fn the_shipped_catalog_resolves_the_default_to_ember_dark() {
        let root = tempfile::tempdir().expect("tempdir");
        let (theme, selection, fallback) = resolve_initial_theme(
            &[],
            &CliConfig::default(),
            &ThemeCatalog::bundled(),
            &root.path().join("config.toml"),
        )
        .expect("default resolves");

        assert!(
            fallback.is_none(),
            "a resolvable default did not substitute"
        );
        assert_eq!(selection, ThemeSelection::Bundled("ember-dark".into()));
        assert_ne!(theme, Theme::dark(), "fell back instead of loading Ember");
        assert_eq!(
            theme.status,
            crossterm::style::Color::Rgb {
                r: 0xEA,
                g: 0x6A,
                b: 0x3A
            },
            "header accent is not Ember coral"
        );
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

    #[test]
    fn failed_project_trust_save_keeps_approval_until_exit() {
        use pluto_engine::mcp::{McpConfig, McpProjectConfig};

        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(
            workspace.path().join(".mcp.json"),
            r#"{"mcpServers":{"docs":{"command":"/no/such/project-command"}}}"#,
        )
        .expect("project config");
        let project = McpProjectConfig::read(workspace.path(), &McpConfig::default());
        let server = &project.servers()[0];
        let fingerprint = server.trust_fingerprint().expect("fingerprint");
        let workspace_name = "workspace-key";
        let mut approved = BTreeSet::new();
        let mut session_approvals = BTreeSet::new();

        apply_project_trust_decisions(
            &project,
            vec![(
                "docs".to_string(),
                crate::runtime::project_mcp::ProjectTrustChoice::Always,
            )],
            workspace_name,
            &mut approved,
            &mut session_approvals,
            |_| anyhow::bail!("state file unavailable"),
        )
        .expect("a failed save still admits this process's choice");

        assert!(approved.contains(&("docs".to_string(), fingerprint.clone())));
        assert!(session_approvals.contains(&(
            workspace_name.to_string(),
            "docs".to_string(),
            fingerprint.clone(),
        )));
        let input = super::McpRuntimeInput::with_project(&McpConfig::default(), project, approved)
            .expect("admitted input");
        assert!(input.starts_servers());
    }

    #[tokio::test]
    async fn mock_mode_disables_previously_approved_project_servers() {
        use pluto_engine::mcp::McpProjectConfig;

        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(
            workspace.path().join(".mcp.json"),
            r#"{"mcpServers":{"docs":{"command":"run"}}}"#,
        )
        .expect("project config");
        let config = EngineConfig::default();
        let project = McpProjectConfig::read(workspace.path(), &config.mcp);
        let fingerprint = project.servers()[0]
            .trust_fingerprint()
            .expect("fingerprint");
        let workspace_key = pluto_engine::history::WorkspaceKey::new(workspace.path());
        let state_path = workspace.path().join("state.toml");
        CliState::record_mcp_project_trust(
            &state_path,
            &workspace_key.to_string(),
            &[("docs".to_string(), fingerprint)],
        )
        .expect("save project approval");
        let mut session_approvals = BTreeSet::new();
        let mut end_signals = None;
        let theme = Theme::dark();

        let ProjectMcpAdmission::Ready(input) = project_mcp_input(ProjectMcpContext {
            config: &config,
            workspace: workspace.path(),
            workspace_key: &workspace_key,
            state_path: &state_path,
            session_approvals: &mut session_approvals,
            can_prompt: false,
            may_start: false,
            theme: &theme,
            end_signals: &mut end_signals,
        })
        .await
        .expect("mock project MCP input") else {
            panic!("mock mode must continue without a prompt");
        };

        assert!(!input.starts_servers());
        assert_eq!(input.startup_notice(), None);
        assert_eq!(input.untrusted_project_servers().count(), 0);
        assert!(end_signals.is_none());
    }
}
