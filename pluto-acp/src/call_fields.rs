//! What a client shows of a tool call that needs an approval.

use agent_client_protocol::schema::v1::{ToolCallContent, ToolCallLocation, ToolKind};
use pluto_engine::agent::ApprovalCall;

use crate::{external_files, mcp_call};

/// The parts of a tool call that tell the user what it is about.
#[derive(Debug)]
pub(crate) struct CallFields {
    pub(crate) title: String,
    pub(crate) kind: ToolKind,
    pub(crate) content: Vec<ToolCallContent>,
    pub(crate) locations: Vec<ToolCallLocation>,
}

impl CallFields {
    /// `None` for a call that has no view of its own.
    pub(crate) fn of(call: &ApprovalCall) -> Option<Self> {
        external_files::call_fields(call).or_else(|| mcp_call::call_fields(call))
    }
}

/// A Markdown code span, so that no part of `text` turns into a link or into
/// other markup.
pub(crate) fn code(text: &str) -> String {
    let fence = fence_for(text, 1);
    if text.contains('`') {
        format!("{fence} {text} {fence}")
    } else {
        format!("{fence}{text}{fence}")
    }
}

/// At least `shortest` backticks, and more than `text` has in a row.
pub(crate) fn fence_for(text: &str, shortest: usize) -> String {
    let longest_run = text
        .split(|character| character != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    "`".repeat(shortest.max(longest_run + 1))
}
