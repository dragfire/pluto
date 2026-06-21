# DAG YAML Orchestration (Multi-Agent Pipeline)

## Overview
Instead of giving an LLM a `spawn_agent` tool and risking infinite loops or hallucinated communication (the "Swarm" problem), Pluto aims to implement a declarative **Directed Acyclic Graph (DAG)** pipeline. This combines the predictability of CI/CD pipelines (like GitHub Actions) with the intelligence of LLM agents.

By parsing a `pipeline.yaml`, the engine deterministically routes execution between specialized agents across a shared state, serving as a compiled, Rust-native alternative to Python frameworks like LangGraph.

## Example `pipeline.yaml`

```yaml
pipeline:
  name: "Feature Implementation"
  shared_state: "workspace_diff"
  
  nodes:
    - id: planner
      agent: "Architect"
      tools: ["read_file", "search_repo"]
      next: coder

    - id: coder
      agent: "Developer"
      tools: ["write_file", "bash_compile"]
      next: tester

    - id: tester
      agent: "QA"
      tools: ["bash_test"]
      # Conditional routing based on tool execution success
      on_success: review
      on_failure: coder 

    - id: review
      agent: "SecurityReviewer"
      tools: ["read_file"]
      next: finish
```

## How Nodes Communicate

In a strict DAG pipeline, agents **do not** have freeform conversations with each other. Communication is programmatic and handled strictly by the Pipeline Engine via Handoffs and Shared State.

### 1. The Edge Handoff (Passing the Baton)
When a node finishes its work, it yields a final text summary. The Pipeline Engine intercepts this, looks up the `next` edge in the YAML, boots up the next agent, and injects the summary as the first prompt.

* **Node A (Planner) finishes:** *"I have finalized the architecture in types.rs."*
* **Engine boots Node B (Coder) with prompt:** *"The previous node (Planner) completed its task. Its final output was: 'I have finalized the architecture in types.rs'. Begin your implementation phase."*

### 2. The Blackboard (Tool-Mediated Context)
The most robust way for agents to communicate is completely decoupled, relying on the filesystem or database rather than LLM text generation.
1. **Planner Agent** uses a tool: `write_file("blueprint.md")`. It then terminates.
2. **Engine** boots the **Coder Agent**. 
3. **Coder's System Prompt:** *"You are the Coder. Read `blueprint.md` using your tools. Write the implementation."*

### 3. Conditional Edges (The CI/CD Feedback Loop)
Conditional routing allows programmatic rejection.
1. The **Tester Agent** runs `bash_test`. 
2. If the tool returns a non-zero exit code, the Tester yields an error report.
3. The Pipeline Engine follows the `on_failure: coder` edge. It boots the **Coder** back up, appending the Tester's context:
   > *"The QA node rejected your code with the following test failures: `[stderr...]`. Fix the code."*

## Architectural Impact on Pluto
To support this, Pluto's `AgentState` enum will be managed by a higher-level **Pipeline Engine**. This engine will track the DAG execution state, spin up isolated `SqliteStore` sessions for each node, and pass context between them, upgrading Pluto from a pair-programming REPL into a full-blown Agentic CI/CD orchestrator.

---

## Testing the DAG Without Going Bankrupt

Testing a multi-agent orchestrator can vaporize an OpenAI credit balance in an afternoon if an infinite loop occurs. To prevent this, Pluto employs a strict cost-saving testing pyramid:

### 1. Integration Testing ($0)
**WireMock / VCR Playbook**: Point the `OpenAiCompatibleProvider` at a local `wiremock` server that spits out predefined SSE tool-call chunks. This allows thousands of DAG transition tests per second to verify that Node A spawns Node B and edges route correctly, all without using a real LLM.

### 2. Behavioral Testing ($0)
**Ollama Local Models**: Update `pluto.toml` to point the `base_url` to `http://localhost:11434/v1/chat/completions` using models like `llama3-8b` or `phi3`. While they may not write perfect Rust code, they are capable of outputting valid JSON tool calls. This lets you watch agents bounce around the DAG endlessly using only local hardware.

### 3. Model Routing (Penny Pinching)
When running the pipeline against real APIs, never give expensive models to the grunt workers. Route intelligence based on the node's required IQ:
* **Planner Node**: `claude-3.5-sonnet` or `gpt-4o`. High reasoning cost.
* **Coder Node**: `gemini-1.5-flash` or `claude-3-haiku`. Extremely cheap, high speed for repetitive diff application.
* **Tester Node**: `llama3-70b` (via OpenRouter). Cheap analysis of compiler `stderr`.

### 4. Hardcoded Budgets (The Tripwires)
* **Max Iterations**: Enforced per-agent loop.
* **DAG Depth Limit**: If the graph execution hits depth 5, the Pipeline Engine forcefully halts.
* **Dry Run Mode**: A `--dry-run` CLI flag that halts the engine at the `ExecutingTool` state and prints: *"Would have asked LLM for next step based on tool output."*
