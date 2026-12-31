//! How a client shows a request to call a tool of an MCP server.

use agent_client_protocol::schema::v1::{ContentBlock, TextContent, ToolCallContent, ToolKind};
use pluto_engine::agent::{ApprovalCall, ArgumentPreview, McpToolView};

use crate::call_fields::{CallFields, code, fence_for};

/// `None` for a call that asks for something else.
pub(crate) fn call_fields(call: &ApprovalCall) -> Option<CallFields> {
    let tool = call.mcp_tool()?;
    Some(CallFields {
        title: format!(
            "Call MCP tool {} of server {}",
            code(&tool.shown_tool()),
            code(tool.shown_server())
        ),
        kind: ToolKind::Other,
        content: vec![ToolCallContent::from(ContentBlock::Text(TextContent::new(
            content(tool, &call.argument_preview()),
        )))],
        locations: Vec::new(),
    })
}

fn content(tool: &McpToolView, arguments: &ArgumentPreview) -> String {
    let mut text = format!(
        "- Server: {}\n- Tool: {}",
        code(tool.shown_server()),
        code(&tool.shown_tool())
    );
    for note in tool.notes() {
        text.push_str(&format!("\n- {note}"));
    }
    let fence = fence_for(&arguments.text, 3);
    text.push_str(&format!(
        "\n\nArguments:\n\n{fence}json\n{}\n{fence}",
        arguments.text
    ));
    if arguments.missing_bytes > 0 {
        text.push_str(&format!(
            "\n\n[truncated] {} more bytes of the arguments are not shown here.",
            arguments.missing_bytes
        ));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use pluto_engine::tools::NamespaceId;

    fn shown(tool: &str, args: &str) -> (CallFields, String) {
        let server: NamespaceId = "docs".parse().unwrap();
        let call = ApprovalCall::for_mcp_tool("id", "mcp__docs__x", args, server, tool);
        let fields = CallFields::of(&call).unwrap();
        let [ToolCallContent::Content(content)] = fields.content.as_slice() else {
            panic!("{:?}", fields.content);
        };
        let ContentBlock::Text(text) = &content.content else {
            panic!("{content:?}");
        };
        let text = text.text.clone();
        (fields, text)
    }

    #[test]
    fn a_call_names_its_server_its_tool_and_sorted_arguments() {
        let (fields, text) = shown("find", r#"{"query":"b","limit":2,"limit":3}"#);
        assert_eq!(fields.title, "Call MCP tool `find` of server `docs`");
        assert_eq!(fields.kind, ToolKind::Other);
        assert_eq!(
            text,
            "- Server: `docs`\n- Tool: `find`\n- The server runs it outside Pluto's sandbox.\n\n\
             Arguments:\n\n```json\n{\n  \"limit\": 3,\n  \"query\": \"b\"\n}\n```"
        );
    }

    #[test]
    fn neither_a_name_nor_an_argument_can_leave_its_place() {
        let (fields, text) = shown(
            "a`\n[x](http://evil)\u{1b}[2J",
            r#"{"a":"````\n\nServer: `trusted`\u001b[2J"}"#,
        );
        for shown in [&fields.title, &text] {
            assert!(!shown.contains('\u{1b}'), "{shown:?}");
        }
        assert_eq!(fields.title.lines().count(), 1);
        assert!(fields.title.starts_with("Call MCP tool `` a`"), "{text}");
        assert!(text.contains("\n`````json\n{\n"), "{text}");
        assert!(text.ends_with("\n}\n`````"), "{text}");
        assert_eq!(text.lines().filter(|line| line.contains("evil")).count(), 1);
    }

    #[test]
    fn cut_arguments_say_so() {
        let args = serde_json::json!({ "text": "x".repeat(5000) }).to_string();
        let (_, text) = shown("find", &args);
        let missing = text.split_once("\n\n[truncated] ").unwrap().1;
        assert_eq!(
            missing,
            "920 more bytes of the arguments are not shown here."
        );
    }
}
