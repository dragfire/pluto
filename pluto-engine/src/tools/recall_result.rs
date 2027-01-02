use std::borrow::Cow;
use std::sync::Arc;

use schemars::JsonSchema;
use serde::Deserialize;
use thiserror::Error;

use crate::history::{History, MessageId};
use crate::registry::Named;
use crate::store::{HistoryError, HistoryStore as _};
use crate::tools::{
    ExecutionContext, ExecutionGrant, Tool, ToolInvocation, ToolOutput, ToolRegistry, schema_json,
};

pub(crate) const RECALL_RESULT_TOOL_NAME: &str = "recall_result";

const UNTRUSTED_OPEN: &str = "<untrusted_external_content source=\"";
const UNTRUSTED_OPEN_END: &str = "\">\n";
const UNTRUSTED_CLOSE: &str = "\n</untrusted_external_content>";
const NEXT_OFFSET: &str = "\nNext offset: ";
/// Room for the largest offset.
const OFFSET_DIGITS: usize = 20;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RecallResultArgs {
    #[serde(rename = "ref")]
    #[schemars(rename = "ref")]
    /// A reference from a cleared result's note or from the list after a
    /// summary, such as `r1842`.
    reference: String,
    /// The next offset given by the page before. Omit it for the first page.
    offset: Option<usize>,
}

#[derive(Debug, Error)]
enum RecallResultError {
    #[error("no such result in this session")]
    NoSuchResult,
    #[error("recall_result needs an invocation from this session")]
    MissingInvocation,
    #[error("recall_result offset {offset} is beyond the stored text")]
    OffsetPastEnd { offset: usize },
    #[error("max_output_bytes ({limit}) is too small to show a page of the stored result")]
    OutputLimitTooSmall { limit: usize },
    #[error("history lookup failed: {0}")]
    Store(#[from] HistoryError),
}

#[derive(Debug)]
struct RecallResultTool(Arc<History>);

pub(crate) fn register(registry: &mut ToolRegistry, history: Arc<History>) {
    registry.add(Arc::new(RecallResultTool(history)));
}

impl Named for RecallResultTool {
    fn name(&self) -> &'static str {
        RECALL_RESULT_TOOL_NAME
    }
}

#[async_trait::async_trait]
impl Tool for RecallResultTool {
    fn description(&self) -> &str {
        "Reads a tool result previously stored in this session by its ref. The result is text from the time of the call; files may have changed since. Use offset to request the next page."
    }

    fn schema(&self) -> serde_json::Value {
        schema_json::<RecallResultArgs>()
    }

    async fn execute(
        &self,
        _raw_args: &str,
        _ctx: &ExecutionContext,
        _grant: ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        Err(anyhow::Error::from(RecallResultError::MissingInvocation).into())
    }

    async fn execute_invocation(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
        _grant: ExecutionGrant,
        invocation: &ToolInvocation,
    ) -> crate::tools::Result<ToolOutput> {
        let args: RecallResultArgs = serde_json::from_str(raw_args)?;
        let page = self
            .page(&args, ctx.policy().max_output_bytes(), invocation)
            .await
            .map_err(anyhow::Error::from)?;
        Ok(page.into())
    }
}

impl RecallResultTool {
    async fn page(
        &self,
        args: &RecallResultArgs,
        max_output_bytes: usize,
        invocation: &ToolInvocation,
    ) -> Result<String, RecallResultError> {
        let occurrence = invocation
            .occurrence
            .as_ref()
            .ok_or(RecallResultError::MissingInvocation)?;
        let id = parse_reference(&args.reference).ok_or(RecallResultError::NoSuchResult)?;
        let stored = self
            .0
            .load_tool_result(&occurrence.parent_session_id, id)
            .await?
            .ok_or(RecallResultError::NoSuchResult)?;
        render_page(
            &args.reference,
            &stored.tool_name,
            &stored.message.content,
            args.offset.unwrap_or(0),
            max_output_bytes,
        )
    }
}

/// How the model names the stored result in row `id`.
pub(crate) fn reference(id: MessageId) -> String {
    format!("r{}", id.as_i64())
}

/// The result a `recall_result` call asked for.
pub(crate) fn requested_result(raw_args: &str) -> Option<MessageId> {
    let args: RecallResultArgs = serde_json::from_str(raw_args).ok()?;
    parse_reference(&args.reference)
}

fn parse_reference(text: &str) -> Option<MessageId> {
    let id = MessageId::from(text.strip_prefix('r')?.parse::<i64>().ok()?);
    (id.as_i64() > 0 && text == reference(id)).then_some(id)
}

/// The source and payload of text that is one marked block. The payload of a
/// block holds no `<`, so any part of it can be marked again as it is.
fn marked_block(text: &str) -> Option<(&str, &str)> {
    let (source, rest) = text
        .strip_prefix(UNTRUSTED_OPEN)?
        .split_once(UNTRUSTED_OPEN_END)?;
    let payload = rest.strip_suffix(UNTRUSTED_CLOSE)?;
    (!source.contains('<') && !payload.contains('<')).then_some((source, payload))
}

/// The source of the first marked block anywhere in the text. An error holds
/// such a block between words of Pluto.
fn marked_source(text: &str) -> Option<&str> {
    let (_, rest) = text.split_once(UNTRUSTED_OPEN)?;
    Some(
        rest.split_once(UNTRUSTED_OPEN_END)
            .map(|(source, _)| source)
            .filter(|source| !source.contains(['<', '>', '"', '\n']))
            .unwrap_or("recall_result"),
    )
}

fn render_page(
    reference: &str,
    tool: &str,
    stored: &str,
    offset: usize,
    max_output_bytes: usize,
) -> Result<String, RecallResultError> {
    let tool = crate::markup::escape_attribute(&crate::visible::visible_excerpt(tool, 96));
    let header = format!(
        "Stored result {reference} from tool \"{tool}\" ({} bytes). This text is from the time of the call; files may have changed since.\n",
        stored.len()
    );
    if offset == 0 && header.len() + stored.len() <= max_output_bytes {
        return Ok(format!("{header}{stored}"));
    }

    // A page can begin or end inside a block, so each one is marked as a whole.
    let (source, text) = match marked_block(stored) {
        Some((source, payload)) => (Some(source), Cow::Borrowed(payload)),
        None => match marked_source(stored) {
            Some(source) => (Some(source), Cow::Owned(crate::markup::escape_xml(stored))),
            None => (None, Cow::Borrowed(stored)),
        },
    };
    let (open, close) = match source {
        Some(source) => (
            format!("{UNTRUSTED_OPEN}{source}{UNTRUSTED_OPEN_END}"),
            UNTRUSTED_CLOSE,
        ),
        None => (String::new(), ""),
    };
    let start = match text.char_indices().nth(offset) {
        Some((start, _)) => start,
        None if offset == text.chars().count() => text.len(),
        None => return Err(RecallResultError::OffsetPastEnd { offset }),
    };
    let rest = &text[start..];
    let fixed = header.len() + open.len() + close.len();
    if fixed + rest.len() <= max_output_bytes {
        return Ok(format!("{header}{open}{rest}{close}"));
    }
    let room = max_output_bytes.saturating_sub(fixed + NEXT_OFFSET.len() + OFFSET_DIGITS);
    let page = &rest[..rest.floor_char_boundary(room)];
    if page.is_empty() {
        return Err(RecallResultError::OutputLimitTooSmall {
            limit: max_output_bytes,
        });
    }
    let next = offset + page.chars().count();
    Ok(format!("{header}{open}{page}{close}{NEXT_OFFSET}{next}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::{Message, Role, ToolCallOccurrence};
    use crate::providers::{ToolCall, ToolCallArgs, ToolCallId};
    use crate::tools::{ExecutionContext, ExecutionGrant, ToolInvocation};

    #[test]
    fn reference_parser_requires_a_canonical_positive_row_id() {
        assert_eq!(parse_reference("r12"), Some(MessageId::from(12)));
        for malformed in [
            "",
            "12",
            "r",
            "r0",
            "r-1",
            "r01",
            "r1x",
            "r99999999999999999999",
        ] {
            assert_eq!(parse_reference(malformed), None, "{malformed}");
        }
    }

    #[tokio::test]
    async fn an_unknown_ref_renders_exactly_at_the_tool_error_boundary() {
        let history = Arc::new(History::in_memory().await.unwrap());
        let session_id = "recall-missing-reference";
        let invocation = ToolInvocation {
            occurrence: Some(ToolCallOccurrence {
                parent_session_id: session_id.to_string(),
                issuing_message_id: MessageId::from(1),
                call_id: ToolCallId::from("recall-call"),
            }),
            ..ToolInvocation::default()
        };
        let context = ExecutionContext::with_test_policy(std::env::temp_dir());
        let tool = RecallResultTool(history);

        let error = tool
            .execute_invocation(
                r#"{"ref":"r999"}"#,
                &context,
                ExecutionGrant::sandboxed(),
                &invocation,
            )
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "tool execution failed: no such result in this session"
        );
    }

    /// The text of every page, without its header and next offset.
    fn pages(stored: &str, limit: usize) -> Vec<String> {
        let mut pages = Vec::new();
        let mut offset = 0;
        loop {
            let page = render_page("r7", "a_tool", stored, offset, limit).unwrap();
            assert!(page.len() <= limit, "{} bytes", page.len());
            let (header, body) = page.split_once('\n').unwrap();
            assert!(header.contains(&format!("({} bytes)", stored.len())));
            let Some((body, next)) = body.rsplit_once(NEXT_OFFSET) else {
                pages.push(body.to_string());
                return pages;
            };
            let next = next.parse().unwrap();
            assert!(next > offset);
            offset = next;
            pages.push(body.to_string());
        }
    }

    #[test]
    fn pages_split_multibyte_text_and_fit_the_complete_output_budget() {
        let text = "é🧭".repeat(128);
        for limit in 220..260 {
            let pages = pages(&text, limit);
            assert!(pages.len() > 1);
            assert_eq!(pages.concat(), text);
        }
    }

    #[test]
    fn text_that_fits_is_shown_as_it_was_stored() {
        let text = "x".repeat(100);
        let whole = render_page("r7", "a_tool", &text, 0, 1024).unwrap().len();
        assert_eq!(pages(&text, whole + 50), [text.as_str()]);
        assert_eq!(pages(&text, whole), [text.as_str()]);
        assert_eq!(pages(&text, whole - 1).len(), 2);
    }

    #[test]
    fn every_page_of_marked_text_is_marked_with_its_source() {
        let open = "<untrusted_external_content source=\"mcp:docs:find\">\n";
        let payload = "é&lt;x&gt; ".repeat(100);
        let block = format!("{open}{payload}{UNTRUSTED_CLOSE}");
        let error = format!("MCP server `docs` refused the call:\n{block}\nIt is closed.");
        for (stored, expected) in [
            (&block, payload.clone()),
            (&error, crate::markup::escape_xml(&error)),
        ] {
            let pages = pages(stored, 400);
            assert!(pages.len() > 2);
            let bodies: String = pages
                .iter()
                .map(|page| {
                    let body = page
                        .strip_prefix(open)
                        .and_then(|rest| rest.strip_suffix(UNTRUSTED_CLOSE))
                        .unwrap_or_else(|| panic!("an unmarked page: {page}"));
                    assert!(!body.contains('<'), "{body}");
                    body
                })
                .collect();
            assert_eq!(bodies, expected);
            assert_eq!(super::tests::pages(stored, 8 * 1024), [stored.as_str()]);
        }
    }

    #[test]
    fn a_source_that_cannot_be_read_still_marks_the_page() {
        let stored = format!("{UNTRUSTED_OPEN}a<b\">\n{}", "x".repeat(400));
        for page in pages(&stored, 400) {
            assert!(
                page.starts_with("<untrusted_external_content source=\"recall_result\">\n"),
                "{page}"
            );
        }
    }

    #[test]
    fn an_offset_or_limit_without_a_page_is_an_error() {
        assert!(matches!(
            render_page("r7", "a_tool", "é", 2, 1024),
            Err(RecallResultError::OffsetPastEnd { offset: 2 })
        ));
        assert!(matches!(
            render_page("r7", "a_tool", "text", 0, 64),
            Err(RecallResultError::OutputLimitTooSmall { limit: 64 })
        ));
    }

    #[tokio::test]
    async fn recall_output_has_no_artifacts_or_file_records() {
        let history = Arc::new(History::in_memory().await.unwrap());
        let session_id = "recall-without-file-records";
        let call_id = ToolCallId::from("original-read");
        let issuing_message_id = history
            .append_message_identified(
                session_id,
                Message {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_call_id: None,
                    tool_calls: vec![ToolCall {
                        id: call_id.clone(),
                        name: "read_file".to_string(),
                        args: ToolCallArgs::Object("{}".to_string()),
                    }],
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .unwrap();
        let result_id = history
            .append_message_identified(
                session_id,
                Message {
                    role: Role::Tool,
                    content: "stored file text".to_string(),
                    tool_call_id: Some(call_id.as_str().to_string()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: None,
                },
            )
            .await
            .unwrap();
        let invocation = ToolInvocation {
            occurrence: Some(ToolCallOccurrence {
                parent_session_id: session_id.to_string(),
                issuing_message_id,
                call_id: ToolCallId::from("recall-call"),
            }),
            ..ToolInvocation::default()
        };
        let context = ExecutionContext::with_test_policy(std::env::temp_dir());
        let tool = RecallResultTool(history);

        let output = tool
            .execute_invocation(
                &format!(r#"{{"ref":"r{}"}}"#, result_id.as_i64()),
                &context,
                ExecutionGrant::sandboxed(),
                &invocation,
            )
            .await
            .unwrap();

        assert!(output.content.contains("stored file text"));
        assert!(output.metadata.is_none());
        assert!(output.files.is_empty());
    }
}
