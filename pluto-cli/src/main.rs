use std::io::{Write, stdout};
use std::path::Path;
use std::sync::Arc;
use std::{env, fs};

use anyhow::Result;
use dotenvy::dotenv;
use repomap::RepoMap;
use termimad::print_text;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;

use pluto_engine::agent::{Agent, AgentState};
use pluto_engine::config::EngineConfig;
use pluto_engine::providers;
use pluto_engine::store::{HistoryStore, Message, Role, SqliteStore};
use pluto_engine::tools::{self, ExecutionContext};

use tracing_subscriber::Layer;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

fn init_tracing(logs_dir: impl AsRef<Path>) -> WorkerGuard {
    let logs_dir_path = logs_dir.as_ref();
    fs::create_dir_all(logs_dir_path).expect("Failed to create log directory");
    let file_appender = tracing_appender::rolling::never(logs_dir_path, "pluto.log");
    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);

    let file_layer = tracing_subscriber::fmt::layer()
        .with_writer(non_blocking)
        .with_ansi(false);

    let stderr_layer = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .without_time()
        .with_filter(EnvFilter::from_default_env());

    tracing_subscriber::registry()
        .with(file_layer.with_filter(tracing_subscriber::EnvFilter::new(
            "repomap=debug,pluto_engine=debug,pluto_cli=debug",
        )))
        .with(stderr_layer)
        .init();
    guard
}

async fn add_repomap(db: Arc<dyn HistoryStore>, session_id: &str) -> Result<()> {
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
    let project_dirs = directories::ProjectDirs::from("", "", "pluto")
        .expect("Failed to determine application directories");
    let data_dir = project_dirs.data_dir();
    let _guard = init_tracing(&data_dir.join("logs"));
    // Load config
    let config =
        EngineConfig::load("pluto.toml").or_else(|_| EngineConfig::load("../pluto.toml"))?;

    let db_path = env::current_dir()?.join("pluto.db");

    let db = Arc::new(SqliteStore::connect(db_path.to_str().unwrap()).await?);

    let llm_providers = providers::build_registry(&config.providers).await?;
    let tools_reg = tools::build_registry(&config.tools);

    let agent = Agent {
        history_store: db.clone(),
        llm_providers,
        active_provider_id: config.agent.active_provider.clone(),
        tools: tools_reg,
        execution_context: ExecutionContext::new(env::current_dir()?),
    };

    let session_id = "cli_session_1";
    add_repomap(db.clone(), session_id).await?;
    let mut rl = rustyline::DefaultEditor::new()?;
    println!("🐙 Pluto");
    println!("Type 'exit' to quit.");

    loop {
        let readline = rl.readline("\n>> ");
        match readline {
            Ok(line) => {
                let input = line.trim();
                if input.is_empty() {
                    continue;
                }
                if input == "exit" || input == "quit" {
                    break;
                }
                rl.add_history_entry(input)?;

                db.save_message(
                    session_id,
                    Message {
                        role: Role::User,
                        content: input.to_string(),
                        tool_call_id: None,
                    },
                )
                .await?;

                db.update_state(session_id, AgentState::Thinking).await?;

                print!("⏳Thinking...");
                stdout().flush().unwrap();

                // Run the agent until it finishes its current thought loop
                agent.run_loop(session_id).await?;

                // Get the last assistant message to print
                let history = db.load_history(session_id).await?;
                if let Some(last_msg) = history.last() {
                    if matches!(last_msg.role, Role::Assistant) {
                        // \r moves to the start of the line
                        // \x1B[2K clears the entire line
                        print!("\r\x1B[2K");
                        print!("\n🤖: ");
                        print_text(&last_msg.content);
                    }
                }
            }
            Err(_) => break,
        }
    }

    Ok(())
}
