use std::collections::BTreeMap;

use super::{Tool, ToolOrigin, ToolRegistry, complete_tool_schema};
use crate::agent::ToolFilter;

/// The tools one request exposes, ordered by name.
///
/// It borrows the registry and holds no schema: [`Tool::schema`] may change
/// between requests, so build a new view for each one.
#[derive(Debug)]
pub struct FilteredToolView<'a> {
    tools: BTreeMap<&'a str, &'a dyn Tool>,
    on_demand: bool,
}

impl<'a> FilteredToolView<'a> {
    pub fn new(registry: &'a ToolRegistry, filter: &ToolFilter) -> Self {
        let on_demand = registry
            .values()
            .any(|tool| matches!(tool.origin(), ToolOrigin::McpToolLoadingHelper));
        Self {
            tools: registry
                .values()
                .filter(|tool| filter.admits_registered(registry, tool.as_ref()))
                .map(|tool| (tool.name(), tool.as_ref()))
                .collect(),
            on_demand,
        }
    }

    pub fn schemas(&self) -> Vec<serde_json::Value> {
        self.tools
            .values()
            .filter(|tool| self.is_in_request_tools(**tool))
            .map(|tool| complete_tool_schema(*tool))
            .collect()
    }

    pub fn exposed_names(&self) -> impl Iterator<Item = &str> {
        self.tools
            .values()
            .filter(|tool| !matches!(tool.origin(), ToolOrigin::McpToolLoadingHelper))
            .map(|tool| tool.name())
    }

    /// Names in the provider's tools array. MCP names remain in
    /// `exposed_names` for filtering and history, but on-demand requests list
    /// them in the system message instead.
    pub fn request_tool_names(&self) -> impl Iterator<Item = &str> {
        self.tools
            .values()
            .filter(move |tool| self.is_in_request_tools(**tool))
            .map(|tool| tool.name())
    }

    /// The names of the MCP tools whose definitions are not in the request, by
    /// server and in a fixed order.
    pub fn on_demand_mcp_tools(&self) -> Vec<(String, Vec<String>)> {
        let mut servers: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let left_out = self
            .tools
            .values()
            .filter(|tool| !self.is_in_request_tools(**tool));
        for tool in left_out {
            if let ToolOrigin::Namespace(server) = tool.origin() {
                let tools = servers.entry(server.to_string()).or_default();
                tools.push(tool.name().to_string());
            }
        }
        servers.into_iter().collect()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    fn is_in_request_tools(&self, tool: &dyn Tool) -> bool {
        !self.on_demand || !matches!(tool.origin(), ToolOrigin::Namespace(_))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;

    use super::*;
    use crate::registry::Named;
    use crate::tools::{ExecutionContext, ExecutionGrant, ToolOutput};

    #[derive(Debug)]
    struct SchemaTool(serde_json::Value);

    impl Named for SchemaTool {
        fn name(&self) -> &str {
            "schema_tool"
        }
    }

    #[async_trait]
    impl Tool for SchemaTool {
        fn description(&self) -> &str {
            "test"
        }

        fn schema(&self) -> serde_json::Value {
            self.0.clone()
        }

        async fn execute(
            &self,
            _raw_args: &str,
            _ctx: &ExecutionContext,
            _grant: ExecutionGrant,
        ) -> crate::tools::Result<ToolOutput> {
            Ok(ToolOutput::from(String::new()))
        }
    }

    fn provider_bytes(parameters: &str) -> String {
        let mut registry = ToolRegistry::new();
        registry.add(Arc::new(SchemaTool(
            serde_json::from_str(parameters).unwrap(),
        )));
        serde_json::to_string(&FilteredToolView::new(&registry, &ToolFilter::All).schemas())
            .unwrap()
    }

    #[test]
    fn key_order_does_not_change_schema_bytes_and_array_order_survives() {
        let forward = provider_bytes(
            r#"{"properties":{"a":{"type":"string","enum":["z","a"]},"b":{"type":"string"}},"required":["b","a"],"type":"object"}"#,
        );
        let reversed = provider_bytes(
            r#"{"type":"object","required":["b","a"],"properties":{"b":{"type":"string"},"a":{"enum":["z","a"],"type":"string"}}}"#,
        );

        assert_eq!(forward, reversed);
        assert!(forward.contains(r#""enum":["z","a"]"#), "{forward}");
        assert!(forward.contains(r#""required":["b","a"]"#), "{forward}");
    }

    #[test]
    fn schemas_names_and_membership_agree_for_each_filter() {
        let registry = crate::tools::build_registry();
        let mut registered: Vec<&str> = registry.values().map(|tool| tool.name()).collect();
        registered.sort_unstable();
        let subset = ToolFilter::subset(["read_file", "bash", "not_registered"]).unwrap();

        for (filter, expected) in [
            (ToolFilter::All, registered.clone()),
            (
                subset,
                vec!["bash", "bash_kill", "bash_output", "read_file"],
            ),
        ] {
            let view = FilteredToolView::new(&registry, &filter);
            let schema_names: Vec<String> = view
                .schemas()
                .iter()
                .map(|schema| schema["function"]["name"].as_str().unwrap().to_string())
                .collect();
            let members: Vec<&str> = registered
                .iter()
                .copied()
                .filter(|name| view.contains(name))
                .collect();

            assert_eq!(view.exposed_names().collect::<Vec<_>>(), expected);
            assert_eq!(schema_names, expected);
            assert_eq!(members, expected);
            assert!(!view.contains("not_registered"));
            assert!(!view.contains("read_file_suffix"));
        }
    }
}
