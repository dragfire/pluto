pub mod agent;
pub mod providers;
pub mod registry;
pub mod store;
pub mod tools;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use dotenvy::dotenv;
use repomap::RepoMap;
use tracing_subscriber::EnvFilter;

use crate::agent::{Agent, AgentState};
use crate::store::{HistoryStore, Message, MockDb, Role};

#[tokio::main]
async fn main() -> Result<()> {
    dotenv().ok();
    tracing_subscriber::fmt()
        .without_time()
        .with_env_filter(EnvFilter::from_default_env())
        .init();

    let assembler = RepoMap::new(".");

    tracing::info!("Assembling the context map. Please wait...");
    let llm_context = assembler.assemble();

    let db = Arc::new(MockDb {
        messages: Mutex::new(vec![]),
        states: Mutex::new(HashMap::new()),
    });

    let agent = Agent {
        history_store: db.clone(),
        llm_providers: providers::default_registry().await?,
        active_provider_id: "openrouter".to_string(),
        tools: tools::default_registry(),
    };

    let session_id = "session_1";

    db.save_message(
        session_id,
        Message {
            role: Role::System,
            content: format!(
                "You are an expert engineer. Here is the repository map:\n{}",
                llm_context
            ),
        },
    )
    .await?;
    db.save_message(
        session_id,
        Message {
            role: Role::User,
            content: "Analyze the repository map and summarize what this codebase does."
                .to_string(),
        },
    )
    .await?;

    db.update_state(session_id, AgentState::Thinking).await?;

    agent.run_loop(session_id).await?;

    Ok(())
}
