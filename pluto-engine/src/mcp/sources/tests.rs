use super::*;
use crate::mcp::{McpConfig, McpConfigError};

type Source = (
    McpServerSource,
    (Vec<McpServerConfig>, Vec<McpServerFailure>),
);

fn source(source: McpServerSource, servers: &str) -> Source {
    let config: McpConfig = toml::from_str(&format!("[servers]\n{servers}")).unwrap();
    (source, config.servers())
}

fn stdio(key: &str) -> String {
    format!("\"{key}\" = {{ transport = \"stdio\", command = \"{key}\" }}\n")
}

fn keys(set: &McpServerSet) -> Vec<&str> {
    set.servers
        .iter()
        .map(|(_, server)| server.key().as_str())
        .collect()
}

#[test]
fn a_key_in_two_sources_is_rejected_in_both() {
    let global = source(
        McpServerSource::GlobalConfig,
        &(stdio("both") + &stdio("global")),
    );
    let project = source(
        McpServerSource::ProjectFile,
        &(stdio("both") + &stdio("a-project")),
    );
    let merged = merge_sources([global.clone(), project.clone()]);
    assert_eq!(keys(&merged), ["a-project", "global"]);
    assert_eq!(merged.servers[0].0, McpServerSource::ProjectFile);
    let failures: Vec<_> = merged.failures.iter().map(ToString::to_string).collect();
    assert_eq!(
        failures,
        [
            "MCP server `both` (config.toml, .mcp.json): the name is used in more than one \
             place, so none of these servers is started"
        ]
    );
    assert_eq!(merge_sources([project, global]), merged);
}

#[test]
fn an_entry_that_is_disabled_or_unusable_still_claims_its_key() {
    for claim in [
        "\"x\" = { transport = \"stdio\", command = \"x\", enabled = false }\n",
        "\"x\" = { transport = \"pipe\" }\n",
    ] {
        let merged = merge_sources([
            source(McpServerSource::GlobalConfig, claim),
            source(McpServerSource::AcpSession, &stdio("x")),
        ]);
        assert_eq!(keys(&merged), [""; 0], "{claim}");
        let duplicates = merged
            .failures
            .iter()
            .filter(|failure| *failure.reason() == McpServerError::DuplicateKey)
            .count();
        assert_eq!(duplicates, 1, "{claim}");
    }
}

#[test]
fn a_failure_in_one_source_is_kept_and_is_no_duplicate() {
    let merged = merge_sources([
        source(
            McpServerSource::GlobalConfig,
            &(stdio("ok") + "\"bad\" = { transport = \"pipe\" }\n"),
        ),
        source(McpServerSource::ProjectFile, "\"b d\" = 1\n"),
    ]);
    assert_eq!(keys(&merged), ["ok"]);
    let failures: Vec<_> = merged
        .failures
        .iter()
        .map(|failure| (failure.server(), failure.reason().clone()))
        .collect();
    assert_eq!(failures.len(), 2);
    assert_eq!(failures[0].0, "b d");
    assert_eq!(
        failures[1],
        (
            "bad",
            McpServerError::Config(McpConfigError::UnknownTransport)
        )
    );
}
