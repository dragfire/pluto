use std::env;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use dotenvy::dotenv;
use pluto_engine::config::EngineConfig;
use pluto_engine::history::History;
use pluto_engine::mcp::McpRuntimeInput;

use super::bootstrap;
use super::end_signals::EndSignals;
use crate::config::{agent_arg, agent_file_arg, model_arg};
use crate::paths::{HostPaths, StateLayout};
use crate::state::CliState;

#[derive(Debug, Default)]
struct AcpArgs {
    agent: Option<String>,
    agent_file: Option<PathBuf>,
    model: Option<String>,
    context_limit: Option<u32>,
    yolo: bool,
    trust_project_mcp: bool,
    verbose: bool,
    help: bool,
}

/// Returns the exit status.
pub async fn run(args: &[String]) -> Result<i32> {
    let parsed = parse_args(args)?;
    if parsed.help {
        print_help();
        return Ok(0);
    }

    dotenv().ok();
    let project_dirs = directories::ProjectDirs::from("", "", "pluto")
        .context("failed to determine application directories (no home directory)")?;
    let layout = StateLayout::from_home()?;
    layout.ensure_root()?;

    let config_path = layout.config();
    // Configuration and catalog failures happen before ACP owns stdout, so
    // the CLI wrapper can report them as ordinary stderr diagnostics.
    let config = EngineConfig::load(&config_path).context("startup failed")?;
    let _guard = bootstrap::init_tracing(
        project_dirs.data_dir().join("logs"),
        config
            .log_level
            .as_deref()
            .unwrap_or(bootstrap::DEFAULT_LOG_FILTER),
        parsed.verbose,
    )?;

    let cli_config = bootstrap::load_cli_config(&config_path);
    let workspace = env::current_dir()?
        .canonicalize()
        .context("failed to resolve workspace")?;
    let catalog = Arc::new(bootstrap::load_agent_catalog(
        &config,
        &layout,
        parsed.agent_file.as_deref(),
    )?);
    let model_cache = pluto_engine::models::load(layout.models());
    let model_descriptors = config.model_descriptors_with(&model_cache);
    let credentials = pluto_engine::credentials::load(layout.credentials());
    let cli_state = CliState::load(&layout.state());
    let agent_file_name = parsed
        .agent_file
        .as_deref()
        .and_then(|path| bootstrap::explicit_agent_name(&catalog, path));
    let active_agent = bootstrap::initial_agent(
        &config,
        &catalog,
        &cli_config,
        &cli_state,
        &workspace,
        parsed.agent.as_deref(),
        agent_file_name.as_deref(),
    )?;
    let active_model = parsed
        .model
        .unwrap_or_else(|| config.active_model().to_string());
    let context_limit = parsed.context_limit.or(cli_config.ui.context_limit);
    let history = Arc::new(History::connect(layout.db()).await?);
    let host_paths = HostPaths::from_home()?;

    // Each session starts them for itself.
    let mcp = McpRuntimeInput::from(&config.mcp);
    let end_signals = EndSignals::listen(mcp.starts_servers() || parsed.trust_project_mcp);
    let options = pluto_acp::AcpServeOptions {
        config,
        catalog,
        history,
        active_agent,
        active_model,
        context_limit,
        auto_approve: parsed.yolo,
        trust_project_mcp: parsed.trust_project_mcp,
        models: model_descriptors,
        credentials,
        protected_roots: host_paths.protected_roots,
        prompt_sources: host_paths.prompt_sources,
    };
    let stop = async {
        end_signals.received().await;
    };
    let outcome = pluto_acp::serve(options, stop).await;
    if let Some(signal) = end_signals.arrived() {
        // A client that sends one may have closed its pipes already.
        if let Err(error) = outcome {
            tracing::warn!(%error, ?signal, "the connection failed before a signal");
        }
        return Ok(signal.exit_code());
    }
    outcome.map(|()| 0)
}

fn parse_args(args: &[String]) -> Result<AcpArgs> {
    let mut parsed = AcpArgs::default();
    let mut index = 0;
    while index < args.len() {
        let flag = &args[index];
        match flag.as_str() {
            "--help" | "-h" => parsed.help = true,
            "--yolo" => parsed.yolo = true,
            "--trust-project-mcp" => parsed.trust_project_mcp = true,
            "--verbose" => parsed.verbose = true,
            "--agent" | "--agent-file" | "--model" | "--context-limit" => {
                let value = args
                    .get(index + 1)
                    .filter(|value| !value.starts_with("--"))
                    .with_context(|| format!("{flag} requires a value"))?;
                index += 1;
                if flag == "--context-limit" {
                    if parsed.context_limit.is_some() {
                        bail!("--context-limit may only be provided once");
                    }
                    parsed.context_limit = Some(parse_context_limit(value)?);
                }
            }
            value
                if value.starts_with("--agent=")
                    || value.starts_with("--agent-file=")
                    || value.starts_with("--model=")
                    || value.starts_with("--context-limit=") =>
            {
                if value.starts_with("--context-limit=") {
                    let raw = value.trim_start_matches("--context-limit=");
                    if raw.is_empty() {
                        bail!("--context-limit requires a value");
                    }
                    if parsed.context_limit.is_some() {
                        bail!("--context-limit may only be provided once");
                    }
                    parsed.context_limit = Some(parse_context_limit(raw)?);
                }
            }
            _ => bail!("unknown pluto acp argument: {flag}"),
        }
        index += 1;
    }

    parsed.agent = agent_arg(args)?;
    parsed.agent_file = agent_file_arg(args)?;
    parsed.model = model_arg(args)?;
    Ok(parsed)
}

fn parse_context_limit(value: &str) -> Result<u32> {
    let limit: u32 = value
        .parse()
        .with_context(|| format!("invalid --context-limit: {value}"))?;
    if limit == 0 {
        bail!("--context-limit must be greater than zero");
    }
    Ok(limit)
}

fn print_help() {
    println!(
        "Usage: pluto acp [--agent NAME] [--agent-file PATH] [--model ID] [--context-limit TOKENS] [--yolo] [--trust-project-mcp] [--verbose]"
    );
    println!();
    println!("Runs the Agent Client Protocol server over stdin/stdout.");
    println!(
        "Prompt input accepts text and file resource links. MCP servers come from ~/.pluto/config.toml and each session's cwd/.mcp.json;"
    );
    println!(
        "project servers need --trust-project-mcp for this process. The flag is independent of --yolo. Servers that the client sends and additional directories are unsupported."
    );
}

#[cfg(test)]
mod tests {
    use super::parse_args;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn context_limit_requires_a_positive_value_and_is_not_repeated() {
        assert!(parse_args(&args(&["--context-limit", "0"])).is_err());
        assert!(
            parse_args(&args(&[
                "--context-limit",
                "32000",
                "--context-limit=64000"
            ]))
            .is_err()
        );
        assert_eq!(
            parse_args(&args(&["--context-limit=32000"]))
                .expect("positive context limit")
                .context_limit,
            Some(32_000)
        );
    }

    #[test]
    fn trust_project_mcp_is_valueless_and_independent_of_yolo() {
        let parsed = parse_args(&args(&["--trust-project-mcp", "--agent", "build"]))
            .expect("valid trust flag");
        assert!(parsed.trust_project_mcp);
        assert!(!parsed.yolo);
        assert_eq!(parsed.agent.as_deref(), Some("build"));

        let parsed = parse_args(&args(&["--yolo"])).expect("valid yolo flag");
        assert!(parsed.yolo);
        assert!(!parsed.trust_project_mcp);
    }
}
