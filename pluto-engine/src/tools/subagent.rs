//! Provider-neutral tools for delegating work to one-run subagents.
//!
//! The tools own wire parsing and bounded JSON projections. The runtime owns
//! scheduling, child lifetime, persistence, and the operation activity clock
//! behind [`SubagentHost`].

use std::{
    collections::{HashMap, HashSet},
    fmt,
    sync::Arc,
};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{
    agent::{AgentEvent, BudgetUsage},
    identity::{OperationId, SubagentId, WriterId},
    registry::Named,
};

use super::{
    ExecutionContext, ExecutionGrant, Tool, ToolError, ToolInvocation, ToolOutput, ToolRegistry,
    WriteCapability, session_changes::ChangeLedgerHandle,
};

pub use crate::history::{
    SubagentMode as DelegateMode, SubagentTerminalStatus as TerminalStatus, ToolCallOccurrence,
};

pub const MAX_RESULT_IDS: usize = 32;
pub const MAX_CANCEL_IDS: usize = 32;
pub const MAX_STATUS_PAGE_SIZE: usize = 32;
pub const MAX_STATUS_CURSOR_BYTES: usize = 256;
pub const MAX_RESULT_CURSOR_BYTES: usize = 256;
pub const MAX_STATUS_ENTRY_BYTES: usize = 1024;
pub const MAX_STATUS_ENVELOPE_BYTES: usize = 512;
pub const MAX_STATUS_RESPONSE_BYTES: usize = 40 * 1024;
pub const MAX_FAILURE_MESSAGE_BYTES: usize = 512;
pub const MAX_OUTCOME_BYTES: usize = 16 * 1024;
pub const MAX_RESULT_TIMEOUT_SECS: u32 = 300;
pub const MAX_TITLE_BYTES: usize = 120;
const MAX_AGENT_DESCRIPTION_BYTES: usize = 160;
const MAX_AGENT_SCHEMA_DESCRIPTION_BYTES: usize = 4 * 1024;
const MAX_AGENT_SCHEMA_DESCRIPTION_COUNT: usize = 16;
/// The wire name of each registered subagent tool.
///
/// Each `Named::name()` below returns the matching constant rather than its own
/// literal, so the registered name and the published one cannot drift. The
/// names are published because `register_tools` needs a live host, which leaves
/// a caller that only wants to recognize these tools — `runtime.rs`, and the
/// CLI's presentation vocabulary — with no registry to read them from.
pub const DELEGATE: &str = "delegate";
pub const SUBAGENT_STATUS: &str = "subagent_status";
pub const SUBAGENT_SEND: &str = "subagent_send";
pub const SUBAGENT_RESULT: &str = "subagent_result";
pub const SUBAGENT_CANCEL: &str = "subagent_cancel";

pub const SUBAGENT_TOOL_NAMES: [&str; 5] = [
    DELEGATE,
    SUBAGENT_STATUS,
    SUBAGENT_SEND,
    SUBAGENT_RESULT,
    SUBAGENT_CANCEL,
];

pub fn is_subagent_tool(name: &str) -> bool {
    SUBAGENT_TOOL_NAMES.contains(&name)
}

/// Whether the host can mediate delegated approval requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DelegationSupport {
    Full,
    DenyHostCalls,
    Unavailable,
}

/// Capabilities that affect whether delegation tools are registered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DelegationCapability {
    pub approvals: DelegationSupport,
}

impl DelegationCapability {
    pub const fn full() -> Self {
        Self {
            approvals: DelegationSupport::Full,
        }
    }

    pub const fn operation_only() -> Self {
        Self {
            approvals: DelegationSupport::DenyHostCalls,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct SubagentChoice {
    pub name: String,
    pub description: Option<String>,
}

impl fmt::Debug for SubagentChoice {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SubagentChoice")
            .field("name", &self.name)
            .field("has_description", &self.description.is_some())
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubagentStatus {
    Working,
    WaitingApproval,
    WaitingWriter {
        holder: WriterId,
    },
    Cancelling,
    /// `finalization_failed` row with no live owner in the reporting supervisor.
    RecoveryPending,
    Finished(TerminalStatus),
}

#[derive(Clone, PartialEq, Eq)]
pub struct SubagentSnapshot {
    pub id: SubagentId,
    pub ordinal: u16,
    pub agent: String,
    pub title: String,
    pub mode: DelegateMode,
    pub status: SubagentStatus,
}

/// A provider-neutral child lifecycle or output event carried inside the root
/// agent's event stream. Inner events remain boxed and are redacted from Debug
/// because provider output and tool arguments can contain sensitive content.
#[derive(Clone, PartialEq)]
pub enum SubagentEvent {
    Spawned {
        snapshot: SubagentSnapshot,
        occurrence: ToolCallOccurrence,
        model: String,
        child_session_id: String,
    },
    State(SubagentSnapshot),
    Inner(Box<AgentEvent>),
    Terminal {
        snapshot: SubagentSnapshot,
        outcome: SubagentOutcome,
        usage: BudgetUsage,
    },
    Cleanup(Vec<CleanupEvent>),
    ApprovalWithdrawn {
        request_id: String,
    },
    MessageRouted {
        request_id: String,
        text: String,
    },
    MessageRejected {
        request_id: String,
        text: String,
        reason: MessageRejectionReason,
    },
}

impl fmt::Debug for SubagentEvent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawned {
                snapshot,
                occurrence,
                model,
                child_session_id,
            } => formatter
                .debug_struct("Spawned")
                .field("snapshot", snapshot)
                .field("occurrence", occurrence)
                .field("model", model)
                .field("child_session_id", child_session_id)
                .finish(),
            Self::State(snapshot) => formatter.debug_tuple("State").field(snapshot).finish(),
            Self::Inner(event) => formatter
                .debug_struct("Inner")
                .field("event_kind", &std::any::type_name_of_val(event.as_ref()))
                .finish(),
            Self::Terminal {
                snapshot,
                outcome,
                usage,
            } => formatter
                .debug_struct("Terminal")
                .field("snapshot", snapshot)
                .field("outcome", outcome)
                .field("usage", usage)
                .finish(),
            Self::Cleanup(children) => formatter
                .debug_struct("Cleanup")
                .field("child_count", &children.len())
                .finish(),
            Self::ApprovalWithdrawn { .. } => formatter
                .debug_struct("ApprovalWithdrawn")
                .field("request_id", &"[redacted]")
                .finish(),
            Self::MessageRouted { request_id, text } => formatter
                .debug_struct("MessageRouted")
                .field("request_id", &request_id)
                .field("text_bytes", &text.len())
                .finish(),
            Self::MessageRejected {
                request_id,
                text,
                reason,
            } => formatter
                .debug_struct("MessageRejected")
                .field("request_id", &request_id)
                .field("text_bytes", &text.len())
                .field("reason", reason)
                .finish(),
        }
    }
}

impl fmt::Debug for SubagentSnapshot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SubagentSnapshot")
            .field("id", &self.id)
            .field("ordinal", &self.ordinal)
            .field("agent", &self.agent)
            .field("title_bytes", &self.title.len())
            .field("mode", &self.mode)
            .field("status", &self.status)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum StatusScope {
    Ids {
        ids: Vec<SubagentId>,
    },
    Page {
        cursor: Option<String>,
        limit: Option<u8>,
    },
}

impl fmt::Debug for StatusScope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ids { ids } => formatter
                .debug_struct("Ids")
                .field("count", &ids.len())
                .finish(),
            Self::Page { cursor, limit } => formatter
                .debug_struct("Page")
                .field("has_cursor", &cursor.is_some())
                .field("limit", limit)
                .finish(),
        }
    }
}

pub struct StatusSet {
    /// Selected IDs in request or page order, including entries whose
    /// snapshot failed so projection preserves their slot.
    pub ordered_ids: Vec<SubagentId>,
    pub subagents: Vec<SubagentSnapshot>,
    pub failed: Vec<(SubagentId, SubagentError)>,
    /// Page-row failures whose stored ID was not canonical enough to expose.
    pub failed_rows: Vec<(i64, SubagentError)>,
    pub next_cursor: Option<String>,
}

impl fmt::Debug for StatusSet {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StatusSet")
            .field("ordered_id_count", &self.ordered_ids.len())
            .field("subagent_count", &self.subagents.len())
            .field("failure_count", &self.failed.len())
            .field("failed_row_count", &self.failed_rows.len())
            .field("has_next_cursor", &self.next_cursor.is_some())
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResultMode {
    Ready,
    Any,
    All,
}

/// Which children a result request selects. The tool adapter validates and
/// constructs it; the host never infers intent from optional fields.
#[derive(Clone, PartialEq, Eq)]
pub enum ResultScope {
    /// Explicit IDs, resolved root-session-wide.
    Ids { ids: Vec<SubagentId> },
    /// One bounded page of the request's active operation.
    OperationPage {
        cursor: Option<String>,
        limit: Option<u8>,
    },
}

impl fmt::Debug for ResultScope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ids { ids } => formatter
                .debug_struct("Ids")
                .field("count", &ids.len())
                .finish(),
            Self::OperationPage { cursor, limit } => formatter
                .debug_struct("OperationPage")
                .field("has_cursor", &cursor.is_some())
                .field("limit", limit)
                .finish(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResultRequest {
    pub occurrence: ToolCallOccurrence,
    pub operation_id: Option<OperationId>,
    pub scope: ResultScope,
    pub mode: ResultMode,
    pub timeout_secs: Option<u32>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentOutcome {
    pub status: TerminalStatus,
    pub summary: String,
    pub changed_files: ChangedFiles,
    pub verification: Vec<String>,
    pub unresolved: Vec<String>,
    pub truncation: OutcomeTruncation,
}

impl fmt::Debug for SubagentOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SubagentOutcome")
            .field("status", &self.status)
            .field("summary_bytes", &self.summary.len())
            .field("tracked_path_count", &self.changed_files.tracked.len())
            .field("shared_path_count", &self.changed_files.shared.len())
            .field("verification_count", &self.verification.len())
            .field("unresolved_count", &self.unresolved.len())
            .field("truncation", &self.truncation)
            .finish()
    }
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFiles {
    pub tracked: Vec<String>,
    pub shared: Vec<String>,
    pub untracked_writes_possible: bool,
    pub truncated: bool,
}

impl fmt::Debug for ChangedFiles {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ChangedFiles")
            .field("tracked_count", &self.tracked.len())
            .field("shared_count", &self.shared.len())
            .field("untracked_writes_possible", &self.untracked_writes_possible)
            .field("truncated", &self.truncated)
            .finish()
    }
}

/// Build the tracked-write projection for one child and its resolved
/// capability. The ledger never observes writes made through `bash`.
pub fn changed_files_for_writer(
    ledger: &ChangeLedgerHandle,
    writer: &WriterId,
    capability: WriteCapability,
) -> ChangedFiles {
    let changes = ledger.snapshot_for_writer(writer);
    ChangedFiles {
        tracked: changes.tracked,
        shared: changes.shared,
        untracked_writes_possible: capability == WriteCapability::Untracked,
        truncated: changes.truncated,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutcomeTruncation {
    pub summary: bool,
    pub verification: bool,
    pub unresolved: bool,
}

const MAX_OUTCOME_DETAIL_COUNT: usize = 8;
const MAX_OUTCOME_SUMMARY_BYTES: usize = 2048;
const MAX_OUTCOME_DETAIL_BYTES: usize = 512;
const MAX_OUTCOME_PATH_COUNT: usize = 64;

impl SubagentOutcome {
    /// Bound free text and inventories to the one compact outcome shared by
    /// persistence, `delegate`, `subagent_result`, and terminal events.
    pub fn bounded(self) -> Result<Self, serde_json::Error> {
        self.bounded_to_limit(MAX_OUTCOME_BYTES)
    }

    fn bounded_to_limit(mut self, max_outcome_bytes: usize) -> Result<Self, serde_json::Error> {
        let (summary, summary_truncated) =
            bounded_json_text(&self.summary, MAX_OUTCOME_SUMMARY_BYTES);
        self.summary = summary;
        self.truncation.summary |= summary_truncated;

        let (verification, verification_truncated) = bounded_text_list(
            self.verification,
            MAX_OUTCOME_DETAIL_COUNT,
            MAX_OUTCOME_DETAIL_BYTES,
        );
        self.verification = verification;
        self.truncation.verification |= verification_truncated;

        let (unresolved, unresolved_truncated) = bounded_text_list(
            self.unresolved,
            MAX_OUTCOME_DETAIL_COUNT,
            MAX_OUTCOME_DETAIL_BYTES,
        );
        self.unresolved = unresolved;
        self.truncation.unresolved |= unresolved_truncated;

        self.changed_files.tracked.sort();
        self.changed_files.tracked.dedup();
        self.changed_files.shared.sort();
        self.changed_files.shared.dedup();
        let mut path_truncated = self.changed_files.tracked.len() > MAX_OUTCOME_PATH_COUNT;
        self.changed_files.tracked.truncate(MAX_OUTCOME_PATH_COUNT);
        let before_large_path_filter = self.changed_files.tracked.len();
        self.changed_files
            .tracked
            .retain(|path| json_string_encoded_len(path) <= max_outcome_bytes.saturating_sub(256));
        path_truncated |= self.changed_files.tracked.len() != before_large_path_filter;
        let tracked: HashSet<_> = self.changed_files.tracked.iter().cloned().collect();
        let shared_before_filter = self.changed_files.shared.len();
        self.changed_files
            .shared
            .retain(|path| tracked.contains(path));
        path_truncated |= self.changed_files.shared.len() != shared_before_filter;
        self.changed_files.truncated |= path_truncated;

        while encoded_outcome_len(&self)? > max_outcome_bytes {
            if self.changed_files.tracked.pop().is_some() {
                let tracked: HashSet<_> = self.changed_files.tracked.iter().cloned().collect();
                self.changed_files
                    .shared
                    .retain(|path| tracked.contains(path));
                self.changed_files.truncated = true;
                continue;
            }
            if self.unresolved.pop().is_some() {
                self.truncation.unresolved = true;
                continue;
            }
            if self.verification.pop().is_some() {
                self.truncation.verification = true;
                continue;
            }
            if self.summary.is_empty() {
                return Err(outcome_size_error());
            }
            let next_limit = json_string_encoded_len(&self.summary)
                .saturating_sub(32)
                .max(32);
            let (summary, shortened) = bounded_json_text(&self.summary, next_limit);
            if !shortened || summary == self.summary {
                return Err(outcome_size_error());
            }
            self.summary = summary;
            self.truncation.summary |= shortened;
        }
        Ok(self)
    }
}

fn outcome_size_error() -> serde_json::Error {
    serde_json::Error::io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "subagent outcome exceeds its encoded-size limit after all fields are bounded",
    ))
}

fn encoded_outcome_len(outcome: &SubagentOutcome) -> Result<usize, serde_json::Error> {
    serde_json::to_vec(outcome).map(|json| json.len())
}

fn bounded_text_list(
    values: Vec<String>,
    max_count: usize,
    max_encoded_bytes: usize,
) -> (Vec<String>, bool) {
    let mut truncated = values.len() > max_count;
    let mut values = values.into_iter().take(max_count).collect::<Vec<_>>();
    for value in &mut values {
        let (bounded, shortened) = bounded_json_text(value, max_encoded_bytes);
        *value = bounded;
        truncated |= shortened;
    }
    (values, truncated)
}

fn bounded_json_text(value: &str, max_encoded_bytes: usize) -> (String, bool) {
    if json_string_encoded_len(value) <= max_encoded_bytes {
        return (value.to_string(), false);
    }
    const MARKER: &str = "...[truncated]";
    let marker_len = json_string_encoded_len(MARKER);
    let mut result = String::new();
    let mut encoded_len = 2;
    let content_limit = max_encoded_bytes.saturating_sub(marker_len - 2);
    for character in value.chars() {
        let next = json_char_encoded_len(character);
        if encoded_len + next > content_limit {
            break;
        }
        result.push(character);
        encoded_len += next;
    }
    result.push_str(MARKER);
    (result, true)
}

fn json_string_encoded_len(value: &str) -> usize {
    2 + value.chars().map(json_char_encoded_len).sum::<usize>()
}

fn json_char_encoded_len(character: char) -> usize {
    match character {
        '"' | '\\' | '\u{08}' | '\u{0c}' | '\n' | '\r' | '\t' => 2,
        character if character < '\u{20}' => 6,
        character => character.len_utf8(),
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct SpawnRequest {
    pub occurrence: ToolCallOccurrence,
    pub operation_id: Option<OperationId>,
    pub target: SpawnTarget,
    pub prompt: String,
    pub title: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpawnTarget {
    Agent(String),
    Continue(SubagentId),
}

impl fmt::Debug for SpawnRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SpawnRequest")
            .field("occurrence", &self.occurrence)
            .field("operation_id", &self.operation_id)
            .field("target", &self.target)
            .field("prompt_bytes", &self.prompt.len())
            .field("has_title", &self.title.is_some())
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnAccepted {
    pub id: SubagentId,
    pub ordinal: u16,
    pub completion: Option<SubagentCompletion>,
}

/// The durable result of a terminal child, with optional data absent from
/// historical rows kept separate from the bounded report body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubagentCompletion {
    pub outcome: SubagentOutcome,
    pub metrics: Option<SubagentCompletionMetrics>,
}

/// Usage and elapsed time confirmed by durable child finalization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubagentCompletionMetrics {
    pub reported_input_tokens: u64,
    pub reported_output_tokens: u64,
    pub elapsed_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRoute {
    Steered,
}

/// Why a live child rejected a steering message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRejectionReason {
    QueueFull,
    PayloadTooLarge,
    DuplicatePending,
    AdmissionClosed,
    PersistenceFailed,
}

/// The outcome of routing an exact child approval decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalRouteOutcome {
    /// The request is closed. A call given an answer it was not offered was
    /// refused, and so was every call if the answers did not name exactly the
    /// waiting ones.
    Applied,
    Withdrawn,
    AlreadyResolved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelOutcome {
    Cancelled,
    Killed,
    AlreadyFinished,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupIncompleteReason {
    ProducerStopPending,
    MutationsStillRunning,
    FinalizationPending,
    EventRelayPending,
}

/// One child handled while an operation closes its delegation admission.
#[derive(Clone)]
pub struct ChildCleanup {
    pub id: SubagentId,
    pub outcome: ChildCleanupOutcome,
}

impl fmt::Debug for ChildCleanup {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ChildCleanup")
            .field("id", &self.id)
            .field("outcome", &self.outcome)
            .finish()
    }
}

/// The terminal or bounded-incomplete result for one child cleanup attempt.
#[derive(Clone)]
pub enum ChildCleanupOutcome {
    Finalized,
    FinalizationFailed(Arc<crate::history::HistoryError>),
    Aborted,
    Panicked(String),
    Incomplete(CleanupIncompleteReason),
}

impl fmt::Debug for ChildCleanupOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Finalized => formatter.write_str("Finalized"),
            Self::FinalizationFailed(_) => formatter.write_str("FinalizationFailed"),
            Self::Aborted => formatter.write_str("Aborted"),
            Self::Panicked(_) => formatter.write_str("Panicked"),
            Self::Incomplete(reason) => formatter.debug_tuple("Incomplete").field(reason).finish(),
        }
    }
}

impl ChildCleanupOutcome {
    /// Build a panic outcome with a bounded, visibly truncated message.
    pub fn panicked(message: impl AsRef<str>) -> Self {
        Self::Panicked(bounded_json_text(message.as_ref(), MAX_FAILURE_MESSAGE_BYTES).0)
    }
}

/// Per-child outcomes from atomically closing an operation and cancelling its children.
#[derive(Clone, Debug, Default)]
pub struct CleanupReport {
    pub children: Vec<ChildCleanup>,
}

/// Secret-safe lifecycle projection for cleanup events.
#[derive(Clone, PartialEq, Eq)]
pub struct CleanupEvent {
    pub id: SubagentId,
    pub outcome: CleanupEventOutcome,
}

impl fmt::Debug for CleanupEvent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CleanupEvent")
            .field("id", &self.id)
            .field("outcome", &self.outcome)
            .finish()
    }
}

/// Render-independent cleanup category. Persistence and producer failures are
/// represented without carrying their potentially sensitive source errors.
#[derive(Clone, PartialEq, Eq)]
pub enum CleanupEventOutcome {
    Finalized,
    FinalizationFailed,
    Aborted,
    Panicked { message_bytes: usize },
    Incomplete(CleanupIncompleteReason),
}

impl fmt::Debug for CleanupEventOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Finalized => formatter.write_str("Finalized"),
            Self::FinalizationFailed => formatter.write_str("FinalizationFailed"),
            Self::Aborted => formatter.write_str("Aborted"),
            Self::Panicked { message_bytes } => formatter
                .debug_struct("Panicked")
                .field("message_bytes", message_bytes)
                .finish(),
            Self::Incomplete(reason) => formatter.debug_tuple("Incomplete").field(reason).finish(),
        }
    }
}

impl From<&ChildCleanup> for CleanupEvent {
    fn from(child: &ChildCleanup) -> Self {
        let outcome = match &child.outcome {
            ChildCleanupOutcome::Finalized => CleanupEventOutcome::Finalized,
            ChildCleanupOutcome::FinalizationFailed(_) => CleanupEventOutcome::FinalizationFailed,
            ChildCleanupOutcome::Aborted => CleanupEventOutcome::Aborted,
            ChildCleanupOutcome::Panicked(message) => CleanupEventOutcome::Panicked {
                message_bytes: message.len(),
            },
            ChildCleanupOutcome::Incomplete(reason) => CleanupEventOutcome::Incomplete(*reason),
        };
        Self {
            id: child.id.clone(),
            outcome,
        }
    }
}

/// Runtime-owned operation cleanup, separated from tool wire handling.
#[async_trait]
pub trait SubagentCleanup: Send + Sync + fmt::Debug {
    /// Atomically closes spawn admission for `operation` and requests
    /// finalization for each owned child. Waits to the runtime's shared bound,
    /// then reports per-child failures while retaining incomplete producers
    /// and finalizers in the supervisor.
    async fn close_and_cancel(&self, operation: OperationId) -> CleanupReport;
}

/// Safe, stable failures returned across the host/tool boundary.
#[derive(Clone, Error)]
pub enum SubagentError {
    #[error("unknown subagent {0}")]
    UnknownSubagent(SubagentId),
    #[error("invalid subagent id")]
    InvalidSubagentId,
    #[error("subagent {0} has finished")]
    SubagentFinished(SubagentId),
    #[error("subagent {0} is registered but has no live owner in this runtime")]
    SubagentInProgress(SubagentId),
    #[error("unknown agent {name}; available agents: {available:?}")]
    UnknownAgent {
        name: String,
        available: Vec<String>,
    },
    #[error("subagent concurrency limit reached ({live}/{max})")]
    ConcurrencyLimit { live: usize, max: usize },
    #[error("requested {requested} result ids; expected 1 through {max}")]
    InvalidResultIdCount { requested: usize, max: usize },
    #[error("result ids cannot be combined with a cursor or limit")]
    InvalidResultScope,
    #[error("requested result page size {requested}; expected 1 through {max}")]
    InvalidResultPageLimit { requested: usize, max: usize },
    #[error("invalid or expired result cursor")]
    InvalidResultCursor,
    #[error("requested {requested} cancellation ids; expected 1 through {max}")]
    InvalidCancelIdCount { requested: usize, max: usize },
    #[error("status ids cannot be combined with a cursor or limit")]
    InvalidStatusScope,
    #[error("requested {requested} status ids; expected 1 through {max}")]
    InvalidStatusIdCount { requested: usize, max: usize },
    #[error("requested status page size {requested}; maximum is {max}")]
    InvalidStatusPageLimit { requested: usize, max: usize },
    #[error("invalid or expired status cursor")]
    InvalidStatusCursor,
    #[error("the status entry exceeds its size limit")]
    StatusEntryTooLarge,
    #[error("result timeout must not exceed {max} seconds")]
    InvalidTimeout { max: u32 },
    #[error("the operation is closed for new subagents")]
    OperationClosed { operation: OperationId },
    #[error("subagent {0} is stopping")]
    SubagentStopping(SubagentId),
    #[error("subagent {id} rejected the steering message: {reason:?}")]
    MessageRejected {
        id: SubagentId,
        reason: MessageRejectionReason,
    },
    #[error("subagent {0} could not persist its steering message")]
    MessagePersistenceFailed(SubagentId),
    #[error("subagent cleanup is incomplete: {reason:?}")]
    CleanupIncomplete { reason: CleanupIncompleteReason },
    #[error(
        "detached mode has been removed. Omit mode and call subagent_result to retrieve the report."
    )]
    DetachedUnavailable,
    #[error(
        "await mode has been removed. Omit mode and call subagent_result to retrieve the report."
    )]
    AwaitUnsupported,
    #[error("subagent startup failed")]
    Spawn(#[source] Arc<crate::runtime::RuntimeError>),
    #[error("subagent result persistence failed")]
    Persistence(#[source] Arc<crate::history::HistoryError>),
    #[error("the subagent host is unavailable")]
    HostGone,
    #[error("the tool call has no persisted occurrence metadata")]
    MissingOccurrence,
    #[error("the tool call has no accepted operation metadata")]
    MissingOperation,
    #[error("the subagent prompt must not be empty")]
    EmptyPrompt,
    #[error("delegate requires either agent or continue_from, but not both")]
    InvalidContinuationRequest,
    #[error("subagent {0} is not an available finished continuation target")]
    ContinuationUnavailable(SubagentId),
    #[error("subagent {0} has not finished and cannot be continued yet")]
    ContinuationNotFinished(SubagentId),
    #[error("subagent conversation already has an active run {0}")]
    ContinuationInProgress(SubagentId),
    #[error("the steering message must not be empty or whitespace")]
    EmptyMessage,
    #[error("the host returned an invalid response")]
    InvalidHostResponse,
}

impl SubagentError {
    fn code(&self) -> &'static str {
        match self {
            Self::UnknownSubagent(_) => "UnknownSubagent",
            Self::InvalidSubagentId => "InvalidSubagentId",
            Self::SubagentFinished(_) => "SubagentFinished",
            Self::SubagentInProgress(_) => "SubagentInProgress",
            Self::UnknownAgent { .. } => "UnknownAgent",
            Self::ConcurrencyLimit { .. } => "ConcurrencyLimit",
            Self::InvalidResultIdCount { .. } => "InvalidResultIdCount",
            Self::InvalidResultScope => "InvalidResultScope",
            Self::InvalidResultPageLimit { .. } => "InvalidResultPageLimit",
            Self::InvalidResultCursor => "InvalidResultCursor",
            Self::InvalidCancelIdCount { .. } => "InvalidCancelIdCount",
            Self::InvalidStatusScope => "InvalidStatusScope",
            Self::InvalidStatusIdCount { .. } => "InvalidStatusIdCount",
            Self::InvalidStatusPageLimit { .. } => "InvalidStatusPageLimit",
            Self::InvalidStatusCursor => "InvalidStatusCursor",
            Self::StatusEntryTooLarge => "StatusEntryTooLarge",
            Self::InvalidTimeout { .. } => "InvalidTimeout",
            Self::OperationClosed { .. } => "OperationClosed",
            Self::SubagentStopping(_) => "SubagentStopping",
            Self::MessageRejected { .. } => "MessageRejected",
            Self::MessagePersistenceFailed(_) => "MessagePersistenceFailed",
            Self::CleanupIncomplete { .. } => "CleanupIncomplete",
            Self::DetachedUnavailable => "DetachedUnavailable",
            Self::AwaitUnsupported => "AwaitUnsupported",
            Self::Spawn(_) => "Spawn",
            Self::Persistence(_) => "Persistence",
            Self::HostGone => "HostGone",
            Self::MissingOccurrence => "MissingOccurrence",
            Self::MissingOperation => "MissingOperation",
            Self::EmptyPrompt => "EmptyPrompt",
            Self::InvalidContinuationRequest => "InvalidContinuationRequest",
            Self::ContinuationUnavailable(_) => "ContinuationUnavailable",
            Self::ContinuationNotFinished(_) => "ContinuationNotFinished",
            Self::ContinuationInProgress(_) => "ContinuationInProgress",
            Self::EmptyMessage => "EmptyMessage",
            Self::InvalidHostResponse => "InvalidHostResponse",
        }
    }

    fn failure(&self) -> SubagentFailure {
        let (message, _) = bounded_json_text(&self.to_string(), MAX_FAILURE_MESSAGE_BYTES);
        SubagentFailure {
            code: self.code().to_string(),
            message,
        }
    }
}

impl fmt::Debug for SubagentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("SubagentError")
            .field(&self.code())
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentFailure {
    pub code: String,
    pub message: String,
}

impl fmt::Debug for SubagentFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SubagentFailure")
            .field("code", &self.code)
            .field("message_bytes", &self.message.len())
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct ResultSet {
    pub finished: Vec<(SubagentId, SubagentOutcome)>,
    pub pending: Vec<SubagentId>,
    pub failed: Vec<(SubagentId, SubagentError)>,
    pub timed_out: bool,
    /// Present exactly for [`ResultScope::OperationPage`] responses.
    pub page: Option<ResultPage>,
}

/// Page-only data for an operation-scoped result response.
#[derive(Clone)]
pub struct ResultPage {
    /// Selected IDs in page order. Rows whose stored ID was not canonical
    /// enough to expose appear in `failed_rows` instead.
    pub ordered_ids: Vec<SubagentId>,
    /// Page-row failures keyed by the raw stored ordinal.
    pub failed_rows: Vec<(i64, SubagentError)>,
    pub next_cursor: Option<String>,
}

impl fmt::Debug for ResultPage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResultPage")
            .field("ordered_id_count", &self.ordered_ids.len())
            .field("failed_row_count", &self.failed_rows.len())
            .field("has_next_cursor", &self.next_cursor.is_some())
            .finish()
    }
}

/// Runtime-owned subagent operations consumed by the five registered tools.
#[async_trait]
pub trait SubagentHost: Send + Sync + std::fmt::Debug {
    async fn spawn(&self, request: SpawnRequest) -> Result<SpawnAccepted, SubagentError>;
    async fn status(&self, scope: StatusScope) -> Result<StatusSet, SubagentError>;
    async fn send(&self, id: &SubagentId, text: String) -> Result<MessageRoute, SubagentError>;
    async fn collect(&self, request: ResultRequest) -> Result<ResultSet, SubagentError>;
    async fn cancel(
        &self,
        ids: &[SubagentId],
    ) -> Result<Vec<(SubagentId, Result<CancelOutcome, SubagentError>)>, SubagentError>;
    fn roster(&self) -> Vec<SubagentChoice>;
}

/// Register the complete agent-facing tool surface for a live host.
pub fn register_tools(
    registry: &mut ToolRegistry,
    host: Arc<dyn SubagentHost>,
    capability: DelegationCapability,
) {
    if capability.approvals == DelegationSupport::Unavailable {
        return;
    }
    registry.add(Arc::new(DelegateTool {
        host: Arc::clone(&host),
    }));
    registry.add(Arc::new(SubagentStatusTool {
        host: Arc::clone(&host),
    }));
    registry.add(Arc::new(SubagentSendTool {
        host: Arc::clone(&host),
    }));
    registry.add(Arc::new(SubagentResultTool {
        host: Arc::clone(&host),
    }));
    registry.add(Arc::new(SubagentCancelTool { host }));
}

#[derive(Debug)]
struct DelegateTool {
    host: Arc<dyn SubagentHost>,
}

impl Named for DelegateTool {
    fn name(&self) -> &'static str {
        DELEGATE
    }
}

#[derive(Debug, Deserialize)]
struct DelegateArgs {
    agent: Option<String>,
    prompt: String,
    // Older callers can still pass the former spawn mode explicitly.
    #[serde(default)]
    mode: DelegateRequestMode,
    title: Option<String>,
    continue_from: Option<SubagentId>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum DelegateRequestMode {
    Await,
    #[default]
    Spawn,
    Detached,
}

fn agent_schema_description(choices: &[SubagentChoice]) -> String {
    let mut description = String::from(
        "Choose one agent for a new child, or use continue_from to continue a finished child conversation. Catalog descriptions are hints; each line is bounded.",
    );
    let mut included = 0;
    for choice in choices {
        let Some(detail) = choice
            .description
            .as_deref()
            .filter(|detail| !detail.is_empty())
        else {
            continue;
        };
        if included == MAX_AGENT_SCHEMA_DESCRIPTION_COUNT {
            break;
        }
        let (name, _) = bounded_json_text(&choice.name, MAX_TITLE_BYTES);
        let (detail, _) = bounded_json_text(detail, MAX_AGENT_DESCRIPTION_BYTES);
        let candidate = format!("{description}\n- {name}: {detail}");
        if json_string_encoded_len(&candidate) > MAX_AGENT_SCHEMA_DESCRIPTION_BYTES {
            break;
        }
        description = candidate;
        included += 1;
    }
    description
}

#[async_trait]
impl Tool for DelegateTool {
    fn description(&self) -> &'static str {
        "Runs a named subagent with the given prompt and returns its ID. To continue a finished subagent conversation, pass continue_from and a follow-up prompt instead of agent. Each follow-up gets a new ID and report while sharing that conversation history. Normal completion waits for operation-owned children and adds a notice pointing to each stored report, which subagent_result retrieves in full. Cancelling or exhausting the operation budget cancels its owned children."
    }

    fn schema(&self) -> serde_json::Value {
        let mut choices = self.host.roster();
        choices.sort_by(|left, right| left.name.cmp(&right.name));
        choices.dedup_by(|left, right| left.name == right.name);
        let agent_description = agent_schema_description(&choices);
        serde_json::json!({
            "type": "object",
            "properties": {
                "agent": {
                    "type": "string",
                    "enum": choices.iter().map(|choice| choice.name.as_str()).collect::<Vec<_>>(),
                    "description": agent_description
                },
                "prompt": {"type": "string", "minLength": 1},
                "title": {"type": "string", "maxLength": MAX_TITLE_BYTES},
                "continue_from": {
                    "type": "string",
                    "description": "Finished subagent id whose existing conversation should continue"
                }
            },
            "oneOf": [
                {"required": ["agent", "prompt"], "not": {"required": ["continue_from"]}},
                {"required": ["continue_from", "prompt"], "not": {"required": ["agent"]}}
            ],
            "additionalProperties": false
        })
    }

    async fn execute(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
        grant: ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        self.execute_invocation(raw_args, ctx, grant, &ToolInvocation::default())
            .await
    }

    async fn execute_invocation(
        &self,
        raw_args: &str,
        _ctx: &ExecutionContext,
        _grant: ExecutionGrant,
        invocation: &ToolInvocation,
    ) -> crate::tools::Result<ToolOutput> {
        let args: DelegateArgs = serde_json::from_str(raw_args)?;
        if args.prompt.trim().is_empty() {
            return Err(tool_error(SubagentError::EmptyPrompt));
        }
        let target = match (args.agent, args.continue_from) {
            (Some(agent), None) => SpawnTarget::Agent(agent),
            (None, Some(id)) => SpawnTarget::Continue(id),
            _ => return Err(tool_error(SubagentError::InvalidContinuationRequest)),
        };
        match args.mode {
            DelegateRequestMode::Await => {
                return Err(tool_error(SubagentError::AwaitUnsupported));
            }
            DelegateRequestMode::Detached => {
                return Err(tool_error(SubagentError::DetachedUnavailable));
            }
            DelegateRequestMode::Spawn => {}
        }
        let occurrence = invocation
            .occurrence
            .clone()
            .ok_or_else(|| tool_error(SubagentError::MissingOccurrence))?;
        if invocation.operation_id.is_none() {
            return Err(tool_error(SubagentError::MissingOperation));
        }
        let title = args
            .title
            .map(|title| bounded_raw_text(&title, MAX_TITLE_BYTES));
        let accepted = self
            .host
            .spawn(SpawnRequest {
                occurrence,
                operation_id: invocation.operation_id,
                target,
                prompt: args.prompt,
                title,
            })
            .await
            .map_err(tool_error)?;
        let outcome = accepted
            .completion
            .as_ref()
            .map(|completion| completion.outcome.clone().bounded())
            .transpose()?;
        let output = serde_json::json!({
            "id": accepted.id,
            "ordinal": accepted.ordinal,
            "outcome": outcome
        });
        output_json(output)
    }
}

#[derive(Debug)]
struct SubagentStatusTool {
    host: Arc<dyn SubagentHost>,
}

impl Named for SubagentStatusTool {
    fn name(&self) -> &'static str {
        SUBAGENT_STATUS
    }
}

#[derive(Debug, Deserialize)]
struct StatusArgs {
    ids: Option<Vec<String>>,
    cursor: Option<String>,
    limit: Option<u8>,
}

#[async_trait]
impl Tool for SubagentStatusTool {
    fn description(&self) -> &'static str {
        concat!(
            "Returns activity or terminal states (`working`, `waiting_approval`, ",
            "`waiting_writer`, `cancelling`, or finished) for explicit ids or one ",
            "bounded page. It never includes report bodies. Explicit `ids` cannot ",
            "be combined with `cursor` or `limit` (`InvalidStatusScope`). Page rows ",
            "without a validated id appear under `failed_rows` by ordinal."
        )
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "ids": {
                    "type": "array",
                    "items": {"type": "string"},
                    "minItems": 1,
                    "maxItems": MAX_RESULT_IDS,
                    "description": "Explicit IDs cannot be combined with cursor or limit."
                },
                "cursor": {
                    "type": "string",
                    "maxLength": MAX_STATUS_CURSOR_BYTES,
                    "description": "Page continuation; omit ids when using it."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_STATUS_PAGE_SIZE,
                    "description": "Page size; omit ids when using it."
                }
            },
            "additionalProperties": false
        })
    }

    async fn execute(
        &self,
        raw_args: &str,
        _ctx: &ExecutionContext,
        _grant: ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        let args: StatusArgs = serde_json::from_str(raw_args)?;
        let scope = match args.ids {
            Some(ids) => {
                validate_id_count(
                    ids.len(),
                    MAX_RESULT_IDS,
                    SubagentError::InvalidStatusIdCount {
                        requested: ids.len(),
                        max: MAX_RESULT_IDS,
                    },
                )?;
                if args.cursor.is_some() || args.limit.is_some() {
                    return Err(tool_error(SubagentError::InvalidStatusScope));
                }
                StatusScope::Ids {
                    ids: deduplicate(parse_ids(ids)?),
                }
            }
            None => {
                validate_cursor(args.cursor.as_deref())?;
                if let Some(limit) = args.limit
                    && (limit == 0 || usize::from(limit) > MAX_STATUS_PAGE_SIZE)
                {
                    return Err(tool_error(SubagentError::InvalidStatusPageLimit {
                        requested: usize::from(limit),
                        max: MAX_STATUS_PAGE_SIZE,
                    }));
                }
                StatusScope::Page {
                    cursor: args.cursor,
                    limit: args.limit,
                }
            }
        };
        let expected_ids = match &scope {
            StatusScope::Ids { ids } => Some(ids.clone()),
            StatusScope::Page { .. } => None,
        };
        let set = self.host.status(scope).await.map_err(tool_error)?;
        let projected = project_status(set, expected_ids.as_deref())?;
        output_json(projected)
    }
}

#[derive(Debug)]
struct SubagentSendTool {
    host: Arc<dyn SubagentHost>,
}

impl Named for SubagentSendTool {
    fn name(&self) -> &'static str {
        SUBAGENT_SEND
    }
}

#[derive(Debug, Deserialize)]
struct SendArgs {
    id: String,
    text: String,
}

#[async_trait]
impl Tool for SubagentSendTool {
    fn description(&self) -> &'static str {
        "Sends a steering message to a running subagent. Finished or stopping subagents reject messages."
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "id": {"type": "string"},
                "text": {"type": "string", "minLength": 1}
            },
            "required": ["id", "text"],
            "additionalProperties": false
        })
    }

    async fn execute(
        &self,
        raw_args: &str,
        _ctx: &ExecutionContext,
        _grant: ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        let args: SendArgs = serde_json::from_str(raw_args)?;
        if args.text.trim().is_empty() {
            return Err(tool_error(SubagentError::EmptyMessage));
        }
        let id = parse_id(args.id)?;
        let route = self.host.send(&id, args.text).await.map_err(tool_error)?;
        output_json(serde_json::json!({"route": route}))
    }
}

#[derive(Debug)]
struct SubagentResultTool {
    host: Arc<dyn SubagentHost>,
}

impl Named for SubagentResultTool {
    fn name(&self) -> &'static str {
        SUBAGENT_RESULT
    }
}

#[derive(Debug, Deserialize)]
struct ResultArgs {
    ids: Option<Vec<String>>,
    cursor: Option<String>,
    // Wider than the host's `u8` so an oversized page limit is the typed
    // `InvalidResultPageLimit` rather than a deserialization failure.
    limit: Option<u64>,
    mode: ResultMode,
    timeout_secs: Option<u32>,
}

/// Omitted-ID collection is operation-scoped even for `ready`; explicit IDs
/// need an operation only to wait.
fn result_requires_operation(scope: &ResultScope, mode: ResultMode) -> bool {
    match scope {
        ResultScope::Ids { .. } => mode != ResultMode::Ready,
        ResultScope::OperationPage { .. } => true,
    }
}

#[async_trait]
impl Tool for SubagentResultTool {
    fn description(&self) -> &'static str {
        concat!(
            "Returns finished outcomes, bare pending IDs, and per-ID failures. ",
            "With `ids`, it looks up those children anywhere in this session. ",
            "Without `ids`, it returns one page of the children this operation ",
            "spawned, including finished and retired ones, so you do not need to ",
            "remember every ID: repeat the call with the returned `next_cursor` ",
            "as `cursor` (and optionally `limit`) until `next_cursor` is absent. ",
            "Page rows without a valid ID appear in `failed_rows` by ordinal. ",
            "`ids` cannot be combined with `cursor` or `limit` ",
            "(`InvalidResultScope`). `mode` is required. `ready` returns ",
            "immediately; its pending IDs contain no activity states. Use ",
            "`subagent_status` to learn whether a child is working, waiting for ",
            "approval or a writer, or cancelling. `any` waits for one outcome; ",
            "`all` waits for every selected ID, which for a page means that page ",
            "only."
        )
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "ids": {
                    "type": "array",
                    "items": {"type": "string"},
                    "minItems": 1,
                    "maxItems": MAX_RESULT_IDS,
                    "description": "Explicit IDs. Omit to page through this operation's children; cannot be combined with cursor or limit."
                },
                "cursor": {
                    "type": "string",
                    "maxLength": MAX_RESULT_CURSOR_BYTES,
                    "description": "Continuation from a previous page's next_cursor; omit ids when using it."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_RESULT_IDS,
                    "description": format!(
                        "Page size, default {MAX_RESULT_IDS}; omit ids when using it."
                    )
                },
                "mode": {"type": "string", "enum": ["ready", "any", "all"]},
                "timeout_secs": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": MAX_RESULT_TIMEOUT_SECS,
                    "description": format!(
                        "Accepted range is 0..={MAX_RESULT_TIMEOUT_SECS} seconds. Bounds `any` and `all`; `ready` validates a supplied value but ignores it."
                    )
                }
            },
            "required": ["mode"],
            "additionalProperties": false
        })
    }

    async fn execute_invocation(
        &self,
        raw_args: &str,
        _ctx: &ExecutionContext,
        _grant: ExecutionGrant,
        invocation: &ToolInvocation,
    ) -> crate::tools::Result<ToolOutput> {
        let args: ResultArgs = serde_json::from_str(raw_args)?;
        let scope = match args.ids {
            Some(ids) => {
                validate_id_count(
                    ids.len(),
                    MAX_RESULT_IDS,
                    SubagentError::InvalidResultIdCount {
                        requested: ids.len(),
                        max: MAX_RESULT_IDS,
                    },
                )?;
                if args.cursor.is_some() || args.limit.is_some() {
                    return Err(tool_error(SubagentError::InvalidResultScope));
                }
                ResultScope::Ids {
                    ids: deduplicate(parse_ids(ids)?),
                }
            }
            None => {
                validate_result_cursor(args.cursor.as_deref())?;
                ResultScope::OperationPage {
                    cursor: args.cursor,
                    limit: args.limit.map(validate_result_limit).transpose()?,
                }
            }
        };
        let occurrence = invocation
            .occurrence
            .clone()
            .ok_or_else(|| tool_error(SubagentError::MissingOccurrence))?;
        if result_requires_operation(&scope, args.mode) && invocation.operation_id.is_none() {
            return Err(tool_error(SubagentError::MissingOperation));
        }
        if let Some(timeout_secs) = args.timeout_secs
            && timeout_secs > MAX_RESULT_TIMEOUT_SECS
        {
            return Err(tool_error(SubagentError::InvalidTimeout {
                max: MAX_RESULT_TIMEOUT_SECS,
            }));
        }
        let timeout_secs = match args.mode {
            ResultMode::Ready => None,
            ResultMode::Any | ResultMode::All => args.timeout_secs,
        };
        let request = ResultRequest {
            occurrence,
            operation_id: invocation.operation_id,
            scope,
            mode: args.mode,
            timeout_secs,
        };
        let scope = request.scope.clone();
        let set = self.host.collect(request).await.map_err(tool_error)?;
        output_json(project_result(set, &scope)?)
    }

    async fn execute(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
        grant: ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        self.execute_invocation(raw_args, ctx, grant, &ToolInvocation::default())
            .await
    }
}

#[derive(Debug)]
struct SubagentCancelTool {
    host: Arc<dyn SubagentHost>,
}

impl Named for SubagentCancelTool {
    fn name(&self) -> &'static str {
        SUBAGENT_CANCEL
    }
}

#[derive(Debug, Deserialize)]
struct CancelArgs {
    ids: Vec<String>,
}

#[async_trait]
impl Tool for SubagentCancelTool {
    fn description(&self) -> &'static str {
        "Requests cancellation of one or more subagents and waits for bounded cleanup."
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "ids": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": MAX_CANCEL_IDS}
            },
            "required": ["ids"],
            "additionalProperties": false
        })
    }

    async fn execute(
        &self,
        raw_args: &str,
        _ctx: &ExecutionContext,
        _grant: ExecutionGrant,
    ) -> crate::tools::Result<ToolOutput> {
        let args: CancelArgs = serde_json::from_str(raw_args)?;
        validate_id_count(
            args.ids.len(),
            MAX_CANCEL_IDS,
            SubagentError::InvalidCancelIdCount {
                requested: args.ids.len(),
                max: MAX_CANCEL_IDS,
            },
        )?;
        let ids = deduplicate(parse_ids(args.ids)?);
        let results = self.host.cancel(&ids).await.map_err(tool_error)?;
        output_json(project_cancel(results, &ids)?)
    }
}

fn tool_error(error: SubagentError) -> ToolError {
    ToolError::Execution {
        message: bounded_json_text(
            &format!("{}: {error}", error.code()),
            MAX_FAILURE_MESSAGE_BYTES,
        )
        .0,
    }
}

fn output_json(value: serde_json::Value) -> crate::tools::Result<ToolOutput> {
    Ok(ToolOutput::from(serde_json::to_string(&value)?))
}

fn validate_id_count(
    requested: usize,
    max: usize,
    error: SubagentError,
) -> crate::tools::Result<()> {
    if requested == 0 || requested > max {
        return Err(tool_error(error));
    }
    Ok(())
}

fn deduplicate(ids: Vec<SubagentId>) -> Vec<SubagentId> {
    let mut seen = HashSet::with_capacity(ids.len());
    ids.into_iter()
        .filter(|id| seen.insert(id.clone()))
        .collect()
}

fn parse_ids(ids: Vec<String>) -> crate::tools::Result<Vec<SubagentId>> {
    ids.into_iter().map(parse_id).collect()
}

fn parse_id(id: String) -> crate::tools::Result<SubagentId> {
    SubagentId::try_from(id).map_err(|_| tool_error(SubagentError::InvalidSubagentId))
}

fn validate_cursor(cursor: Option<&str>) -> crate::tools::Result<()> {
    if cursor.is_some_and(|cursor| !is_wire_cursor(cursor, MAX_STATUS_CURSOR_BYTES)) {
        return Err(tool_error(SubagentError::InvalidStatusCursor));
    }
    Ok(())
}

fn validate_result_cursor(cursor: Option<&str>) -> crate::tools::Result<()> {
    if cursor.is_some_and(|cursor| !is_wire_cursor(cursor, MAX_RESULT_CURSOR_BYTES)) {
        return Err(tool_error(SubagentError::InvalidResultCursor));
    }
    Ok(())
}

fn is_wire_cursor(cursor: &str, max_bytes: usize) -> bool {
    !cursor.is_empty()
        && cursor.len() <= max_bytes
        && cursor
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn validate_result_limit(limit: u64) -> crate::tools::Result<u8> {
    u8::try_from(limit)
        .ok()
        .filter(|limit| (1..=MAX_RESULT_IDS).contains(&usize::from(*limit)))
        .ok_or_else(|| {
            tool_error(SubagentError::InvalidResultPageLimit {
                requested: usize::try_from(limit).unwrap_or(usize::MAX),
                max: MAX_RESULT_IDS,
            })
        })
}

fn bounded_raw_text(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_string();
    }
    const MARKER: &str = "...[truncated]";
    let content_limit = max_bytes.saturating_sub(MARKER.len());
    let mut end = 0;
    for (index, character) in value.char_indices() {
        if index + character.len_utf8() > content_limit {
            break;
        }
        end = index + character.len_utf8();
    }
    let mut bounded = value[..end].to_string();
    bounded.push_str(MARKER);
    bounded
}

fn project_status(
    set: StatusSet,
    expected_ids: Option<&[SubagentId]>,
) -> crate::tools::Result<serde_json::Value> {
    if set.ordered_ids.len().saturating_add(set.failed_rows.len()) > MAX_STATUS_PAGE_SIZE
        || set.subagents.len() + set.failed.len() != set.ordered_ids.len()
        || expected_ids.is_some_and(|expected| {
            !set.failed_rows.is_empty() || expected != set.ordered_ids.as_slice()
        })
    {
        return Err(tool_error(SubagentError::InvalidHostResponse));
    }
    validate_cursor(set.next_cursor.as_deref())?;
    let order = set
        .ordered_ids
        .iter()
        .enumerate()
        .map(|(index, id)| (id.clone(), index))
        .collect::<HashMap<_, _>>();
    if order.len() != set.ordered_ids.len() {
        return Err(tool_error(SubagentError::InvalidHostResponse));
    }
    let mut subagents = Vec::with_capacity(set.subagents.len());
    let mut failed = Vec::with_capacity(set.failed.len());
    let mut failed_rows = Vec::with_capacity(set.failed_rows.len());
    let mut failed_row_ordinals = HashSet::with_capacity(set.failed_rows.len());
    let mut accounted = HashSet::with_capacity(set.ordered_ids.len());
    for (id, error) in set.failed {
        if !accounted.insert(id.clone()) || !order.contains_key(&id) {
            return Err(tool_error(SubagentError::InvalidHostResponse));
        }
        failed.push((id.clone(), failure_entry(id, error)));
    }
    for snapshot in set.subagents {
        if !accounted.insert(snapshot.id.clone()) || !order.contains_key(&snapshot.id) {
            return Err(tool_error(SubagentError::InvalidHostResponse));
        }
        if snapshot_encoded_len(&snapshot)? > MAX_STATUS_ENTRY_BYTES {
            failed.push((
                snapshot.id.clone(),
                failure_entry(snapshot.id, SubagentError::StatusEntryTooLarge),
            ));
        } else {
            let value = snapshot_value(&snapshot);
            if serde_json::to_vec(&value)?.len() > MAX_STATUS_ENTRY_BYTES {
                failed.push((
                    snapshot.id.clone(),
                    failure_entry(snapshot.id, SubagentError::StatusEntryTooLarge),
                ));
            } else {
                subagents.push((snapshot.id.clone(), value));
            }
        }
    }
    for (ordinal, error) in set.failed_rows {
        if !failed_row_ordinals.insert(ordinal) {
            return Err(tool_error(SubagentError::InvalidHostResponse));
        }
        let value = ordinal_failure_entry(ordinal, error);
        if serde_json::to_vec(&value)?.len() > MAX_STATUS_ENTRY_BYTES {
            return Err(tool_error(SubagentError::InvalidHostResponse));
        }
        failed_rows.push((ordinal, value));
    }
    if accounted.len() != order.len() {
        return Err(tool_error(SubagentError::InvalidHostResponse));
    }
    subagents.sort_by_key(|(id, _)| order[id]);
    failed.sort_by_key(|(id, _)| order[id]);
    failed_rows.sort_by_key(|(ordinal, _)| *ordinal);
    let subagents = subagents
        .into_iter()
        .map(|(_, value)| value)
        .collect::<Vec<_>>();
    let failed = failed
        .into_iter()
        .map(|(_, value)| value)
        .collect::<Vec<_>>();
    let envelope = serde_json::json!({
        "subagents": [],
        "failed": [],
        "failed_rows": [],
        "next_cursor": set.next_cursor.clone()
    });
    if serde_json::to_vec(&envelope)?.len() > MAX_STATUS_ENVELOPE_BYTES {
        return Err(tool_error(SubagentError::InvalidHostResponse));
    }
    let projected = serde_json::json!({
        "subagents": subagents,
        "failed": failed,
        "failed_rows": failed_rows.into_iter().map(|(_, value)| value).collect::<Vec<_>>(),
        "next_cursor": set.next_cursor
    });
    let encoded = serde_json::to_vec(&projected)?;
    if encoded.len() > MAX_STATUS_RESPONSE_BYTES {
        return Err(tool_error(SubagentError::InvalidHostResponse));
    }
    Ok(projected)
}

fn ordinal_failure_entry(ordinal: i64, error: SubagentError) -> serde_json::Value {
    serde_json::json!({
        "ordinal": ordinal,
        "failure": error.failure()
    })
}

fn snapshot_value(snapshot: &SubagentSnapshot) -> serde_json::Value {
    serde_json::json!({
        "id": snapshot.id,
        "ordinal": snapshot.ordinal,
        "agent": snapshot.agent,
        "title": snapshot.title,
        "mode": delegate_mode_name(&snapshot.mode),
        "status": status_value(&snapshot.status)
    })
}

fn snapshot_encoded_len(snapshot: &SubagentSnapshot) -> crate::tools::Result<usize> {
    let fixed = serde_json::json!({
        "id": "",
        "ordinal": snapshot.ordinal,
        "agent": "",
        "title": "",
        "mode": delegate_mode_name(&snapshot.mode),
        "status": status_value(&snapshot.status)
    });
    let fixed_bytes = serde_json::to_vec(&fixed)?.len();
    Ok(fixed_bytes.saturating_sub(6)
        + json_string_encoded_len(snapshot.id.as_str())
        + json_string_encoded_len(&snapshot.agent)
        + json_string_encoded_len(&snapshot.title))
}

fn delegate_mode_name(mode: &DelegateMode) -> &'static str {
    match mode {
        DelegateMode::Await => "await",
        DelegateMode::Spawn => "spawn",
        DelegateMode::Detached => "detached",
    }
}

fn status_value(status: &SubagentStatus) -> serde_json::Value {
    match status {
        SubagentStatus::Working => serde_json::json!({"state": "working"}),
        SubagentStatus::WaitingApproval => serde_json::json!({"state": "waiting_approval"}),
        SubagentStatus::WaitingWriter { holder } => serde_json::json!({
            "state": "waiting_writer",
            "detail": {"holder": holder.to_string()}
        }),
        SubagentStatus::Cancelling => serde_json::json!({"state": "cancelling"}),
        SubagentStatus::RecoveryPending => serde_json::json!({"state": "recovery_pending"}),
        SubagentStatus::Finished(status) => serde_json::json!({
            "state": "finished",
            "detail": terminal_status_name(status)
        }),
    }
}

fn terminal_status_name(status: &TerminalStatus) -> &'static str {
    match status {
        TerminalStatus::Completed => "completed",
        TerminalStatus::Cancelled => "cancelled",
        TerminalStatus::Killed => "killed",
        TerminalStatus::Failed => "failed",
        TerminalStatus::BudgetExhausted => "budget_exhausted",
    }
}

fn failure_entry(id: SubagentId, error: SubagentError) -> serde_json::Value {
    serde_json::json!([id, error.failure()])
}

/// The page-only parts of a validated operation-page response.
struct ProjectedPage {
    failed_rows: Vec<serde_json::Value>,
    next_cursor: Option<String>,
}

fn project_result_page(
    page: ResultPage,
    limit: Option<u8>,
) -> crate::tools::Result<(Vec<SubagentId>, ProjectedPage)> {
    let page_size = limit.map_or(MAX_RESULT_IDS, usize::from);
    if page
        .ordered_ids
        .len()
        .saturating_add(page.failed_rows.len())
        > page_size
        || page
            .next_cursor
            .as_deref()
            .is_some_and(|cursor| !is_wire_cursor(cursor, MAX_RESULT_CURSOR_BYTES))
    {
        return Err(tool_error(SubagentError::InvalidHostResponse));
    }
    let mut ordinals = HashSet::with_capacity(page.failed_rows.len());
    let mut failed_rows = Vec::with_capacity(page.failed_rows.len());
    for (ordinal, error) in page.failed_rows {
        if !ordinals.insert(ordinal) {
            return Err(tool_error(SubagentError::InvalidHostResponse));
        }
        let value = ordinal_failure_entry(ordinal, error);
        if serde_json::to_vec(&value)?.len() > MAX_STATUS_ENTRY_BYTES {
            return Err(tool_error(SubagentError::InvalidHostResponse));
        }
        failed_rows.push((ordinal, value));
    }
    failed_rows.sort_by_key(|(ordinal, _)| *ordinal);
    Ok((
        page.ordered_ids,
        ProjectedPage {
            failed_rows: failed_rows.into_iter().map(|(_, value)| value).collect(),
            next_cursor: page.next_cursor,
        },
    ))
}

fn project_result(set: ResultSet, scope: &ResultScope) -> crate::tools::Result<serde_json::Value> {
    let (requested_ids, page) = match (scope, set.page) {
        (ResultScope::Ids { ids }, None) => (ids.clone(), None),
        (ResultScope::OperationPage { limit, .. }, Some(page)) => {
            let (ids, page) = project_result_page(page, *limit)?;
            (ids, Some(page))
        }
        (ResultScope::Ids { .. }, Some(_)) | (ResultScope::OperationPage { .. }, None) => {
            return Err(tool_error(SubagentError::InvalidHostResponse));
        }
    };
    let total = set.finished.len() + set.pending.len() + set.failed.len();
    if requested_ids.len() > MAX_RESULT_IDS || total != requested_ids.len() {
        return Err(tool_error(SubagentError::InvalidHostResponse));
    }
    let order = requested_ids
        .iter()
        .enumerate()
        .map(|(index, id)| (id.clone(), index))
        .collect::<HashMap<_, _>>();
    if order.len() != requested_ids.len() {
        return Err(tool_error(SubagentError::InvalidHostResponse));
    }
    let mut accounted = HashSet::with_capacity(total);
    let mut finished = Vec::with_capacity(set.finished.len());
    for (id, outcome) in set.finished {
        if !accounted.insert(id.clone()) || !order.contains_key(&id) {
            return Err(tool_error(SubagentError::InvalidHostResponse));
        }
        finished.push((id.clone(), serde_json::json!([id, outcome.bounded()?])));
    }
    let mut pending = Vec::with_capacity(set.pending.len());
    for id in set.pending {
        if !accounted.insert(id.clone()) || !order.contains_key(&id) {
            return Err(tool_error(SubagentError::InvalidHostResponse));
        }
        pending.push(id);
    }
    let mut failed = Vec::with_capacity(set.failed.len());
    for (id, error) in set.failed {
        if !accounted.insert(id.clone()) || !order.contains_key(&id) {
            return Err(tool_error(SubagentError::InvalidHostResponse));
        }
        failed.push((id.clone(), failure_entry(id, error)));
    }
    if accounted.len() != order.len() {
        return Err(tool_error(SubagentError::InvalidHostResponse));
    }
    finished.sort_by_key(|(id, _)| order[id]);
    pending.sort_by_key(|id| order[id]);
    failed.sort_by_key(|(id, _)| order[id]);
    let mut response = serde_json::Map::new();
    response.insert(
        "finished".to_string(),
        finished.into_iter().map(|(_, value)| value).collect(),
    );
    response.insert("pending".to_string(), serde_json::json!(pending));
    response.insert(
        "failed".to_string(),
        failed.into_iter().map(|(_, value)| value).collect(),
    );
    response.insert("timed_out".to_string(), set.timed_out.into());
    if let Some(page) = page {
        response.insert("failed_rows".to_string(), page.failed_rows.into());
        response.insert("next_cursor".to_string(), page.next_cursor.into());
    }
    output_value(serde_json::Value::Object(response))
}

fn project_cancel(
    results: Vec<(SubagentId, Result<CancelOutcome, SubagentError>)>,
    requested_ids: &[SubagentId],
) -> crate::tools::Result<serde_json::Value> {
    if results.len() != requested_ids.len() || requested_ids.len() > MAX_CANCEL_IDS {
        return Err(tool_error(SubagentError::InvalidHostResponse));
    }
    let order = requested_ids
        .iter()
        .enumerate()
        .map(|(index, id)| (id.clone(), index))
        .collect::<HashMap<_, _>>();
    if order.len() != requested_ids.len() {
        return Err(tool_error(SubagentError::InvalidHostResponse));
    }
    let mut cancelled = Vec::new();
    let mut failed = Vec::new();
    let mut accounted = HashSet::with_capacity(results.len());
    for (id, result) in results {
        if !accounted.insert(id.clone()) || !order.contains_key(&id) {
            return Err(tool_error(SubagentError::InvalidHostResponse));
        }
        match result {
            Ok(outcome) => cancelled.push((id.clone(), serde_json::json!([id, outcome]))),
            Err(error) => failed.push((id.clone(), failure_entry(id, error))),
        }
    }
    if accounted.len() != order.len() {
        return Err(tool_error(SubagentError::InvalidHostResponse));
    }
    cancelled.sort_by_key(|(id, _)| order[id]);
    failed.sort_by_key(|(id, _)| order[id]);
    output_value(serde_json::json!({
        "cancelled": cancelled.into_iter().map(|(_, value)| value).collect::<Vec<_>>(),
        "failed": failed.into_iter().map(|(_, value)| value).collect::<Vec<_>>()
    }))
}

fn output_value(value: serde_json::Value) -> crate::tools::Result<serde_json::Value> {
    let encoded = serde_json::to_vec(&value)?;
    if encoded.len() > MAX_RESULT_IDS * (MAX_OUTCOME_BYTES + MAX_STATUS_ENTRY_BYTES) + 2048 {
        return Err(tool_error(SubagentError::InvalidHostResponse));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::{
        history::{MessageId, ToolCallOccurrence},
        providers::{ToolCall, ToolCallId},
        tools::{ExecutionContext, ExecutionGrant, ToolError, ToolRegistry},
    };

    type CancelResponse = Vec<(SubagentId, Result<CancelOutcome, SubagentError>)>;

    #[derive(Debug, Default)]
    struct FakeHost {
        spawn_request: std::sync::Mutex<Option<SpawnRequest>>,
        spawn_response: std::sync::Mutex<Option<SpawnAccepted>>,
        status_request: std::sync::Mutex<Option<StatusScope>>,
        status_response: std::sync::Mutex<Option<StatusSet>>,
        send_error: std::sync::Mutex<Option<SubagentError>>,
        result_request: std::sync::Mutex<Option<ResultRequest>>,
        result_response: std::sync::Mutex<Option<ResultSet>>,
        cancel_response: std::sync::Mutex<Option<CancelResponse>>,
        collect_calls: AtomicUsize,
        send_calls: AtomicUsize,
        roster: Vec<SubagentChoice>,
    }

    #[async_trait]
    impl SubagentHost for FakeHost {
        async fn spawn(&self, request: SpawnRequest) -> Result<SpawnAccepted, SubagentError> {
            *self.spawn_request.lock().unwrap() = Some(request);
            if let Some(response) = self.spawn_response.lock().unwrap().take() {
                return Ok(response);
            }
            Ok(SpawnAccepted {
                id: test_id(90),
                ordinal: 4,
                completion: None,
            })
        }

        async fn status(&self, scope: StatusScope) -> Result<StatusSet, SubagentError> {
            *self.status_request.lock().unwrap() = Some(scope);
            self.status_response
                .lock()
                .unwrap()
                .take()
                .ok_or(SubagentError::HostGone)
        }

        async fn send(
            &self,
            _id: &SubagentId,
            _text: String,
        ) -> Result<MessageRoute, SubagentError> {
            self.send_calls.fetch_add(1, Ordering::Relaxed);
            if let Some(error) = self.send_error.lock().unwrap().take() {
                return Err(error);
            }
            Ok(MessageRoute::Steered)
        }

        async fn collect(&self, request: ResultRequest) -> Result<ResultSet, SubagentError> {
            self.collect_calls.fetch_add(1, Ordering::Relaxed);
            *self.result_request.lock().unwrap() = Some(request);
            self.result_response
                .lock()
                .unwrap()
                .take()
                .ok_or(SubagentError::HostGone)
        }

        async fn cancel(
            &self,
            ids: &[SubagentId],
        ) -> Result<Vec<(SubagentId, Result<CancelOutcome, SubagentError>)>, SubagentError>
        {
            if let Some(response) = self.cancel_response.lock().unwrap().take() {
                return Ok(response);
            }
            Ok(ids
                .iter()
                .cloned()
                .map(|id| (id, Ok(CancelOutcome::Cancelled)))
                .collect())
        }

        fn roster(&self) -> Vec<SubagentChoice> {
            self.roster.clone()
        }
    }

    fn test_id(value: u128) -> SubagentId {
        SubagentId::try_from(format!("sa_{value:032x}")).unwrap()
    }

    fn occurrence(call_id: &str) -> ToolCallOccurrence {
        ToolCallOccurrence {
            parent_session_id: "parent-session".to_string(),
            issuing_message_id: MessageId::from(7),
            call_id: ToolCallId::from(call_id),
        }
    }

    fn context() -> (tempfile::TempDir, ExecutionContext) {
        let root = tempfile::tempdir().unwrap();
        let context = ExecutionContext::with_test_policy(root.path().to_path_buf());
        (root, context)
    }

    fn build_registry(host: &Arc<FakeHost>, capability: DelegationCapability) -> ToolRegistry {
        let mut registry = ToolRegistry::new();
        let host: Arc<dyn SubagentHost> = host.clone();
        register_tools(&mut registry, host, capability);
        registry
    }

    fn call(name: &str, args: serde_json::Value) -> ToolCall {
        ToolCall {
            id: ToolCallId::from("tool-call"),
            name: name.to_string(),
            args: args.to_string().into(),
        }
    }

    fn test_outcome(summary: String) -> SubagentOutcome {
        SubagentOutcome {
            status: TerminalStatus::Completed,
            summary,
            changed_files: ChangedFiles::default(),
            verification: Vec::new(),
            unresolved: Vec::new(),
            truncation: OutcomeTruncation::default(),
        }
    }

    #[tokio::test]
    async fn registry_applies_delegation_capabilities_and_forwards_spawn_identity() {
        let host = Arc::new(FakeHost {
            roster: vec![
                SubagentChoice {
                    name: "review".into(),
                    description: Some("Reviews behavior and edge cases.".into()),
                },
                SubagentChoice {
                    name: "implement".into(),
                    description: None,
                },
                SubagentChoice {
                    name: "review".into(),
                    description: Some("duplicate names collapse".into()),
                },
            ],
            ..FakeHost::default()
        });
        let unavailable = build_registry(
            &host,
            DelegationCapability {
                approvals: DelegationSupport::Unavailable,
            },
        );
        assert!(unavailable.is_empty());
        assert!(
            SUBAGENT_TOOL_NAMES
                .iter()
                .all(|name| is_subagent_tool(name))
        );
        assert!(!is_subagent_tool("bash"));

        let operation = OperationId::generate().unwrap();
        let (_root, ctx) = context();
        let registry = build_registry(&host, DelegationCapability::operation_only());
        let names = registry.exposed_tool_names(&crate::agent::ToolFilter::All);
        let mut expected_names = SUBAGENT_TOOL_NAMES
            .iter()
            .map(|name| (*name).to_string())
            .collect::<Vec<_>>();
        expected_names.sort();
        assert_eq!(names, expected_names);
        let schema = registry.get("delegate").unwrap().schema();
        assert_eq!(
            schema["properties"]["agent"]["enum"],
            serde_json::json!(["implement", "review"])
        );
        assert_eq!(
            schema["oneOf"].as_array().map(Vec::len),
            Some(2),
            "new children and continuations have distinct required fields"
        );
        assert!(schema["properties"].get("continue_from").is_some());
        assert!(schema["properties"].get("mode").is_none());
        let full_schema = build_registry(&host, DelegationCapability::full())
            .get("delegate")
            .unwrap()
            .schema();
        assert!(full_schema["properties"].get("mode").is_none());
        let description = schema["properties"]["agent"]["description"]
            .as_str()
            .unwrap();
        assert!(description.contains("review: Reviews behavior and edge cases."));
        assert!(json_string_encoded_len(description) <= MAX_AGENT_SCHEMA_DESCRIPTION_BYTES);

        let detached = call(
            "delegate",
            serde_json::json!({"agent": "review", "prompt": "work", "mode": "detached"}),
        );
        let error = registry
            .execute_call_at(
                &detached,
                occurrence("detached-call"),
                Some(operation),
                &ctx,
                ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap_err();
        let ToolError::Execution { message } = error else {
            panic!("detached runtime rejection must be a tool execution failure");
        };
        assert!(message.starts_with("DetachedUnavailable:"), "{message}");
        assert!(message.contains("Omit mode"), "{message}");
        assert!(message.contains("subagent_result"), "{message}");
        assert!(host.spawn_request.lock().unwrap().is_none());

        let await_call = call(
            "delegate",
            serde_json::json!({"agent": "review", "prompt": "work", "mode": "await"}),
        );
        let error = registry
            .execute_call_at(
                &await_call,
                occurrence("await-call"),
                Some(operation),
                &ctx,
                ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap_err();
        let ToolError::Execution { message } = error else {
            panic!("unsupported await mode must be a tool execution failure");
        };
        assert!(message.starts_with("AwaitUnsupported:"), "{message}");
        assert!(message.contains("Omit mode"), "{message}");
        assert!(message.contains("subagent_result"), "{message}");
        assert!(host.spawn_request.lock().unwrap().is_none());

        let spawn = call(
            "delegate",
            serde_json::json!({"agent": "review", "prompt": "do the work", "mode": "spawn", "title": "review pass"}),
        );
        let output = registry
            .execute_call_at(
                &spawn,
                occurrence("spawn-call"),
                Some(operation),
                &ctx,
                ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap();
        let output: serde_json::Value = serde_json::from_str(&output.content).unwrap();
        assert_eq!(output["ordinal"], 4);
        let request = host.spawn_request.lock().unwrap().take().unwrap();
        assert_eq!(request.occurrence, occurrence("spawn-call"));
        assert_eq!(request.operation_id, Some(operation));
        assert_eq!(request.target, SpawnTarget::Agent("review".to_string()));
        assert_eq!(request.title.as_deref(), Some("review pass"));
        assert_eq!(request.prompt, "do the work");

        let default = call(
            "delegate",
            serde_json::json!({"agent": "review", "prompt": "work without a mode"}),
        );
        registry
            .execute_call_at(
                &default,
                occurrence("default-mode-call"),
                Some(operation),
                &ctx,
                ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap();
        let request = host.spawn_request.lock().unwrap().take().unwrap();
        assert_eq!(request.occurrence, occurrence("default-mode-call"));
        assert_eq!(request.operation_id, Some(operation));

        let continuation_id = test_id(7);
        let continuation = call(
            "delegate",
            serde_json::json!({
                "continue_from": continuation_id,
                "prompt": "check the earlier result"
            }),
        );
        registry
            .execute_call_at(
                &continuation,
                occurrence("continuation-call"),
                Some(operation),
                &ctx,
                ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap();
        let request = host.spawn_request.lock().unwrap().take().unwrap();
        assert_eq!(
            request.target,
            SpawnTarget::Continue(test_id(7)),
            "continuation does not require a second agent selection"
        );
        assert_eq!(request.prompt, "check the earlier result");

        let invalid = call("delegate", serde_json::json!({"prompt": "missing target"}));
        let error = registry
            .execute_call_at(
                &invalid,
                occurrence("invalid-continuation-call"),
                Some(operation),
                &ctx,
                ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, ToolError::Execution { message } if message.starts_with("InvalidContinuationRequest:"))
        );
        assert!(host.spawn_request.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn delegate_keeps_completion_metrics_out_of_inline_output() {
        let host = Arc::new(FakeHost::default());
        let registry = build_registry(&host, DelegationCapability::full());
        let operation = OperationId::generate().unwrap();
        let (_root, ctx) = context();
        let metrics = SubagentCompletionMetrics {
            reported_input_tokens: 37,
            reported_output_tokens: 11,
            elapsed_ms: 2_500,
        };
        let completion = SubagentCompletion {
            outcome: test_outcome("finished".to_string()),
            metrics: Some(metrics),
        };
        *host.spawn_response.lock().unwrap() = Some(SpawnAccepted {
            id: test_id(91),
            ordinal: 5,
            completion: Some(completion),
        });
        let spawned = registry
            .execute_call_at(
                &call(
                    "delegate",
                    serde_json::json!({"agent":"review","prompt":"work"}),
                ),
                occurrence("spawn-metrics"),
                Some(operation),
                &ctx,
                ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap();
        let spawned: serde_json::Value = serde_json::from_str(&spawned.content).unwrap();
        assert_eq!(spawned["outcome"]["summary"], "finished");
        assert!(spawned.get("reported_input_tokens").is_none());
        assert!(spawned.get("reported_output_tokens").is_none());
        assert!(spawned.get("elapsed_ms").is_none());

        *host.spawn_response.lock().unwrap() = Some(SpawnAccepted {
            id: test_id(92),
            ordinal: 6,
            completion: Some(SubagentCompletion {
                outcome: test_outcome("legacy result".to_string()),
                metrics: None,
            }),
        });
        let legacy = registry
            .execute_call_at(
                &call(
                    "delegate",
                    serde_json::json!({"agent":"review","prompt":"work"}),
                ),
                occurrence("spawn-legacy"),
                Some(operation),
                &ctx,
                ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap();
        let legacy: serde_json::Value = serde_json::from_str(&legacy.content).unwrap();
        assert_eq!(legacy["outcome"]["summary"], "legacy result");
        assert!(legacy.get("reported_input_tokens").is_none());
        assert!(legacy.get("reported_output_tokens").is_none());
        assert!(legacy.get("elapsed_ms").is_none());

        *host.spawn_response.lock().unwrap() = Some(SpawnAccepted {
            id: test_id(93),
            ordinal: 7,
            completion: Some(SubagentCompletion {
                outcome: test_outcome("already terminal".to_string()),
                metrics: Some(metrics),
            }),
        });
        let replayed = registry
            .execute_call_at(
                &call(
                    "delegate",
                    serde_json::json!({"agent":"review","prompt":"work","mode":"spawn"}),
                ),
                occurrence("spawn-replay"),
                Some(operation),
                &ctx,
                ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap();
        let replayed: serde_json::Value = serde_json::from_str(&replayed.content).unwrap();
        assert_eq!(replayed["outcome"]["summary"], "already terminal");
        assert!(replayed.get("reported_input_tokens").is_none());
        assert!(replayed.get("reported_output_tokens").is_none());
        assert!(replayed.get("elapsed_ms").is_none());
    }

    #[tokio::test]
    async fn unknown_delegate_mode_is_rejected_before_host_dispatch() {
        let host = Arc::new(FakeHost::default());
        let registry = build_registry(&host, DelegationCapability::operation_only());
        let (_root, ctx) = context();
        let invalid = call(
            "delegate",
            serde_json::json!({"agent": "review", "prompt": "work", "mode": "future"}),
        );

        let error = registry
            .execute_call_at(
                &invalid,
                occurrence("invalid-mode"),
                Some(OperationId::generate().unwrap()),
                &ctx,
                ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap_err();
        let ToolError::InvalidArguments(message) = error else {
            panic!("unknown legacy mode must be an invalid argument: {error:?}");
        };
        assert!(message.contains("unknown variant `future`"), "{message}");
        assert!(host.spawn_request.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn result_id_limit_is_checked_before_deduplication_at_registry_boundary() {
        let host = Arc::new(FakeHost::default());
        let registry = build_registry(&host, DelegationCapability::operation_only());
        let (_root, ctx) = context();
        let id = test_id(1).to_string();
        let call = call(
            "subagent_result",
            serde_json::json!({
                "ids": std::iter::repeat_n(id, MAX_RESULT_IDS + 1).collect::<Vec<_>>(),
                "mode": "ready"
            }),
        );
        let error = registry
            .execute_call_at(
                &call,
                occurrence("result-call"),
                None,
                &ctx,
                ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap_err();
        let ToolError::Execution { message } = error else {
            panic!("raw request count must be rejected as a tool error");
        };
        assert!(message.starts_with("InvalidResultIdCount:"), "{message}");
        assert_eq!(host.collect_calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn result_timeout_over_max_is_rejected_for_every_mode_before_host_collect() {
        let host = Arc::new(FakeHost::default());
        let registry = build_registry(&host, DelegationCapability::operation_only());
        let (_root, ctx) = context();
        for (index, mode) in ["ready", "any", "all"].into_iter().enumerate() {
            let id = test_id(100 + index as u128);
            let request = call(
                "subagent_result",
                serde_json::json!({
                    "ids": [id.as_str()],
                    "mode": mode,
                    "timeout_secs": MAX_RESULT_TIMEOUT_SECS + 1
                }),
            );
            let error = registry
                .execute_call_at(
                    &request,
                    occurrence(&format!("result-timeout-invalid-{mode}")),
                    Some(OperationId::generate().unwrap()),
                    &ctx,
                    ExecutionGrant::sandboxed(),
                )
                .await
                .unwrap_err();
            let ToolError::Execution { message } = error else {
                panic!("an over-limit result timeout must be a typed tool error");
            };
            assert!(message.starts_with("InvalidTimeout:"), "{message}");
            assert_eq!(host.collect_calls.load(Ordering::Relaxed), 0);
            assert!(host.result_request.lock().unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn result_timeout_valid_boundaries_normalize_or_reach_host() {
        let host = Arc::new(FakeHost::default());
        let registry = build_registry(&host, DelegationCapability::operation_only());
        let (_root, ctx) = context();
        let cases = [
            (
                ResultMode::Ready,
                "ready",
                Some(MAX_RESULT_TIMEOUT_SECS),
                None,
            ),
            (ResultMode::Any, "any", Some(0), Some(0)),
            (
                ResultMode::All,
                "all",
                Some(MAX_RESULT_TIMEOUT_SECS),
                Some(MAX_RESULT_TIMEOUT_SECS),
            ),
        ];
        for (index, (mode, mode_name, provided_timeout, expected_timeout)) in
            cases.into_iter().enumerate()
        {
            let id = test_id(200 + index as u128);
            *host.result_response.lock().unwrap() = Some(ResultSet {
                finished: Vec::new(),
                pending: vec![id.clone()],
                failed: Vec::new(),
                timed_out: false,
                page: None,
            });
            let call_occurrence = occurrence(&format!("result-timeout-valid-{mode_name}"));
            let operation = OperationId::generate().unwrap();
            let request = call(
                "subagent_result",
                serde_json::json!({
                    "ids": [id.as_str()],
                    "mode": mode_name,
                    "timeout_secs": provided_timeout
                }),
            );
            let output = registry
                .execute_call_at(
                    &request,
                    call_occurrence.clone(),
                    Some(operation),
                    &ctx,
                    ExecutionGrant::sandboxed(),
                )
                .await
                .expect("in-range timeouts reach result collection");
            let output: serde_json::Value = serde_json::from_str(&output.content).unwrap();
            assert_eq!(
                output,
                serde_json::json!({
                    "finished": [],
                    "pending": [id.as_str()],
                    "failed": [],
                    "timed_out": false
                })
            );
            let collected = host
                .result_request
                .lock()
                .unwrap()
                .take()
                .expect("valid request reaches the host");
            assert_eq!(collected.occurrence, call_occurrence);
            assert_eq!(collected.operation_id, Some(operation));
            assert_eq!(collected.mode, mode);
            assert_eq!(collected.timeout_secs, expected_timeout);
        }
        assert_eq!(host.collect_calls.load(Ordering::Relaxed), cases.len());
    }

    async fn result_error_code(
        registry: &ToolRegistry,
        ctx: &ExecutionContext,
        args: serde_json::Value,
        operation: Option<OperationId>,
    ) -> String {
        let error = registry
            .execute_call_at(
                &call("subagent_result", args),
                occurrence("result-call"),
                operation,
                ctx,
                ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap_err();
        match error {
            ToolError::Execution { message } => message
                .split(':')
                .next()
                .map(str::to_string)
                .unwrap_or_default(),
            ToolError::InvalidArguments(_) => "InvalidArguments".to_string(),
            other => panic!("unexpected result error {other:?}"),
        }
    }

    #[tokio::test]
    async fn result_scope_errors_are_typed_and_reject_the_whole_call_before_the_host() {
        let host = Arc::new(FakeHost::default());
        let registry = build_registry(&host, DelegationCapability::operation_only());
        let (_root, ctx) = context();
        let operation = OperationId::generate().unwrap();
        let id = test_id(1);
        let over_limit = MAX_RESULT_TIMEOUT_SECS + 1;
        let long_cursor = "a".repeat(MAX_RESULT_CURSOR_BYTES + 1);
        let mut cases = vec![
            (
                serde_json::json!({"ids": [id.as_str()], "cursor": "abc", "mode": "ready"}),
                Some(operation),
                "InvalidResultScope",
            ),
            (
                serde_json::json!({"ids": [id.as_str()], "limit": 1, "mode": "ready"}),
                Some(operation),
                "InvalidResultScope",
            ),
            (
                serde_json::json!({"ids": [], "mode": "ready"}),
                Some(operation),
                "InvalidResultIdCount",
            ),
            (
                serde_json::json!({"ids": [], "limit": 1, "mode": "all"}),
                Some(operation),
                "InvalidResultIdCount",
            ),
            (
                serde_json::json!({"cursor": "abc"}),
                Some(operation),
                "InvalidArguments",
            ),
            (
                serde_json::json!({"ids": [id.as_str()]}),
                Some(operation),
                "InvalidArguments",
            ),
        ];
        for cursor in [
            "",
            "has space",
            "sr1:colon",
            "sa2:abc:1:2",
            long_cursor.as_str(),
        ] {
            cases.push((
                serde_json::json!({"cursor": cursor, "mode": "ready"}),
                Some(operation),
                "InvalidResultCursor",
            ));
        }
        for limit in [0_u64, 33, 300, u64::from(u32::MAX) + 1] {
            cases.push((
                serde_json::json!({"limit": limit, "mode": "ready"}),
                Some(operation),
                "InvalidResultPageLimit",
            ));
        }
        for mode in ["ready", "any", "all"] {
            cases.push((serde_json::json!({"mode": mode}), None, "MissingOperation"));
            cases.push((
                serde_json::json!({"mode": mode, "timeout_secs": over_limit}),
                Some(operation),
                "InvalidTimeout",
            ));
            cases.push((
                serde_json::json!({"ids": [id.as_str()], "mode": mode, "timeout_secs": over_limit}),
                Some(operation),
                "InvalidTimeout",
            ));
        }
        for (args, operation, expected) in cases {
            let rendered = args.to_string();
            assert_eq!(
                result_error_code(&registry, &ctx, args, operation).await,
                expected,
                "{rendered}"
            );
        }
        assert_eq!(host.collect_calls.load(Ordering::Relaxed), 0);
        assert!(host.result_request.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn omitted_ids_forward_an_operation_page_scope_and_bounded_timeouts() {
        let host = Arc::new(FakeHost::default());
        let registry = build_registry(&host, DelegationCapability::operation_only());
        let (_root, ctx) = context();
        let operation = OperationId::generate().unwrap();
        let cases = [
            (
                serde_json::json!({"mode": "ready"}),
                ResultScope::OperationPage {
                    cursor: None,
                    limit: None,
                },
                ResultMode::Ready,
                None,
            ),
            (
                serde_json::json!({
                    "mode": "ready",
                    "cursor": "sr1_abc_1_2",
                    "limit": 5,
                    "timeout_secs": MAX_RESULT_TIMEOUT_SECS
                }),
                ResultScope::OperationPage {
                    cursor: Some("sr1_abc_1_2".to_string()),
                    limit: Some(5),
                },
                ResultMode::Ready,
                None,
            ),
            (
                serde_json::json!({"mode": "any", "limit": 32, "timeout_secs": 0}),
                ResultScope::OperationPage {
                    cursor: None,
                    limit: Some(32),
                },
                ResultMode::Any,
                Some(0),
            ),
            (
                serde_json::json!({"mode": "all", "timeout_secs": MAX_RESULT_TIMEOUT_SECS}),
                ResultScope::OperationPage {
                    cursor: None,
                    limit: None,
                },
                ResultMode::All,
                Some(MAX_RESULT_TIMEOUT_SECS),
            ),
        ];
        for (args, scope, mode, timeout) in &cases {
            *host.result_response.lock().unwrap() = Some(ResultSet {
                finished: Vec::new(),
                pending: Vec::new(),
                failed: Vec::new(),
                timed_out: false,
                page: Some(ResultPage {
                    ordered_ids: Vec::new(),
                    failed_rows: Vec::new(),
                    next_cursor: None,
                }),
            });
            registry
                .execute_call_at(
                    &call("subagent_result", args.clone()),
                    occurrence("result-page"),
                    Some(operation),
                    &ctx,
                    ExecutionGrant::sandboxed(),
                )
                .await
                .unwrap();
            let request = host.result_request.lock().unwrap().take().unwrap();
            assert_eq!(&request.scope, scope, "{args}");
            assert_eq!(request.mode, *mode, "{args}");
            assert_eq!(request.timeout_secs, *timeout, "{args}");
            assert_eq!(request.operation_id, Some(operation));
        }
        assert_eq!(host.collect_calls.load(Ordering::Relaxed), cases.len());
    }

    #[tokio::test]
    async fn page_projection_orders_buckets_and_reports_failed_rows_and_cursor() {
        let first = test_id(1);
        let second = test_id(2);
        let third = test_id(3);
        let host = Arc::new(FakeHost {
            result_response: std::sync::Mutex::new(Some(ResultSet {
                finished: vec![(third.clone(), test_outcome("third".into()))],
                pending: vec![second.clone()],
                failed: vec![(first.clone(), SubagentError::InvalidHostResponse)],
                timed_out: false,
                page: Some(ResultPage {
                    ordered_ids: vec![first.clone(), second.clone(), third.clone()],
                    failed_rows: vec![
                        (0, SubagentError::InvalidHostResponse),
                        (-3, SubagentError::InvalidHostResponse),
                    ],
                    next_cursor: Some("sr1_abc_5_9".to_string()),
                }),
            })),
            ..FakeHost::default()
        });
        let registry = build_registry(&host, DelegationCapability::operation_only());
        let (_root, ctx) = context();
        let output = registry
            .execute_call_at(
                &call(
                    "subagent_result",
                    serde_json::json!({"mode": "ready", "limit": 5}),
                ),
                occurrence("page-projection"),
                Some(OperationId::generate().unwrap()),
                &ctx,
                ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap();
        let output: serde_json::Value = serde_json::from_str(&output.content).unwrap();
        assert_eq!(output["finished"][0][0], third.as_str());
        assert_eq!(output["pending"], serde_json::json!([second.as_str()]));
        assert_eq!(output["failed"][0][0], first.as_str());
        assert_eq!(output["next_cursor"], "sr1_abc_5_9");
        let ordinals = output["failed_rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["ordinal"].as_i64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ordinals, vec![-3, 0]);
        assert_eq!(
            output["failed_rows"][0]["failure"]["code"],
            "InvalidHostResponse"
        );
    }

    #[tokio::test]
    async fn explicit_id_responses_carry_no_page_fields() {
        let id = test_id(1);
        let host = Arc::new(FakeHost {
            result_response: std::sync::Mutex::new(Some(ResultSet {
                finished: Vec::new(),
                pending: vec![id.clone()],
                failed: Vec::new(),
                timed_out: false,
                page: None,
            })),
            ..FakeHost::default()
        });
        let registry = build_registry(&host, DelegationCapability::operation_only());
        let (_root, ctx) = context();
        let output = registry
            .execute_call_at(
                &call(
                    "subagent_result",
                    serde_json::json!({"ids": [id.as_str()], "mode": "ready"}),
                ),
                occurrence("explicit-shape"),
                None,
                &ctx,
                ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap();
        let output: serde_json::Value = serde_json::from_str(&output.content).unwrap();
        let mut keys = output
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        keys.sort();
        assert_eq!(keys, vec!["failed", "finished", "pending", "timed_out"]);
    }

    #[tokio::test]
    async fn inconsistent_page_responses_from_the_host_are_rejected() {
        let a = test_id(1);
        let b = test_id(2);
        let page = |ordered_ids: Vec<SubagentId>,
                    failed_rows: Vec<(i64, SubagentError)>,
                    next_cursor: Option<&str>| {
            Some(ResultPage {
                ordered_ids,
                failed_rows,
                next_cursor: next_cursor.map(str::to_string),
            })
        };
        let set = |pending: Vec<SubagentId>, page: Option<ResultPage>| ResultSet {
            finished: Vec::new(),
            pending,
            failed: Vec::new(),
            timed_out: false,
            page,
        };
        let row = |ordinal| (ordinal, SubagentError::InvalidHostResponse);
        let cases = [
            (
                "page scope without page data",
                serde_json::json!({"mode": "ready"}),
                set(vec![a.clone()], None),
            ),
            (
                "ids scope with page data",
                serde_json::json!({"ids": [a.as_str()], "mode": "ready"}),
                set(vec![a.clone()], page(vec![a.clone()], Vec::new(), None)),
            ),
            (
                "more rows than the requested limit",
                serde_json::json!({"mode": "ready", "limit": 1}),
                set(vec![a.clone()], page(vec![a.clone()], vec![row(7)], None)),
            ),
            (
                "duplicate failed-row ordinal",
                serde_json::json!({"mode": "ready"}),
                set(Vec::new(), page(Vec::new(), vec![row(7), row(7)], None)),
            ),
            (
                "cursor outside the wire alphabet",
                serde_json::json!({"mode": "ready"}),
                set(
                    vec![a.clone()],
                    page(vec![a.clone()], Vec::new(), Some("has space")),
                ),
            ),
            (
                "bucket total differs from the selected ids",
                serde_json::json!({"mode": "ready"}),
                set(
                    vec![a.clone(), b.clone()],
                    page(vec![a.clone()], Vec::new(), None),
                ),
            ),
            (
                "bucketed id was not selected",
                serde_json::json!({"mode": "ready"}),
                set(vec![b.clone()], page(vec![a.clone()], Vec::new(), None)),
            ),
        ];
        for (label, args, response) in cases {
            let host = Arc::new(FakeHost {
                result_response: std::sync::Mutex::new(Some(response)),
                ..FakeHost::default()
            });
            let registry = build_registry(&host, DelegationCapability::operation_only());
            let (_root, ctx) = context();
            let code = result_error_code(
                &registry,
                &ctx,
                args,
                Some(OperationId::generate().unwrap()),
            )
            .await;
            assert_eq!(code, "InvalidHostResponse", "{label}");
        }
    }

    #[test]
    fn result_schema_and_description_teach_the_omitted_id_page_path() {
        let host = Arc::new(FakeHost::default());
        let registry = build_registry(&host, DelegationCapability::operation_only());
        let tool = registry.get("subagent_result").unwrap();
        let schema = tool.schema();
        assert_eq!(schema["required"], serde_json::json!(["mode"]));
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["properties"]["limit"]["minimum"], 1);
        assert_eq!(schema["properties"]["limit"]["maximum"], MAX_RESULT_IDS);
        assert_eq!(
            schema["properties"]["cursor"]["maxLength"],
            MAX_RESULT_CURSOR_BYTES
        );
        assert_eq!(schema["properties"]["ids"]["minItems"], 1);
        let description = tool.description();
        for needle in [
            "Without `ids`",
            "next_cursor",
            "failed_rows",
            "InvalidResultScope",
        ] {
            assert!(description.contains(needle), "description lacks {needle}");
        }
    }

    #[test]
    fn result_scope_debug_output_redacts_the_cursor() {
        let scope = ResultScope::OperationPage {
            cursor: Some("sr1_secret_1_2".to_string()),
            limit: Some(3),
        };
        let rendered = format!("{scope:?}");
        assert!(!rendered.contains("secret"), "{rendered}");
        assert!(rendered.contains("has_cursor: true"), "{rendered}");
    }

    #[tokio::test]
    async fn status_projection_keeps_failures_in_selected_order() {
        let first = test_id(1);
        let second = test_id(2);
        let third = test_id(3);
        let host = Arc::new(FakeHost {
            status_response: std::sync::Mutex::new(Some(StatusSet {
                ordered_ids: vec![first.clone(), second.clone(), third.clone()],
                subagents: vec![
                    SubagentSnapshot {
                        id: third.clone(),
                        ordinal: 3,
                        agent: "review".into(),
                        title: "valid".into(),
                        mode: DelegateMode::Spawn,
                        status: SubagentStatus::Working,
                    },
                    SubagentSnapshot {
                        id: first.clone(),
                        ordinal: 1,
                        agent: "review".into(),
                        title: "あ".repeat(400),
                        mode: DelegateMode::Spawn,
                        status: SubagentStatus::Working,
                    },
                ],
                failed: vec![(
                    second.clone(),
                    SubagentError::UnknownSubagent(second.clone()),
                )],
                failed_rows: Vec::new(),
                next_cursor: None,
            })),
            ..FakeHost::default()
        });
        let registry = build_registry(&host, DelegationCapability::operation_only());
        let (_root, ctx) = context();
        let call = call(
            "subagent_status",
            serde_json::json!({"ids": [first.as_str(), second.as_str(), third.as_str()]}),
        );
        let output = registry
            .execute_call(&call, &ctx, ExecutionGrant::sandboxed())
            .await
            .unwrap();
        let output: serde_json::Value = serde_json::from_str(&output.content).unwrap();
        let failures = output["failed"].as_array().unwrap();
        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0][0], first.as_str());
        assert_eq!(failures[1][0], second.as_str());
        let snapshots = output["subagents"].as_array().unwrap();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0]["id"], third.as_str());
    }

    #[tokio::test]
    async fn status_page_projects_ordinal_failures_without_raw_record_details() {
        let valid_id = test_id(7);
        let host = Arc::new(FakeHost {
            status_response: std::sync::Mutex::new(Some(StatusSet {
                ordered_ids: vec![valid_id.clone()],
                subagents: vec![SubagentSnapshot {
                    id: valid_id.clone(),
                    ordinal: 7,
                    agent: "review".into(),
                    title: "usable sibling".into(),
                    mode: DelegateMode::Spawn,
                    status: SubagentStatus::Working,
                }],
                failed: Vec::new(),
                failed_rows: vec![
                    (
                        i64::MIN,
                        SubagentError::Persistence(Arc::new(
                            crate::history::HistoryError::InvalidSubagentRecord {
                                subagent_id: "raw-id-secret".to_string(),
                                detail: "raw-error-secret".to_string(),
                            },
                        )),
                    ),
                    (4, SubagentError::InvalidHostResponse),
                ],
                next_cursor: None,
            })),
            ..FakeHost::default()
        });
        let registry = build_registry(&host, DelegationCapability::operation_only());
        let (_root, ctx) = context();
        let call = call("subagent_status", serde_json::json!({}));
        let output = registry
            .execute_call(&call, &ctx, ExecutionGrant::sandboxed())
            .await
            .unwrap();
        let output: serde_json::Value = serde_json::from_str(&output.content).unwrap();

        assert_eq!(output["subagents"].as_array().unwrap().len(), 1);
        assert_eq!(output["subagents"][0]["id"], valid_id.as_str());
        let failed_rows = output["failed_rows"].as_array().unwrap();
        assert_eq!(failed_rows.len(), 2);
        assert_eq!(failed_rows[0]["ordinal"].as_i64(), Some(i64::MIN));
        assert_eq!(failed_rows[0]["failure"]["code"], "Persistence");
        assert_eq!(
            failed_rows[0]["failure"]["message"],
            "subagent result persistence failed"
        );
        assert_eq!(failed_rows[1]["ordinal"], 4);
        assert_eq!(failed_rows[1]["failure"]["code"], "InvalidHostResponse");
        let encoded = output.to_string();
        assert!(!encoded.contains("raw-id-secret"));
        assert!(!encoded.contains("raw-error-secret"));
        assert!(encoded.len() <= MAX_STATUS_RESPONSE_BYTES);
    }

    #[test]
    fn status_projection_rejects_ambiguous_or_unaddressable_page_failures() {
        let duplicate = StatusSet {
            ordered_ids: Vec::new(),
            subagents: Vec::new(),
            failed: Vec::new(),
            failed_rows: vec![
                (4, SubagentError::InvalidHostResponse),
                (4, SubagentError::InvalidHostResponse),
            ],
            next_cursor: None,
        };
        assert!(project_status(duplicate, None).is_err());

        let overfull = StatusSet {
            ordered_ids: Vec::new(),
            subagents: Vec::new(),
            failed: Vec::new(),
            failed_rows: (0..=MAX_STATUS_PAGE_SIZE as i64)
                .map(|ordinal| (ordinal, SubagentError::InvalidHostResponse))
                .collect(),
            next_cursor: None,
        };
        assert!(project_status(overfull, None).is_err());

        let id = test_id(1);
        let explicit_ids = StatusSet {
            ordered_ids: vec![id.clone()],
            subagents: vec![SubagentSnapshot {
                id: id.clone(),
                ordinal: 1,
                agent: "review".into(),
                title: "current".into(),
                mode: DelegateMode::Spawn,
                status: SubagentStatus::Working,
            }],
            failed: Vec::new(),
            failed_rows: vec![(2, SubagentError::InvalidHostResponse)],
            next_cursor: None,
        };
        assert!(project_status(explicit_ids, Some(&[id])).is_err());
    }

    #[tokio::test]
    async fn result_projection_orders_buckets_and_rejects_colliding_ids() {
        let first = test_id(1);
        let second = test_id(2);
        let third = test_id(3);
        let host = Arc::new(FakeHost {
            result_response: std::sync::Mutex::new(Some(ResultSet {
                finished: vec![
                    (third.clone(), test_outcome("third".into())),
                    (first.clone(), test_outcome("first".into())),
                ],
                pending: vec![second.clone()],
                failed: Vec::new(),
                timed_out: false,
                page: None,
            })),
            ..FakeHost::default()
        });
        let registry = build_registry(&host, DelegationCapability::operation_only());
        let (_root, ctx) = context();
        let result_call = call(
            "subagent_result",
            serde_json::json!({"ids": [first.as_str(), second.as_str(), third.as_str()], "mode": "ready"}),
        );
        let output = registry
            .execute_call_at(
                &result_call,
                occurrence("result-order"),
                None,
                &ctx,
                ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap();
        let output: serde_json::Value = serde_json::from_str(&output.content).unwrap();
        assert_eq!(output["finished"][0][0], first.as_str());
        assert_eq!(output["finished"][1][0], third.as_str());
        assert_eq!(output["pending"][0], second.as_str());
        let request = host.result_request.lock().unwrap().take().unwrap();
        assert_eq!(request.occurrence, occurrence("result-order"));

        let host = Arc::new(FakeHost {
            result_response: std::sync::Mutex::new(Some(ResultSet {
                finished: vec![(first.clone(), test_outcome("done".into()))],
                pending: vec![first.clone()],
                failed: Vec::new(),
                timed_out: false,
                page: None,
            })),
            ..FakeHost::default()
        });
        let registry = build_registry(&host, DelegationCapability::operation_only());
        let collision = call(
            "subagent_result",
            serde_json::json!({"ids": [first.as_str()], "mode": "ready"}),
        );
        let error = registry
            .execute_call_at(
                &collision,
                occurrence("result-collision"),
                None,
                &ctx,
                ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap_err();
        let ToolError::Execution { message } = error else {
            panic!("a host bucket collision must be rejected");
        };
        assert!(message.starts_with("InvalidHostResponse:"), "{message}");
    }

    #[tokio::test]
    async fn outcome_projection_bounds_escaped_text_and_omits_whole_large_paths() {
        let id = test_id(1);
        let mut outcome = test_outcome("\u{0001}あ".repeat(20_000));
        outcome.verification = vec!["v".repeat(1_000); MAX_OUTCOME_DETAIL_COUNT + 2];
        outcome.unresolved = vec!["u".repeat(1_000); MAX_OUTCOME_DETAIL_COUNT + 3];
        outcome.changed_files.tracked = vec!["a/".to_string() + &"x".repeat(100_000)];
        outcome.changed_files.shared = outcome.changed_files.tracked.clone();
        let host = Arc::new(FakeHost {
            result_response: std::sync::Mutex::new(Some(ResultSet {
                finished: vec![(id.clone(), outcome)],
                pending: Vec::new(),
                failed: Vec::new(),
                timed_out: false,
                page: None,
            })),
            ..FakeHost::default()
        });
        let registry = build_registry(&host, DelegationCapability::operation_only());
        let (_root, ctx) = context();
        let call = call(
            "subagent_result",
            serde_json::json!({"ids": [id.as_str()], "mode": "ready"}),
        );
        let output = registry
            .execute_call_at(
                &call,
                occurrence("bounded-outcome"),
                None,
                &ctx,
                ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap();
        let output: serde_json::Value = serde_json::from_str(&output.content).unwrap();
        let bounded: SubagentOutcome =
            serde_json::from_value(output["finished"][0][1].clone()).unwrap();
        assert!(serde_json::to_vec(&bounded).unwrap().len() <= MAX_OUTCOME_BYTES);
        assert!(bounded.truncation.summary);
        assert!(bounded.truncation.verification);
        assert!(bounded.truncation.unresolved);
        assert!(bounded.verification.len() <= MAX_OUTCOME_DETAIL_COUNT);
        assert!(bounded.unresolved.len() <= MAX_OUTCOME_DETAIL_COUNT);
        assert!(bounded.summary.ends_with("...[truncated]"));
        assert!(bounded.changed_files.tracked.is_empty());
        assert!(bounded.changed_files.shared.is_empty());
        assert!(bounded.changed_files.truncated);
    }

    #[test]
    fn outcome_projection_errors_when_fixed_fields_exceed_the_limit() {
        let error = test_outcome("A bounded summary".to_string())
            .bounded_to_limit(1)
            .unwrap_err();
        assert_eq!(error.classify(), serde_json::error::Category::Io, "{error}");
    }

    #[tokio::test]
    async fn cancellation_projection_rejects_duplicate_rows() {
        let first = test_id(1);
        let second = test_id(2);
        let ordered_host = Arc::new(FakeHost {
            cancel_response: std::sync::Mutex::new(Some(vec![
                (
                    second.clone(),
                    Err(SubagentError::UnknownSubagent(second.clone())),
                ),
                (first.clone(), Ok(CancelOutcome::Killed)),
            ])),
            ..FakeHost::default()
        });
        let ordered_registry =
            build_registry(&ordered_host, DelegationCapability::operation_only());
        let (_root, ctx) = context();
        let ordered_call = call(
            "subagent_cancel",
            serde_json::json!({"ids": [first.as_str(), second.as_str()]}),
        );
        let output = ordered_registry
            .execute_call(&ordered_call, &ctx, ExecutionGrant::sandboxed())
            .await
            .unwrap();
        let output: serde_json::Value = serde_json::from_str(&output.content).unwrap();
        assert_eq!(output["cancelled"][0][0], first.as_str());
        assert_eq!(output["failed"][0][0], second.as_str());

        let host = Arc::new(FakeHost {
            cancel_response: std::sync::Mutex::new(Some(vec![
                (first.clone(), Ok(CancelOutcome::Cancelled)),
                (first.clone(), Ok(CancelOutcome::Killed)),
            ])),
            ..FakeHost::default()
        });
        let registry = build_registry(&host, DelegationCapability::operation_only());
        let call = call(
            "subagent_cancel",
            serde_json::json!({"ids": [first.as_str(), second.as_str()]}),
        );
        let error = registry
            .execute_call(&call, &ctx, ExecutionGrant::sandboxed())
            .await
            .unwrap_err();
        let ToolError::Execution { message } = error else {
            panic!("a host result collision must be rejected");
        };
        assert!(message.starts_with("InvalidHostResponse:"), "{message}");
    }

    #[tokio::test]
    async fn send_tool_routes_a_valid_id_through_the_registry() {
        let id = test_id(1);
        let host = Arc::new(FakeHost::default());
        let registry = build_registry(&host, DelegationCapability::operation_only());
        let (_root, ctx) = context();
        let call = call(
            "subagent_send",
            serde_json::json!({"id": id.as_str(), "text": "continue"}),
        );
        let output = registry
            .execute_call(&call, &ctx, ExecutionGrant::sandboxed())
            .await
            .unwrap();
        let output: serde_json::Value = serde_json::from_str(&output.content).unwrap();
        assert_eq!(output["route"], "steered");
    }

    #[tokio::test]
    async fn send_tool_preserves_typed_rejection_reasons() {
        let id = test_id(1);
        let host = Arc::new(FakeHost {
            send_error: std::sync::Mutex::new(Some(SubagentError::MessageRejected {
                id: id.clone(),
                reason: MessageRejectionReason::QueueFull,
            })),
            ..FakeHost::default()
        });
        let registry = build_registry(&host, DelegationCapability::operation_only());
        let (_root, ctx) = context();
        let call = call(
            "subagent_send",
            serde_json::json!({"id": id.as_str(), "text": "continue"}),
        );
        let error = registry
            .execute_call(&call, &ctx, ExecutionGrant::sandboxed())
            .await
            .unwrap_err();
        let ToolError::Execution { message } = error else {
            panic!("a queue rejection must stay a per-call execution error");
        };
        assert!(message.starts_with("MessageRejected:"), "{message}");
        assert!(message.contains("QueueFull"), "{message}");
    }

    #[tokio::test]
    async fn send_tool_rejects_empty_or_whitespace_messages_before_host() {
        let id = test_id(1);
        let host = Arc::new(FakeHost::default());
        let registry = build_registry(&host, DelegationCapability::operation_only());
        let (_root, ctx) = context();
        let call = call(
            "subagent_send",
            serde_json::json!({"id": id.as_str(), "text": " \n\t "}),
        );
        let error = registry
            .execute_call(&call, &ctx, ExecutionGrant::sandboxed())
            .await
            .unwrap_err();
        let ToolError::Execution { message } = error else {
            panic!("empty steering text must be rejected as a tool error");
        };
        assert!(message.starts_with("EmptyMessage:"), "{message}");
        assert_eq!(host.send_calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn status_cursor_debug_output_redacts_opaque_values() {
        let scope = StatusScope::Page {
            cursor: Some("cursor-secret".to_string()),
            limit: Some(8),
        };
        assert!(!format!("{scope:?}").contains("cursor-secret"));

        let mut set = StatusSet {
            ordered_ids: Vec::new(),
            subagents: Vec::new(),
            failed: Vec::new(),
            failed_rows: Vec::new(),
            next_cursor: Some("next-cursor-secret".to_string()),
        };
        assert!(!format!("{set:?}").contains("next-cursor-secret"));
        set.next_cursor = None;
    }

    #[test]
    fn roster_schema_description_bounds_catalog_text() {
        let host = Arc::new(FakeHost {
            roster: vec![SubagentChoice {
                name: "review".into(),
                description: Some("\u{0001}".repeat(10_000)),
            }],
            ..FakeHost::default()
        });
        let registry = build_registry(&host, DelegationCapability::operation_only());
        let schema = registry.get("delegate").unwrap().schema();
        let description = schema["properties"]["agent"]["description"]
            .as_str()
            .unwrap();
        assert!(description.contains("review:"));
        assert!(description.ends_with("...[truncated]"));
        assert!(json_string_encoded_len(description) <= MAX_AGENT_SCHEMA_DESCRIPTION_BYTES);
    }

    #[test]
    fn tracked_and_untracked_tools_advertise_their_write_capability() {
        let registry = crate::tools::build_registry();
        assert_eq!(
            registry.get("bash").unwrap().write_capability(),
            WriteCapability::Untracked
        );
        assert_eq!(
            registry.get("write_file").unwrap().write_capability(),
            WriteCapability::Tracked
        );
        assert_eq!(
            registry.get("edit_file").unwrap().write_capability(),
            WriteCapability::Tracked
        );
        assert_eq!(
            registry.get("read_file").unwrap().write_capability(),
            WriteCapability::ReadOnly
        );
    }

    #[test]
    fn subagent_error_debug_hides_typed_source_details() {
        let error = SubagentError::Spawn(Arc::new(crate::runtime::RuntimeError::Policy(
            anyhow::anyhow!("provider credential=private-value"),
        )));
        assert_eq!(error.to_string(), "subagent startup failed");
        assert!(!format!("{error:?}").contains("private-value"));
    }

    #[test]
    fn per_id_failures_are_bounded_after_json_escaping() {
        let error = SubagentError::UnknownAgent {
            name: "unknown".into(),
            available: vec!["\u{0001}".repeat(1_000)],
        };
        let failure = error.failure();
        assert!(json_string_encoded_len(&failure.message) <= MAX_FAILURE_MESSAGE_BYTES);
        assert!(failure.message.ends_with("...[truncated]"));
        assert!(serde_json::to_vec(&failure).unwrap().len() < MAX_STATUS_ENTRY_BYTES);
    }

    #[test]
    fn changed_file_projection_uses_writer_attribution_and_capability() {
        let (_root, ctx) = context();
        let child = WriterId::Subagent(test_id(1));
        for (path, writer) in [
            ("shared.txt", WriterId::Root),
            ("shared.txt", child.clone()),
            ("child.txt", child.clone()),
        ] {
            crate::tools::session_changes::record_change(
                ctx.change_handle(),
                &writer,
                &crate::tools::TargetPath::from(ctx.resolve_write_target(path).unwrap()),
                ctx.workspace_root(),
                "",
                crate::tools::ChangeKind::Created,
                "content",
            );
        }

        let tracked =
            changed_files_for_writer(&ctx.change_handle(), &child, WriteCapability::Tracked);
        assert_eq!(tracked.tracked, ["child.txt", "shared.txt"]);
        assert_eq!(tracked.shared, ["shared.txt"]);
        assert!(!tracked.untracked_writes_possible);

        let untracked =
            changed_files_for_writer(&ctx.change_handle(), &child, WriteCapability::Untracked);
        assert!(untracked.untracked_writes_possible);
        assert_eq!(untracked.tracked, tracked.tracked);
    }

    #[tokio::test]
    async fn status_projection_rejects_a_host_id_collision() {
        let id = test_id(1);
        let host = Arc::new(FakeHost {
            status_response: std::sync::Mutex::new(Some(StatusSet {
                ordered_ids: vec![id.clone()],
                subagents: vec![SubagentSnapshot {
                    id: id.clone(),
                    ordinal: 1,
                    agent: "review".into(),
                    title: "current".into(),
                    mode: DelegateMode::Spawn,
                    status: SubagentStatus::Working,
                }],
                failed: vec![(id.clone(), SubagentError::UnknownSubagent(id.clone()))],
                failed_rows: Vec::new(),
                next_cursor: None,
            })),
            ..FakeHost::default()
        });
        let registry = build_registry(&host, DelegationCapability::operation_only());
        let (_root, ctx) = context();
        let call = call("subagent_status", serde_json::json!({"ids": [id.as_str()]}));
        let error = registry
            .execute_call(&call, &ctx, ExecutionGrant::sandboxed())
            .await
            .unwrap_err();
        let ToolError::Execution { message } = error else {
            panic!("a host row collision must be rejected");
        };
        assert!(message.starts_with("InvalidHostResponse:"), "{message}");
    }
}
