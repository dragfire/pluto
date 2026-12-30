use proptest::prelude::*;

use super::*;

fn key(text: &str) -> NamespaceId {
    text.parse().unwrap()
}

fn offer(server: &str, tools: &[&str]) -> (NamespaceId, Vec<McpToolSpec>) {
    let tools = tools
        .iter()
        .enumerate()
        .map(|(index, name)| McpToolSpec::named(name, &index.to_string()))
        .collect();
    (key(server), tools)
}

fn no_name_taken(_: &str) -> bool {
    false
}

#[test]
fn a_name_is_sanitized_and_kept_otherwise() {
    for (server, wire, expected) in [
        ("github", "create_issue", "mcp__github__create_issue"),
        ("github", "a-B_9", "mcp__github__a-B_9"),
        ("github", "a.b/c d", "mcp__github__a_b_c_d"),
        ("github", "é\u{202e}\n", "mcp__github_____"),
        ("github", "", "mcp__github__tool"),
        ("a__b", "c", "mcp__a__b__c"),
    ] {
        assert_eq!(exposed_tool_name(&key(server), wire), expected, "{wire:?}");
    }
}

#[test]
fn only_a_name_over_the_limit_is_cut() {
    let server = key("s");
    // `mcp__s__` takes 8 of the 64 bytes.
    let fits = "x".repeat(56);
    assert_eq!(exposed_tool_name(&server, &fits), format!("mcp__s__{fits}"));
    // The digest is from another implementation of SHA-256.
    let cut = exposed_tool_name(&server, &"x".repeat(57));
    assert_eq!(cut, format!("mcp__s__{}-065b956f", "x".repeat(47)));
}

#[test]
fn cut_names_that_start_the_same_stay_distinct() {
    let server = key(&"s".repeat(32));
    let long = "x".repeat(100);
    let names: HashSet<_> = ["a", "b", ".", "/"]
        .iter()
        .map(|end| exposed_tool_name(&server, &format!("{long}{end}")))
        .collect();
    assert_eq!(names.len(), 4);
}

/// Leaves out the skill and subagent tools, which need a running session.
#[test]
fn no_built_in_tool_has_the_prefix() {
    let registry = crate::tools::build_registry_with_web_search(
        Some(&toml::from_str("enabled = true").unwrap()),
        &crate::credentials::Credentials::default(),
        reqwest::Client::new(),
    )
    .unwrap();
    let names: Vec<_> = registry.items().map(|(name, _)| name).collect();
    assert!(names.contains(&"web_search"), "{names:?}");
    assert!(
        !names.iter().any(|name| name.starts_with(NAMESPACE_PREFIX)),
        "{names:?}"
    );
}

#[test]
fn a_taken_name_is_never_overwritten() {
    let (named, failures) = name_tools([offer("s", &["bash", "free"])], |name| {
        name == "mcp__s__bash"
    });
    let names: Vec<_> = named
        .iter()
        .map(|tool| tool.exposed_name.as_str())
        .collect();
    assert_eq!(names, ["mcp__s__free"]);
    assert_eq!(failures.len(), 1);
    assert_eq!(
        failures[0].to_string(),
        "tool `bash` of MCP server `s`: the name `mcp__s__bash` is already taken"
    );
}

#[test]
fn the_first_by_server_and_wire_name_gets_a_shared_name() {
    // All but `b.c` become `mcp__a__b__c`.
    let servers = [
        offer("a__b", &["c"]),
        offer("a", &["b__c", "b.c", "b_.c", "b._c"]),
    ];
    let expected = name_tools(servers.clone(), no_name_taken);
    let (named, failures) = &expected;
    let named: Vec<_> = named
        .iter()
        .map(|tool| (tool.server.as_str(), tool.spec.wire_name()))
        .collect();
    assert_eq!(named, [("a", "b._c"), ("a", "b.c")]);
    let failed: Vec<_> = failures
        .iter()
        .map(|failure| (failure.server().as_str(), failure.tool()))
        .collect();
    assert_eq!(failed, [("a", "b_.c"), ("a", "b__c"), ("a__b", "c")]);

    let mut reversed = servers;
    reversed.reverse();
    assert_eq!(name_tools(reversed, no_name_taken), expected);
}

#[test]
fn of_two_tools_with_one_wire_name_the_first_listed_is_kept() {
    // Enough of them that an unstable sort would reorder them.
    let names: Vec<_> = ["same", "other"].into_iter().cycle().take(200).collect();
    let (named, failures) = name_tools([offer("s", &names)], no_name_taken);
    let kept: Vec<_> = named
        .iter()
        .map(|tool| (tool.spec.wire_name(), tool.spec.description()))
        .collect();
    assert_eq!(kept, [("other", "1"), ("same", "0")]);
    assert_eq!(failures.len(), 198);
}

#[test]
fn a_hostile_name_is_visible_and_short_in_a_failure() {
    let hostile = format!("\u{202e}\u{1b}[31m{}", "x".repeat(1000));
    let (_, failures) = name_tools([offer("s", &[&hostile, &hostile])], no_name_taken);
    let shown = failures[0].to_string();
    assert!(
        shown.starts_with("tool `\\u{202e}\\u{1b}[31mxxx"),
        "{shown}"
    );
    assert!(shown.len() < 300, "{shown}");
}

proptest! {
    #[test]
    fn every_name_is_one_that_providers_accept(
        server in "[A-Za-z0-9_-]{1,32}",
        wire in any::<String>(),
    ) {
        let name = exposed_tool_name(&key(&server), &wire);
        prop_assert!(name.len() <= 64);
        let prefix = format!("mcp__{server}__");
        prop_assert!(name.starts_with(&prefix));
        prop_assert!(name.len() > prefix.len());
        prop_assert!(
            name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        );
    }
}
