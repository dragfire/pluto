# Refactoring Backlog

This document tracks technical debt and architectural improvements to be implemented.

## 1. Tool Trait Split (Typed + Dyn)
**Target:** `pluto-engine/src/tools/mod.rs`
**Context:** Currently, the `Tool` trait requires every tool implementer to manually generate JSON schemas (`fn schema()`) and parse raw JSON strings (`fn execute()`). This creates boilerplate and stringly-typed execution.

**Action:**
Implement the "Typed + Dyn Trait Split" pattern.

**Exploration & Trade-offs:**
We discussed how to automatically generate JSON schemas and parse arguments without breaking the object-safe `ToolRegistry` (`Registry<dyn Tool>`).
1. **Associated Types (`type Args`):** We explored giving the `Tool` trait an associated type. This provides perfect type safety and eliminates boilerplate, but it breaks object safety (you cannot put `Arc<dyn Tool>` in a generic collection if each tool has a different `Args` type).
2. **Current Approach:** Manually implementing `fn schema()` and parsing raw JSON strings inside `execute()`. This maintains object safety but requires tedious boilerplate for every tool.

**Where we landed:**
We will split the concept into two traits:
1. `DynTool`: An object-safe trait for the registry.
2. `TypedTool`: A developer-facing trait with an associated type for type-safe arguments.
3. A blanket implementation that automatically derives `DynTool` for any type implementing `TypedTool`.

**Final Code Snippets to Implement:**

```rust
use schemars::JsonSchema;
use serde::de::DeserializeOwned;

// 1. The object-safe trait used by your Registry
#[async_trait]
pub trait DynTool: Named + Send + Sync {
    fn description(&self) -> &'static str;
    fn full_schema(&self) -> serde_json::Value; // Returns the full envelope
    async fn execute_raw(&self, raw_args: &str, ctx: &ExecutionContext) -> Result<String>;
}

// 2. The developer-facing trait
#[async_trait]
pub trait TypedTool: Named + Send + Sync {
    type Args: DeserializeOwned + JsonSchema + Send + Sync;
    
    fn description(&self) -> &'static str;
    
    // Notice this takes typed `Args`, not a raw string
    async fn execute(&self, args: Self::Args, ctx: &ExecutionContext) -> Result<String>;
}

// 3. The blanket implementation that writes the boilerplate for you
#[async_trait]
impl<T: TypedTool> DynTool for T {
    fn description(&self) -> &'static str {
        <T as TypedTool>::description(self)
    }

    fn full_schema(&self) -> serde_json::Value {
        let params = schemars::schema_for!(T::Args);
        serde_json::json!({
            "type": "function",
            "function": {
                "name": self.name(),
                "description": self.description(),
                "parameters": params,
            }
        })
    }

    async fn execute_raw(&self, raw_args: &str, ctx: &ExecutionContext) -> Result<String> {
        let args: T::Args = serde_json::from_str(raw_args)?;
        self.execute(args, ctx).await
    }
}
```

This ensures zero schema boilerplate when adding new tools and maintains `Arc<dyn DynTool>` object safety in the registry.

## 2. Tool Policy / Guard Design
**Target:** `pluto-engine/src/tools/mod.rs` & `agent.rs`
**Context:** As autonomous execution expands, the system needs explicit boundaries and approval workflows for destructive or highly-scoped tools (e.g., executing arbitrary bash commands or modifying external states).

**Action:**
1. Implement **Permission Profiles** (`safe`, `standard`, `full`) within `pluto.toml` to globally restrict tool availability.
2. Introduce an `AwaitingToolConfirmation` state in `AgentState` for Human-in-the-Loop (HITL) workflows.
3. Add a `Policy` or `Guard` layer to the `ToolRegistry` that intercepts tool execution. If a tool exceeds the active policy threshold (e.g., bash commands running outside a sandbox), it yields to the `AwaitingToolConfirmation` state instead of proceeding to `ExecutingTool`.
