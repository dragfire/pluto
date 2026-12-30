use std::sync::LazyLock;

use serde_json::json;

use super::*;
use crate::mcp::config::server_for_test as server;

static NO_SECRETS: LazyLock<KnownSecrets> = LazyLock::new(KnownSecrets::default);

fn tool(name: &str, description: &str, input_schema: Value) -> OfferedTool {
    OfferedTool {
        name: name.into(),
        definition: Some(OfferedDefinition {
            description: Some(description.into()),
            input_schema,
        }),
    }
}

fn plain(name: &str) -> OfferedTool {
    tool(name, "", json!({ "type": "object", "properties": {} }))
}

/// An object schema whose compact JSON has exactly this many bytes.
fn schema_of(bytes: usize) -> Value {
    let empty = json!({ "type": "object", "properties": {}, "title": "" });
    let padding = bytes - empty.to_string().len();
    json!({ "type": "object", "properties": {}, "title": "x".repeat(padding) })
}

fn wire_names(list: &McpToolList) -> Vec<&str> {
    list.tools.iter().map(McpToolSpec::wire_name).collect()
}

/// The schema that is kept, or why the tool is left out.
fn check(schema: Value) -> Result<Value, McpToolError> {
    let server = server("");
    let mut collector = ToolCollector::new(&server, &NO_SECRETS);
    collector.add_page([tool("t", "", schema)], None);
    let mut list = collector.finish();
    match (list.tools.pop(), list.failures.pop()) {
        (Some(spec), None) => Ok(spec.input_schema),
        (None, Some(failure)) => Err(failure.reason().clone()),
        other => panic!("{other:?}"),
    }
}

#[test]
fn pages_are_joined_in_order() {
    let server = server("");
    let mut collector = ToolCollector::new(&server, &NO_SECRETS);
    let next = collector.add_page([plain("b"), plain("a")], Some("1".into()));
    assert_eq!(next.as_deref(), Some("1"));
    // An empty page and an empty cursor are both allowed.
    assert_eq!(
        collector.add_page([], Some(String::new())).as_deref(),
        Some("")
    );
    assert_eq!(collector.add_page([plain("c")], None), None);
    let list = collector.finish();
    assert_eq!(wire_names(&list), ["b", "a", "c"]);
    assert_eq!((list.failures.len(), list.partial), (0, None));
}

#[test]
fn a_repeated_cursor_ends_the_list() {
    let server = server("");
    let mut collector = ToolCollector::new(&server, &NO_SECRETS);
    for (name, cursor) in [("a", "1"), ("b", "2")] {
        assert!(
            collector
                .add_page([plain(name)], Some(cursor.into()))
                .is_some()
        );
    }
    assert_eq!(collector.add_page([plain("c")], Some("1".into())), None);
    let list = collector.finish();
    assert_eq!(wire_names(&list), ["a", "b", "c"]);
    assert_eq!(list.partial, Some(PartialList::RepeatedCursor));
}

#[test]
fn the_page_limit_counts_only_a_list_that_goes_on() {
    let server = server("");
    for has_more in [false, true] {
        let mut collector = ToolCollector::new(&server, &NO_SECRETS);
        for page in 1..100 {
            let tools = [plain(&page.to_string())];
            assert!(collector.add_page(tools, Some(page.to_string())).is_some());
        }
        let last = has_more.then(|| "100".to_string());
        assert_eq!(collector.add_page([plain("100")], last), None);
        let list = collector.finish();
        assert_eq!(list.tools.len(), 100);
        let expected = has_more.then_some(PartialList::TooManyPages { max: 100 });
        assert_eq!(list.partial, expected);
    }
}

#[test]
fn the_tool_limit_counts_tools_that_are_not_kept() {
    let server = server("enabled_tools = [\"last\", \"over\"]\n");
    let others = || (0..9_999).map(|index| plain(&index.to_string()));

    let mut collector = ToolCollector::new(&server, &NO_SECRETS);
    collector.add_page(others().chain([plain("last")]), None);
    let list = collector.finish();
    assert_eq!(
        (wire_names(&list), list.partial.clone()),
        (vec!["last"], None)
    );

    let mut collector = ToolCollector::new(&server, &NO_SECRETS);
    let over = others().chain([plain("last"), plain("over")]);
    assert_eq!(collector.add_page(over, Some("1".into())), None);
    let list = collector.finish();
    assert_eq!(wire_names(&list), ["last"]);
    assert_eq!(
        list.partial,
        Some(PartialList::TooManyTools { max: 10_000 })
    );
    // `over` may be in the part that was not read.
    assert_eq!(list.failures, []);
}

#[test]
fn all_definitions_together_are_limited() {
    let server = server("");
    let limit = 1024 * 1024;
    // Each takes 1 + 1023 + 64 * 1024 - 1024 bytes, so 16 fill the limit.
    let entry = |name: char| {
        tool(
            &name.to_string(),
            &"d".repeat(1023),
            schema_of(64 * 1024 - 1024),
        )
    };
    let mut collector = ToolCollector::new(&server, &NO_SECRETS);
    collector.add_page(('a'..='p').map(entry), Some("1".into()));
    assert_eq!(collector.definition_bytes, limit);
    assert_eq!(collector.add_page([plain("q")], Some("2".into())), None);
    let list = collector.finish();
    assert_eq!(list.tools.len(), 16);
    assert_eq!(
        list.partial,
        Some(PartialList::TooLarge { max_bytes: limit })
    );
}

#[test]
fn a_tool_that_is_not_enabled_takes_no_room() {
    let server = server("enabled_tools = [\"small\"]\n");
    let mut collector = ToolCollector::new(&server, &NO_SECRETS);
    let large = (0..100).map(|index| tool(&index.to_string(), "", schema_of(60_000)));
    collector.add_page(large.chain([plain("small")]), None);
    let list = collector.finish();
    assert_eq!(wire_names(&list), ["small"]);
    assert_eq!((list.failures.len(), list.partial), (0, None));
}

#[test]
fn an_enabled_tool_that_is_not_offered_is_a_failure() {
    let server = server("enabled_tools = [\"a\", \"gone\", \"\\u202e\"]\n");
    let mut collector = ToolCollector::new(&server, &NO_SECRETS);
    collector.add_page([plain("a"), plain("b")], None);
    let list = collector.finish();
    assert_eq!(wire_names(&list), ["a"]);
    let failures: Vec<_> = list
        .failures
        .iter()
        .map(|failure| (failure.tool(), failure.reason()))
        .collect();
    assert_eq!(
        failures,
        [
            ("gone", &McpToolError::NotOffered),
            ("\\u{202e}", &McpToolError::NotOffered)
        ]
    );
}

#[test]
fn a_list_that_breaks_off_keeps_what_was_read() {
    let server = server("enabled_tools = [\"a\", \"later\"]\n");
    let mut collector = ToolCollector::new(&server, &NO_SECRETS);
    collector.add_page([plain("a")], Some("1".into()));
    let list = collector.interrupted(McpError::UnexpectedResponse);
    assert_eq!(wire_names(&list), ["a"]);
    assert_eq!(list.failures, []);
    assert_eq!(
        list.partial,
        Some(PartialList::Interrupted(McpError::UnexpectedResponse))
    );
}

#[test]
fn a_bad_tool_fails_beside_the_others() {
    let server = server("");
    let mut collector = ToolCollector::new(&server, &NO_SECRETS);
    let longest = "n".repeat(256);
    let too_long = "n".repeat(257);
    let malformed = OfferedTool {
        name: "broken".into(),
        definition: None,
    };
    collector.add_page(
        [plain(&longest), plain(&too_long), malformed, plain("ok")],
        None,
    );
    let list = collector.finish();
    assert_eq!(wire_names(&list), [longest.as_str(), "ok"]);
    let reasons: Vec<_> = list.failures.iter().map(McpToolFailure::reason).collect();
    assert_eq!(
        reasons,
        [
            &McpToolError::NameTooLong { max: 256 },
            &McpToolError::Malformed
        ]
    );
    assert!(list.failures[0].to_string().len() < 300);
}

#[test]
fn a_usable_schema_is_completed_and_otherwise_kept() {
    let full = json!({
        "type": "object",
        "properties": { "a": { "anyOf": [{ "type": "string" }, { "type": "null" }] } },
        "required": ["a"],
        "$defs": { "x": { "enum": [1] } },
    });
    assert_eq!(check(full.clone()), Ok(full));
    let empty = json!({ "type": "object", "properties": {} });
    assert_eq!(check(json!({})), Ok(empty.clone()));
    assert_eq!(check(json!({ "type": "object" })), Ok(empty));
    // The reference beside a complete object schema is harmless.
    let with_reference = json!({ "type": "object", "properties": {}, "$ref": "#/$defs/x" });
    assert_eq!(check(with_reference.clone()), Ok(with_reference));
}

#[test]
fn a_schema_that_providers_reject_is_a_failure() {
    use SchemaError as E;
    for (schema, expected) in [
        (json!([]), E::NotAnObject),
        (json!("object"), E::NotAnObject),
        (json!(null), E::NotAnObject),
        (json!({ "type": "string" }), E::NotAnObject),
        (json!({ "type": ["object"] }), E::NotAnObject),
        (json!({ "type": ["object", "null"] }), E::NotAnObject),
        (json!({ "type": null }), E::NotAnObject),
        (json!({ "$ref": "#/$defs/a" }), E::TopLevelKeyword("$ref")),
        (
            json!({ "type": "object", "anyOf": [] }),
            E::TopLevelKeyword("anyOf"),
        ),
        (json!({ "oneOf": [] }), E::TopLevelKeyword("oneOf")),
        (json!({ "allOf": [] }), E::TopLevelKeyword("allOf")),
        (json!({ "enum": [{}] }), E::TopLevelKeyword("enum")),
        (json!({ "not": {} }), E::TopLevelKeyword("not")),
        (json!({ "properties": [] }), E::InvalidProperties),
        (json!({ "properties": null }), E::InvalidProperties),
    ] {
        assert_eq!(check(schema.clone()), Err(expected.into()), "{schema}");
    }
}

#[test]
fn a_schema_of_the_largest_size_is_kept() {
    let max = 64 * 1024;
    assert!(check(schema_of(max)).is_ok());
    let expected = McpToolError::Schema(SchemaError::TooLarge { max });
    assert_eq!(check(schema_of(max + 1)), Err(expected));
}

#[test]
fn a_description_is_plain_and_short() {
    for (text, expected) in [
        ("two\nlines\tand a tab\r\n", "two\nlines and a tab\n"),
        ("\u{1b}[31mred\u{0}\u{7f}\u{85}", "[31mred"),
    ] {
        assert_eq!(shortened_description(text), expected);
    }
    let longest = "x".repeat(4096);
    assert_eq!(shortened_description(&longest), longest);
    assert_eq!(
        shortened_description(&"x".repeat(4097)),
        format!("{}...", "x".repeat(4093))
    );
    // A character of two bytes lies across the place of the cut.
    assert_eq!(
        shortened_description(&"é".repeat(3000)),
        format!("{}...", "é".repeat(2046))
    );
    // The last character ends one byte over the limit.
    assert_eq!(
        shortened_description(&format!("{}é", "x".repeat(4095))),
        format!("{}...", "x".repeat(4093))
    );
    // Characters that are left out do not count.
    let padded = format!("{}{longest}", "\u{0}".repeat(9000));
    assert_eq!(shortened_description(&padded), longest);
}
