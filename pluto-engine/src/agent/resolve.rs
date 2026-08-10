use std::collections::HashSet;

use super::spec::{AgentSpec, RESERVED_AGENTS};
use super::{AgentError, Result};

/// Resolves the active built-in or configured agent and rejects ambiguous
/// custom definitions before the runner starts.
pub fn resolve_agent(
    active_name: &str,
    built_in_provider: &str,
    configured: &[AgentSpec],
) -> Result<AgentSpec> {
    if active_name.is_empty() {
        return Err(AgentError::Configuration(
            "active agent name cannot be empty".to_string(),
        ));
    }
    if RESERVED_AGENTS.contains(&active_name) && built_in_provider.is_empty() {
        return Err(AgentError::Configuration(
            "active provider cannot be empty".to_string(),
        ));
    }

    let mut names = HashSet::with_capacity(configured.len());
    for spec in configured {
        if RESERVED_AGENTS.contains(&spec.name.as_str()) {
            return Err(AgentError::Configuration(format!(
                "agent name '{}' is reserved",
                spec.name
            )));
        }
        if !names.insert(spec.name.as_str()) {
            return Err(AgentError::Configuration(format!(
                "duplicate agent name '{}'",
                spec.name
            )));
        }
    }

    let mut spec = match active_name {
        "build" => AgentSpec::build(),
        "plan" => AgentSpec::plan(),
        name => configured
            .iter()
            .find(|spec| spec.name == name)
            .cloned()
            .ok_or_else(|| AgentError::Configuration(format!("unknown agent: {name}")))?,
    };
    if RESERVED_AGENTS.contains(&active_name) {
        spec.provider = built_in_provider.to_string();
    }
    Ok(spec)
}
