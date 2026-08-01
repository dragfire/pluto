# Event-Driven Agent FSM Proposal

> **Superseded.** This was the original sketch (4-variant `AgentState`,
> `FsmInput`/`UserMessage` naming). The current design lives in
> `docs/FSM_REFACTOR_PLAN.md`, which renames the inputs and defines
> `AgentState` as `Idle | AwaitingLlm { phase } | ExecutingTools { pending }
> | Faulted`. Kept for history; do not implement from this document.

## 1. Problem Statement
The current agent execution loop in `pluto-engine/src/agent.rs` has several architectural limitations:
- **Redundant States**: `AwaitingUser` and `Finished` both represent the identical semantic state of ending a turn.
- **Blocking Execution**: The `AgentState::ExecutingTool` transition blocks the executor loop entirely by running tools in a synchronous `for` loop. This makes it impossible for the agent to process interrupts (such as user cancellations) or run tools concurrently.
- **Implicit Error Handling**: Network or streaming failures abort the main loop but leave the database state stuck in `Thinking`, lacking a dedicated recovery or fault state.

## 2. Proposed Architecture

We will shift the agent to an **Event-Driven Actor Model**. The FSM will no longer perform long-running blocking work inside its transition blocks. Instead, the `run_loop` will await events from a channel, compute the pure state transition, and then spawn asynchronous `tokio::task` handlers to perform the work in the background.

### 2.1 State Graph

```text
                            (UserMessage)
                                  │
                                  ▼
    ┌──────────┐ (LlmFailed) ┌──────────┐ (LlmDone, 0 calls) ┌──────┐
    │ Faulted  │◄────────────│ Thinking │───────────────────►│ Idle │
    └──────────┘             └──────────┘                    └──────┘
          │                       ▲              │              ▲  ▲
          │                       │              │              │  │
          │                       │              ▼              │  │
          │                (ToolCompleted) ┌────────────────┐   │  │
          │                (pending == 0)  │ ExecutingTools │   │  │
          │                       │        │  { pending }   │   │  │
          │                       │        └────────────────┘   │  │
          │                       │              │              │  │
          │                       └──────────────┘              │  │
          │                       (ToolCompleted)               │  │
          │                        (pending > 0)                │  │
          │                                                     │  │
          └────────────────────────(CancelRequested)────────────┘  │
                                   (CancelRequested)───────────────┘
```

## 3. Scaffolding & Types

### 3.1 Persistent FSM State
```rust
use std::collections::HashSet;

/// The persistent state of the agent FSM.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentState {
    Idle,
    Thinking,
    ExecutingTools { pending: HashSet<String> },
    Faulted(String),
}
```

### 3.2 FSM Inputs (Events)
```rust
/// Inputs that drive the FSM forward.
#[derive(Debug, Clone)]
pub enum FsmInput {
    /// Received a new message from the user.
    UserMessage(String),
    /// LLM stream finished successfully.
    LlmCompleted { calls: Vec<ToolCall> },
    /// LLM stream aborted with an error.
    LlmFailed(String),
    /// A background tool task finished successfully.
    ToolCompleted { id: String, result: String },
    /// A background tool task failed.
    ToolFailed { id: String, error: String },
    /// The user requested to cancel the current operation.
    CancelRequested,
}
```

### 3.3 Core Implementation

The implementation separates pure state transitions from side-effect execution.

```rust
impl<H: HistoryStore> Agent<H> {
    /// Pure state transition logic. Takes the current state and an input,
    /// returns the next state. This method performs NO network or blocking I/O.
    pub fn transition(&self, state: AgentState, input: &FsmInput) -> AgentState {
        // An exhaustive match matrix ensures the compiler forces us to handle
        // every single intersection of (State x Event).
        match (state, input) {
            // --- Normal flow ---
            (AgentState::Idle, FsmInput::UserMessage(_)) => AgentState::Thinking,
            
            (AgentState::Thinking, FsmInput::LlmCompleted { calls }) => {
                if calls.is_empty() {
                    AgentState::Idle
                } else {
                    let pending = calls.iter().map(|c| c.id.clone()).collect();
                    AgentState::ExecutingTools { pending }
                }
            }
            (AgentState::Thinking, FsmInput::LlmFailed(msg)) => AgentState::Faulted(msg.clone()),
            
            (AgentState::ExecutingTools { mut pending }, FsmInput::ToolCompleted { id, .. }) 
            | (AgentState::ExecutingTools { mut pending }, FsmInput::ToolFailed { id, .. }) => {
                pending.remove(id); // Self-verifying membership prevents counter drift
                if pending.is_empty() {
                    AgentState::Thinking
                } else {
                    AgentState::ExecutingTools { pending }
                }
            }

            // --- Cancellations ---
            (_, FsmInput::CancelRequested) => AgentState::Idle,

            // --- Fault Recovery ---
            (AgentState::Faulted(_), FsmInput::UserMessage(_)) => AgentState::Thinking,

            // --- Illegal / Ignored Events (The "Sink" cells) ---
            // Note: ToolCompleted during Thinking is chronologically impossible 
            // since tools are only spawned AFTER LlmCompleted. Such events are dropped/logged.
            (state, _) => {
                tracing::warn!("Unhandled FSM transition: {:?} with {:?}", state, input);
                state // remain unchanged
            }
        }
    }

    /// The core actor event loop. Processes `input_rx`, computes state updates, 
    /// and spawns background tokio tasks for tools and LLM streams.
    pub async fn run_loop(&self, session_id: &str, mut input_rx: mpsc::Receiver<FsmInput>) -> Result<()> {
        todo!("Implement the select! loop and background task spawning")
    }
}
```

## 4. Execution Flow Example
1. The agent starts in `Idle`.
2. A `UserMessage` event arrives via the channel.
3. `transition()` returns `Thinking`. The `run_loop` updates the DB and spawns a `tokio::spawn` task to handle the LLM stream.
4. The background task streams chunks to the UI, then completes, sending `LlmCompleted { calls: [A, B] }` back to the `run_loop`'s channel.
5. `transition()` returns `ExecutingTools { pending: {"A", "B"} }`.
6. `run_loop` spawns two separate `tokio::spawn` tasks for tools A and B. They run concurrently.
7. Tool A finishes, sending `ToolCompleted`. `transition()` removes "A" and returns `ExecutingTools { pending: {"B"} }`.
8. Tool B finishes, sending `ToolCompleted`. `transition()` removes "B", sees pending is now empty, and returns `Thinking`.
9. The `run_loop` spawns a new LLM task to evaluate the tool results.
10. The LLM task finishes with `LlmCompleted { calls: [] }`. `transition()` returns `Idle`. Turn is over.
