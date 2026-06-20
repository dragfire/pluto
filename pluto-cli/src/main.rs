use std::io::{self, Write};
use std::path::Path;
use std::process::exit;
use std::sync::Arc;
use std::{env, fs};
use tokio::io::{AsyncBufReadExt, BufReader};

use anyhow::Result;
use dotenvy::dotenv;
use repomap::RepoMap;
use tracing_appender::non_blocking::WorkerGuard;

use tracing_subscriber::fmt::format::FmtSpan;
use pluto_engine::agent::{Agent, AgentEvent, AgentState};
use pluto_engine::config::EngineConfig;
use pluto_engine::providers;
use pluto_engine::store::{HistoryStore, Message, Role, SqliteStore};
use pluto_engine::tools::{self, ExecutionContext};

use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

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
    let enable_console = std::env::args().any(|arg| arg == "--verbose");
    let project_dirs = directories::ProjectDirs::from("", "", "pluto")
        .expect("Failed to determine application directories");
    let data_dir = project_dirs.data_dir();
    let config = EngineConfig::load("pluto.toml").expect("pluto.toml failed to load");
    let log_level_filter = config.log_level.as_deref().unwrap_or("pluto=debug");
    let _guard = init_tracing(data_dir.join("logs"), log_level_filter, enable_console);

    let db_path = env::current_dir()?.join("pluto.db");

    let db = Arc::new(SqliteStore::connect(db_path.to_str().unwrap()).await?);

    let llm_providers = providers::build_registry(&config.providers).await?;
    let tools_reg = tools::build_registry(&config.tools);

    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<AgentEvent>(1024);
    let agent = Arc::new(Agent {
        history_store: db.clone(),
        llm_providers,
        active_provider_id: config.agent.active_provider.clone(),
        tools: tools_reg,
        execution_context: ExecutionContext::new(env::current_dir()?),
        event_tx,
    });

    let session_id = uuid::Uuid::new_v4().to_string();
    // add_repomap(db.clone(), &session_id).await?;

    println!("🐙 Pluto [session_id: {}]", session_id);
    println!("Type 'exit' to quit.");

    let stdin = tokio::io::stdin();
    let mut reader = BufReader::new(stdin);
    let mut stdout = io::stdout();

    loop {
        print!("\n>> ");
        stdout.flush()?;

        let mut line = String::new();
        let bytes_read = reader.read_line(&mut line).await?;
        if bytes_read == 0 {
            break; // EOF
        }

        let input = line.trim();
        if input.is_empty() {
            continue;
        }
        if input == "exit" || input == "quit" {
            break;
        }

        db.save_message(
            &session_id,
            Message {
                role: Role::User,
                content: input.to_string(),
                tool_call_id: None,
            },
        )
        .await?;

        db.update_state(&session_id, AgentState::Thinking).await?;

        println!("⏳Thinking...");

        let agent = Arc::clone(&agent);
        let session_id_clone = session_id.clone();

        let handle = tokio::spawn(async move {
            if let Err(e) = agent.run_loop(&session_id_clone).await {
                tracing::error!(error = %e, "run_loop failed");
                let _ = agent.emit(AgentEvent::Error(e.to_string())).await;
            }
        });

        tracing::debug!("waiting for events...");
        let mut turn_input_tokens = 0;
        let mut turn_output_tokens = 0;

        while let Some(event) = event_rx.recv().await {
            tracing::debug!("got event: {:?}", event);
            match event {
                AgentEvent::TextChunk(text) => {
                    print!("{}", &text);
                    stdout.flush()?;
                }
                AgentEvent::ReasoningChunk(_text) => todo!(),
                AgentEvent::ToolStarted { name, args } => {
                    println!("\n\n[🔧 Executing {}] {}", name, args);
                    stdout.flush()?;
                }
                AgentEvent::ToolResult { name, output: _ } => {
                    println!("[✅ Finished {}]", name);
                    stdout.flush()?;
                }
                AgentEvent::StreamUsage {
                    input_tokens,
                    output_tokens,
                } => {
                    turn_input_tokens += input_tokens;
                    turn_output_tokens += output_tokens;
                }
                AgentEvent::TurnComplete => {
                    println!(
                        "\n📊 Turn Usage: {} input tokens, {} output tokens",
                        turn_input_tokens, turn_output_tokens
                    );
                    break;
                }
                AgentEvent::Error(e) => {
                    tracing::error!(error = %e, "Agent error");
                    eprintln!("Error: {}", e);
                    break;
                }
            }
        }
        if let Err(e) = handle.await {
            if e.is_panic() {
                eprintln!("Agent run loop panicked: {}", e);
                exit(1);
            }
            eprintln!("Error: run_loop {}", e);
        }
        tracing::debug!("event_rx loop exited");
    }

    Ok(())
}
