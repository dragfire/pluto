use std::sync::Arc;

use tokio::sync::mpsc;
use pluto_engine::agent::{Agent, AgentEvent, AgentInput, AgentRunner};
use pluto_engine::providers::LlmProviderRegistry;
use pluto_engine::store::SqliteStore;
use pluto_engine::tools::{ExecutionContext, ToolRegistry};

pub struct RuntimeSession {
    pub runner: Arc<AgentRunner<SqliteStore>>,
    pub event_rx: mpsc::Receiver<AgentEvent>,
    pub input_rx: mpsc::Receiver<AgentInput>,
}

pub fn assemble(
    store: Arc<SqliteStore>,
    providers: LlmProviderRegistry,
    tools: ToolRegistry,
    execution_context: ExecutionContext,
    agent: Arc<dyn Agent>,
    model_switch: pluto_engine::agent::ModelSwitchResolver,
) -> RuntimeSession {
    let (event_tx, event_rx) = mpsc::channel(1_024);
    let (input_tx, input_rx) = mpsc::channel(256);
    let runner = Arc::new(
        AgentRunner::new(
            store,
            providers,
            tools,
            execution_context,
            event_tx,
            input_tx,
            agent,
        )
        .with_model_switching(model_switch),
    );

    RuntimeSession {
        runner,
        event_rx,
        input_rx,
    }
}
