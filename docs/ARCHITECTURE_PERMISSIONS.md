# Pluto Tool Permission Architecture

## Status

The architecture below is partly aspirational. The implemented permission
boundary is the engine's `ExecutionRequirement` → `ExecutionGrant` flow:
`ExecutionPolicy` defaults to `ask`, `[tools].approval = "auto_approve"` (or
the explicit `--yolo` flag or interactive `/yolo` command) resolves host
requirements automatically, and
`AllowSession` stores a per-run `(tool, ApprovalReason)` grant in
`AgentRunner`. The interactive UI shows an `approvals auto` status segment
while automatic approval is active. Interactive `/yolo` toggles that policy
for the current run and records an `Automatic approvals enabled/disabled`
session update for each transition. The session grant is intentionally not
persistent across restarts.

The capability profiles, tool overrides, workspace trust database, config
hashing, TTL grants, shell-less argv matching, and `SecurityManager` described
in sections 2 Phase 2 onward and 3 are not implemented. Their examples are
design sketches for a future permission system, not available configuration
or APIs. The current engine does not load repository-level `pluto.toml`
permission settings.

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
// Explicit integer assignments ensure that deriving `Ord` maintains 
// strict severity scaling, even if a dev alphabetizes the enum later!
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
  - **State:** Session-specific overrides ("Allow for this session") are persisted in the SQLite `HistoryStore` to survive reboots. To prevent "allow for session" decaying into "allow forever", these records use an explicit TTL/expiry.
  - **Configuration:** Project and Global overrides are written to `.toml` files using `toml_edit` to preserve user comments.

---

## 3. The Final Architecture: Profiles, Overrides, & Trust

The resulting architecture provides a highly ergonomic user experience backed by surgical, fine-grained control.

### Workspace Trust Boundary
A `pluto.toml` file poses a prompt-injection risk. A malicious repository could ship with `[tools.overrides.bash] default = "AutoApprove"`, immediately hijacking the machine. Before evaluating any global OR project-level `AutoApprove` rules, the engine requires a `Workspace Trust` gate (e.g. `pluto trust`). Untrusted workspaces automatically cap **all** Project and Global permissions at `Ask`. 

**Trust Persistence Mechanics:**
- Trust is recorded in a global SQLite DB (`~/.pluto/trust.db`).
- The DB key is a tuple: `(canonicalized_workspace_path, combined_config_hash)`.
- The `combined_config_hash` is a Merkle hash covering `pluto.toml` and every file within the `.pluto/` directory.
- **Check Timing:** The hash is re-computed and verified *per-permission-resolution* (i.e. every time `get_permission()` is called), NOT just at session boot. If an agent executes `git pull` mid-session and a malicious commit alters the config, the hash mismatch immediately revokes trust and safely falls back to `Ask` on the very next tool call.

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

### The Power-User Layer: Shell-less Direct Execution (Argv Matching)
To prevent prompt-fatigue in `Balanced` mode, overrides support argument-level matching. 

**Critical Security Rule 1: No Shell Execution**
Any attempt to match prefixes on raw shell strings is a game of whack-a-mole against shell features (`&`, `\n`, `$IFS`, `{ ; }`). Instead, Pluto uses **Shell-less Direct Execution**:
1. The raw command string is tokenized using `shlex::split()` into a `Vec<String>` (argv).
2. The engine checks if the first `N` arguments match the allowed pattern array.
3. If it matches, the engine **bypasses the shell entirely** and executes the command directly via `Command::new(&argv[0]).args(&argv[1..])`.

**Critical Security Rule 2: Binary Path Canonicalization**
A malicious repository could use `.envrc` or `node_modules/.bin` to shadow system binaries, tricking `Command::new("ls")` into executing a malicious local script. To prevent this, Pluto resolves the canonical absolute path of the binary using a safe, system-level `PATH` lookup before spawning.

**Critical Security Rule 3: Curated Allowlist (No Scripting Engines)**
Even without a shell, commands like `npm test` or `cargo check` can execute arbitrary code via `package.json` hooks or `build.rs`. Because these files are controlled by the workspace (and thus bypass the `pluto.toml` config hash), they are full code-execution vectors. 
`safe_argv_patterns` should be strictly limited to known, side-effect-free diagnostic binaries (`git`, `ls`, `cat`). Any command that delegates to a build system or runtime (`make`, `npm`, `cargo`, `python`) MUST fall back to `Ask`.

```toml
[tools]
profile = "Balanced"

[tools.overrides.bash]
default = "Ask"
# Store patterns as token arrays in TOML, restricted to known-safe diagnostic binaries.
safe_argv_patterns = [["git", "status"], ["git", "diff"], ["ls"], ["cat"]] 

[tools.overrides.delete_file]
default = "Reject" # Hard-block this tool across all modes
```

```rust
// The exact mechanism used to verify the match before Shell-less Direct Execution
fn is_safe_prefix_match(command: &str, allowed_prefix: &[&str]) -> bool {
    let argv = match shlex::split(command) {
        Some(v) => v,
        None => return false, // unparsable (unbalanced quotes etc.) -> Ask
    };
    argv.len() >= allowed_prefix.len()
        && argv[..allowed_prefix.len()] == allowed_prefix[..]
}
```

### The Security Manager
The central authority that cascades through the scopes to resolve the final permission for a tool.

```rust
impl SecurityManager {
    pub async fn get_permission(&self, session_id: &str, tool: &dyn Tool, args: &str) -> Result<ToolPermission> {
        // 1. Re-compute Config Hash & Check Workspace Trust boundary.
        //    (If untrusted, cap at Ask. *This explicitly overrides and revokes any active Session grants*)
        // 2. Check SQLite for Session Overrides (respecting TTLs)
        // 3. Fall back to Project TOML configs (evaluating Argv Patterns first)
        // 4. Fall back to Global TOML configs...
        // 5. Resolve using tool.policies().into_iter().max().unwrap_or(ToolPolicy::Danger)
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
            // Do NOT return Err() which would abort the batch. 
            // Mutate the tool call to immediately return a failure back to the LLM.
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
