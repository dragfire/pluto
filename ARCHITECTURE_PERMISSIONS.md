# Pluto Tool Permission Architecture

## 1. The Origin Problem: The Bash Sandbox Illusion
The permission architecture was born out of a critical security flaw in the initial `bash` tool implementation. The tool attempted to sandbox execution using a string blacklist (e.g., blocking `rm -rf /` and `sudo`), which was trivially bypassed by LLMs wrapping commands in `python -c` or downloading remote scripts. 

Because Pluto is a local coding assistant, strictly containerizing the execution (e.g., in Docker) would sever the agent's access to the user's local compilers, SDKs, and Git state. The industry standard solution for local agents is not a stronger sandbox, but **Honesty and Explicit User Confirmation**.

---

## 2. The Architectural Evolution

### Phase 1: The State Machine Interception
To implement user confirmation, the core engine (`agent.rs`) needed a way to pause without blocking the async runtime on `stdin`. 
- **The Solution:** A pure state machine pattern. When the LLM decides to use a dangerous tool, the engine transitions to `AgentState::AwaitingToolConfirmation` and yields control. The outer CLI loop (or headless driver) catches this state, handles the UI prompt, and then resumes the engine based on the user's input.

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum AgentState {
    AwaitingUser,
    Thinking,
    AwaitingToolConfirmation { calls: Vec<ToolCall> }, // Pauses the engine
    ExecutingTool { calls: Vec<ToolCall> },
    Finished,
}
```

### Phase 2: Capability-Based Policies & Granularity
Hardcoding `if tool.name == "bash"` into the engine violated the Open-Closed Principle.
- **The Solution:** We introduced the concept of intrinsic tool policies (`Read`, `Write`, `Danger`). The `Tool` trait exposes a `policies()` method, allowing the engine to dynamically evaluate risk levels across any plugin. A tool with multiple policies is reduced using "most restrictive wins" (e.g. `[Write, Danger] -> Danger`).

```rust
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum ToolPolicy {
    Read = 1,
    Write = 2,
    Danger = 3,
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &'static str;
    fn policies(&self) -> Vec<ToolPolicy> {
        vec![ToolPolicy::Danger] // Default to maximum safety
    }
    // ...
}
```

### Phase 3: Configuration vs. State (The Scope Dilemma)
When designing the UI prompts ("Allow Once", "Allow Always"), we recognized that mutating an in-memory configuration was a brittle hack. 
- **The Solution:** We decoupled Static Configuration (`pluto.toml`) from Runtime State (SQLite). 
  - **State:** Session-specific overrides ("Allow for this session") are persisted in the SQLite `HistoryStore` to survive reboots, but must include TTLs/expiry to prevent "allow for session" decaying into "allow forever".
  - **Configuration:** Project and Global overrides are written to `.toml` files using `toml_edit` to preserve user comments.

---

## 3. The Final Architecture: Profiles, Overrides, & Trust

The resulting architecture provides a highly ergonomic user experience backed by surgical, fine-grained control.

### Workspace Trust Boundary
Global permissions (`~/.pluto/config.toml`) pose a prompt-injection risk if applied to freshly cloned, untrusted repos. Before evaluating any global `AutoApprove` rules, the engine requires a `Workspace Trust` gate (e.g. `pluto trust`). Untrusted workspaces automatically cap all permissions at `Ask`.

### The UX Layer: Permission Profiles
Users configure the baseline autonomy of the agent using three human-readable profiles in `pluto.toml`:

```rust
#[derive(Debug, Deserialize, Default)]
pub enum PermissionProfile {
    Relaxed,  // Auto-approves everything (Danger)
    #[default]
    Balanced, // Auto-approves Read & Write, prompts for Danger
    Strict,   // Auto-approves Read, prompts for Write & Danger
}

#[derive(Debug, Deserialize)]
pub struct ToolsConfig {
    pub profile: PermissionProfile,
    pub overrides: HashMap<String, ToolPermissionConfig>, 
}
```

### The Power-User Layer: Argument-Level Overrides
To prevent prompt-fatigue in `Balanced` mode, overrides must support argument-level granularity. A user can AutoApprove safe commands (like `npm test`) while retaining the `Ask` prompt for catastrophic commands like `rm -rf`.

```toml
[tools]
profile = "Balanced"

[tools.overrides.bash]
default = "Ask"
# Pattern matching on the arguments string
patterns = { "npm test*" = "AutoApprove", "git status*" = "AutoApprove" }

[tools.overrides.delete_file]
default = "Reject" # Hard-block this tool across all modes
```

### The Security Manager
The central authority that cascades through the scopes to resolve the final permission for a tool.

```rust
impl SecurityManager {
    pub async fn get_permission(&self, session_id: &str, tool: &dyn Tool, args: &str) -> Result<ToolPermission> {
        // 1. Check Workspace Trust boundary
        // 2. Check SQLite for Session Overrides
        // 3. Fall back to Project TOML configs (evaluating Argument Patterns first)
        // 4. Fall back to Global TOML configs...
        // 5. Resolve using tool.policies().iter().max() against the PermissionProfile Baseline
    }
}
```

### The Engine Implementation
The `pluto-engine` remains completely decoupled from UI concerns. Its logic is minimal and robust, failing gracefully so a single rejected tool doesn't crash the entire batch.

```rust
// In agent.rs state machine:
let mut requires_ask = false;

for call in &calls {
    let tool = registry.get(&call.name)?;
    match security_manager.get_permission(session_id, tool, &call.args).await? {
        ToolPermission::AutoApprove => {}
        ToolPermission::Ask => requires_ask = true,
        ToolPermission::Reject => {
            // Do NOT return Err(). Mutate the tool call to immediately return a failure 
            // back to the LLM so it can recover on the next turn.
            call.set_mock_error("Permission denied by SecurityManager"); 
        }
    }
}

if requires_ask {
    AgentState::AwaitingToolConfirmation { calls }
} else {
    AgentState::ExecutingTool { calls }
}
```

The CLI Driver receives `AgentState::AwaitingToolConfirmation`, prompts the user, and uses `security_manager.set_permission()` to apply the user's choice before resuming the engine.
