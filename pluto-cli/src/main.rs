use std::collections::HashMap;
use std::env;
use std::io::{Write, stdout};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use dotenvy::dotenv;
use repomap::RepoMap;
use termimad::print_text;
use tracing_subscriber::EnvFilter;

use pluto_engine::agent::{Agent, AgentState};
use pluto_engine::config::EngineConfig;
use pluto_engine::providers;
use pluto_engine::store::{HistoryStore, Message, MockDb, Role};
use pluto_engine::tools::{self, ExecutionContext};

use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::Layer;

#[tokio::main]
async fn main() -> Result<()> {
    dotenv().ok();

    let file_appender = tracing_appender::rolling::never(".", "pluto.log");
    let (non_blocking, _guard) = tracing_appender::non_blocking(file_appender);

    let file_layer = tracing_subscriber::fmt::layer()
        .with_writer(non_blocking)
        .with_ansi(false);

    let stderr_layer = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .without_time()
        .with_filter(EnvFilter::from_default_env());

    tracing_subscriber::registry()
        .with(file_layer.with_filter(tracing_subscriber::EnvFilter::new(
            "pluto_engine=debug,pluto_cli=debug",
        )))
        .with(stderr_layer)
        .init();

    let assembler = RepoMap::new(".");

    tracing::info!("Assembling the context map. Please wait...");
    let llm_context = assembler.assemble();
    let session_id = "cli_session_1";

    // Load config
    let config =
        EngineConfig::load("pluto.toml").or_else(|_| EngineConfig::load("../pluto.toml"))?;

    let db = Arc::new(MockDb {
        messages: Mutex::new(Vec::new()),
        states: Mutex::new(HashMap::new()),
    });

    let llm_providers = providers::build_registry(&config.providers).await?;
    let tools_reg = tools::build_registry(&config.tools);

    let agent = Agent {
        history_store: db.clone(),
        llm_providers,
        active_provider_id: config.agent.active_provider.clone(),
        tools: tools_reg,
        execution_context: ExecutionContext::new(env::current_dir()?),
    };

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

    let mut rl = rustyline::DefaultEditor::new()?;
    println!("🐙 Octree Agent CLI");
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
