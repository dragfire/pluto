use std::collections::BTreeMap;

use super::{Tool, ToolRegistry, complete_tool_schema};
use crate::agent::ToolFilter;

/// The tools one request exposes, ordered by name.
///
/// It borrows the registry and holds no schema: [`Tool::schema`] may change
/// between requests, so build a new view for each one.
#[derive(Debug)]
pub struct FilteredToolView<'a> {
    tools: BTreeMap<&'a str, &'a dyn Tool>,
}

impl<'a> FilteredToolView<'a> {
    pub fn new(registry: &'a ToolRegistry, filter: &ToolFilter) -> Self {
        Self::matching(registry, |name| filter.is_allowed(name))
    }

    pub(super) fn matching(registry: &'a ToolRegistry, allowed: impl Fn(&str) -> bool) -> Self {
        Self {
            tools: registry
                .values()
                .filter(|tool| allowed(tool.name()))
                .map(|tool| (tool.name(), tool.as_ref()))
                .collect(),
        }
    }

    pub fn schemas(&self) -> Vec<serde_json::Value> {
        self.tools
            .values()
            .map(|tool| complete_tool_schema(*tool))
            .collect()
    }

    pub fn exposed_names(&self) -> impl Iterator<Item = &str> {
        self.tools.keys().copied()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name)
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
        let subset = ToolFilter::Subset(
            ["read_file", "bash", "not_registered"]
                .map(str::to_string)
                .to_vec(),
        );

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
