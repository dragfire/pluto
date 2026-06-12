pub mod agent;
pub mod config;
mod providers;
mod registry;
mod store;
mod tools;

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
    let session_id = "session_123";

    // Load config
    let config = config::EngineConfig::load("../octree.toml")
        .or_else(|_| config::EngineConfig::load("octree.toml"))?;

    let db = Arc::new(MockDb {
        messages: Mutex::new(Vec::new()),
        states: Mutex::new(HashMap::new()),
    });

    let llm_providers = providers::build_registry(&config.providers).await?;
    let tools = tools::build_registry(&config.tools);

    let agent = Agent {
        history_store: db.clone(),
        llm_providers,
        active_provider_id: config.agent.active_provider.clone(),
        tools,
    };

    db.save_message(
        session_id,
        Message {
            role: Role::System,
            content: format!(
                "You are an expert engineer. Here is the repository map:\n{}",
                llm_context
            ),
            tool_call_id: None,
        },
    )
    .await?;

    let prompt =  "I see from the repository map that we have a function called `default_registry` in
  `providers.rs`. Please use your tools to read that file and tell me exactly which provider it registers by
  default."
                .to_string();
    db.save_message(
        session_id,
        Message {
            role: Role::User,
            content: prompt,
            tool_call_id: None,
        },
    )
    .await?;

    db.update_state(session_id, AgentState::Thinking).await?;

    agent.run_loop(session_id).await?;

    Ok(())
}
