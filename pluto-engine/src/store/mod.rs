mod sqlite;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
pub(crate) use sqlite::SqliteStore;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use thiserror::Error;

use crate::agent::{AgentState, AgentTransition, BudgetKind, ToolStatus};
use crate::identity::{NoticeId, RuntimeKey, SubagentId};
use crate::providers::ToolCall;
use crate::providers::ToolCallId;
use crate::tools::PermissionRule;
use serde_json::Value;

/// Failures returned by the history-store boundary.
///
/// Persistence errors stay distinct from provider and tool failures so a
/// frontend can decide whether a failed write should stop a session without
/// matching on database-library error text.
#[derive(Debug, Error)]
pub enum HistoryError {
    #[error("history path is not valid UTF-8: {path}", path = .path.display())]
    InvalidPath { path: PathBuf },
    #[error("no previous session to resume")]
    NoSessions,
    #[error("unknown session {session_id:?}")]
    UnknownSession { session_id: String },
    #[error("database operation failed: {0}")]
    Database(#[source] sqlx::Error),
    #[error(
        "database uses Pluto's pre-SQLx schema; back it up and remove it before starting Pluto"
    )]
    LegacySchema,
    #[error("invalid tool-call history for session {session_id:?}: {source}")]
    InvalidMessage {
        session_id: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("invalid history entry for session {session_id:?}: {detail}")]
    InvalidEntry { session_id: String, detail: String },
    #[error("invalid agent transition for session {session_id:?}: {detail}")]
    InvalidTransition { session_id: String, detail: String },
    #[error("invalid agent state for session {session_id:?}: {source}")]
    InvalidState {
        session_id: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("invalid permission grant: {detail}")]
    InvalidGrant { detail: String },
    #[error(
        "tool-call occurrence does not identify an assistant call in session {parent_session_id:?} at message {issuing_message_id}"
    )]
    InvalidSubagentOccurrence {
        parent_session_id: String,
        issuing_message_id: i64,
    },
    #[error("invalid subagent record {subagent_id:?}: {detail}")]
    InvalidSubagentRecord { subagent_id: String, detail: String },
    #[error("subagent ordinal space is exhausted for parent session {parent_session_id:?}")]
    SubagentOrdinalExhausted { parent_session_id: String },
    #[error("subagent outcome is {actual_bytes} bytes; maximum is {max_bytes}")]
    SubagentOutcomeTooLarge {
        actual_bytes: usize,
        max_bytes: usize,
    },
    #[error("subagent status page limit {requested} is outside 1..={max}")]
    InvalidSubagentPageLimit { requested: u8, max: u8 },
    #[error(
        "subagent registration conflicts with an existing id or child session: {subagent_id:?}"
    )]
    SubagentIdentityConflict { subagent_id: String },
    #[error("subagent continuation target {subagent_id:?} is unavailable in this parent session")]
    SubagentContinuationUnavailable { subagent_id: String },
    #[error("subagent continuation target {subagent_id:?} has not finished")]
    SubagentContinuationNotFinished { subagent_id: String },
    #[error("child session for subagent {subagent_id:?} already has an active run")]
    SubagentContinuationInProgress { subagent_id: String },
    #[error("could not confirm terminal persistence for subagent {subagent_id:?}")]
    SubagentTerminalCommitUnconfirmed { subagent_id: String },
    #[error("unknown completion notice {notice_id:?}")]
    UnknownCompletionNotice { notice_id: String },
    #[error("completion notice {notice_id:?} belongs to a different parent session")]
    CompletionNoticeParentMismatch { notice_id: String },
    #[error("completion notice {notice_id:?} is not eligible for delivery")]
    CompletionNoticeIneligible { notice_id: String },
    #[error("completion notice {notice_id:?} is not terminal yet")]
    CompletionNoticeNotTerminal { notice_id: String },
    #[error("completion notice parent session {session_id:?} is not a root session")]
    CompletionNoticeParentNotRoot { session_id: String },
    #[error("invalid completion notice {notice_id:?}: {detail}")]
    InvalidCompletionNotice { notice_id: String, detail: String },
    #[error("completion notice is {actual_bytes} bytes; maximum is {max_bytes}")]
    CompletionNoticeTooLarge {
        actual_bytes: usize,
        max_bytes: usize,
    },
    #[error("completion notice page limit {requested} is outside 1..={max}")]
    InvalidCompletionNoticePageLimit { requested: u8, max: u8 },
    #[error("could not confirm completion notice delivery for {notice_id:?}")]
    CompletionNoticeDeliveryUnconfirmed { notice_id: String },
    #[error("unable to serialize {kind}: {source}")]
    Serialization {
        kind: &'static str,
        #[source]
        source: serde_json::Error,
    },
}

impl From<sqlx::Error> for HistoryError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

impl From<sqlx::migrate::MigrateError> for HistoryError {
    fn from(error: sqlx::migrate::MigrateError) -> Self {
        Self::Database(sqlx::Error::from(error))
    }
}

pub type Result<T> = std::result::Result<T, HistoryError>;

/// The serialized form of a message run, for byte comparisons.
#[cfg(test)]
pub(crate) fn msg_bytes(messages: &[Message]) -> Vec<u8> {
    serde_json::to_vec(messages).expect("messages serialize")
}

/// The index of the first message of `previous` that `next` does not repeat
/// byte for byte, or `None` when `next` starts with all of `previous`.
#[cfg(test)]
pub(crate) fn first_divergence(previous: &[Message], next: &[Message]) -> Option<usize> {
    previous.iter().enumerate().find_map(|(index, message)| {
        let same = next.get(index).is_some_and(|other| {
            msg_bytes(std::slice::from_ref(message)) == msg_bytes(std::slice::from_ref(other))
        });
        (!same).then_some(index)
    })
}

#[cfg(test)]
#[track_caller]
pub(crate) fn assert_extends(previous: &[Message], next: &[Message], context: &str) {
    if let Some(index) = first_divergence(previous, next) {
        panic!(
            "{context}: message {index} of {} is not repeated\n  sent before: {:?}\n  sent now:    {:?}",
            previous.len(),
            previous[index],
            next.get(index),
        );
    }
}

/// Serde and `sqlx` carry separate encodings and MUST be renamed together, or
/// rows written through one path cannot be read through the other. A row stored
/// as `"User"` fails to decode.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "lowercase")]
#[sqlx(type_name = "TEXT", rename_all = "lowercase")]
pub enum Role {
    #[default]
    User,
    Assistant,
    System,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    /// The assistant's reasoning tokens, when the provider reported them
    /// separately from `content`.
    ///
    /// Kept rather than displayed: a model in thinking mode is sent its own
    /// reasoning back with the turn it belongs to, and DeepSeek rejects the
    /// next request outright without it ("the `reasoning_content` in the
    /// thinking mode must be passed back to the API"). Only assistant messages
    /// ever carry it.
    #[serde(default)]
    pub reasoning: Option<String>,
    /// UI/audit outcome for a tool result. It is deliberately absent from
    /// provider payloads and optional so pre-migration rows remain readable.
    #[serde(default)]
    pub tool_status: Option<ToolOutcome>,
}

/// The durable form of [`ToolStatus`]. The two enums are kept apart because
/// only this one is serialized: a stored row must survive a change to the
/// live protocol type, and `#[serde]` on the protocol enum would make every
/// rename a migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutcome {
    Ok,
    Err,
    Cancelled,
}

// The pair is exhaustive in both directions, so the mapping lives here once
// rather than at each site that crosses the boundary. A call site that wrote
// its own match could map a status to the wrong outcome and still compile.
impl From<ToolStatus> for ToolOutcome {
    fn from(status: ToolStatus) -> Self {
        match status {
            ToolStatus::Ok => Self::Ok,
            ToolStatus::Err => Self::Err,
            ToolStatus::Cancelled => Self::Cancelled,
        }
    }
}

impl From<ToolOutcome> for ToolStatus {
    fn from(outcome: ToolOutcome) -> Self {
        match outcome {
            ToolOutcome::Ok => Self::Ok,
            ToolOutcome::Err => Self::Err,
            ToolOutcome::Cancelled => Self::Cancelled,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterruptionCause {
    UserCancellation,
    ProcessEnded,
    /// The operation exhausted one of its budget dimensions.
    ///
    /// Carries the dimension because the annotation is what the *model* reads
    /// on the next turn: "you ran out of time" and "you ran out of round trips"
    /// call for different behavior from it, and a single generic string would
    /// throw that away.
    BudgetExhausted(BudgetKind),
    /// The agent itself could not continue the turn — a tool result that could
    /// not be persisted, say.
    ///
    /// Distinct from [`Self::ProcessEnded`] because the annotation is what the
    /// model reads on the next turn, and "the process ended" is both untrue
    /// here and unactionable: the session is still live, and the missing tool
    /// replies are the part the model has to work around.
    AgentFault,
    /// The child was stopped after its bounded cancellation grace period.
    Killed,
}

impl InterruptionCause {
    /// Stable on-disk spelling. These strings are data, not display text: the
    /// column is unconstrained TEXT, so a new variant needs no migration — but
    /// a rename orphans every row already written with the old spelling.
    ///
    /// Every arm here needs its inverse in [`Self::from_db_str`]: a spelling
    /// that can be written and not read back makes the sessions it annotates
    /// fail to load. Keeping the two adjacent and exhaustive is what makes a
    /// half-added variant a compile error rather than a corrupt session.
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::UserCancellation => "user_cancellation",
            Self::ProcessEnded => "process_ended",
            Self::AgentFault => "agent_fault",
            Self::Killed => "killed",
            Self::BudgetExhausted(BudgetKind::ModelRequests) => "budget_round_trips",
            Self::BudgetExhausted(BudgetKind::ActiveTime) => "budget_active_time",
            Self::BudgetExhausted(BudgetKind::TotalTokens) => "budget_total_tokens",
            Self::BudgetExhausted(BudgetKind::NoProgress) => "budget_no_progress",
        }
    }

    /// Inverse of [`Self::as_db_str`]. `None` is an unknown spelling — a row
    /// written by a newer build, or corruption — and the caller turns it into a
    /// typed error rather than guessing a cause.
    pub fn from_db_str(text: &str) -> Option<Self> {
        match text {
            "user_cancellation" => Some(Self::UserCancellation),
            "process_ended" => Some(Self::ProcessEnded),
            "agent_fault" => Some(Self::AgentFault),
            "killed" => Some(Self::Killed),
            "budget_round_trips" => Some(Self::BudgetExhausted(BudgetKind::ModelRequests)),
            "budget_active_time" => Some(Self::BudgetExhausted(BudgetKind::ActiveTime)),
            "budget_total_tokens" => Some(Self::BudgetExhausted(BudgetKind::TotalTokens)),
            "budget_no_progress" => Some(Self::BudgetExhausted(BudgetKind::NoProgress)),
            _ => None,
        }
    }

    pub fn annotation(self) -> &'static str {
        match self {
            Self::UserCancellation => {
                "The preceding assistant reasoning, content, and tool activity was interrupted by the user and may be incomplete."
            }
            Self::ProcessEnded => {
                "The preceding assistant reasoning, content, and tool activity was interrupted because the process ended and may be incomplete."
            }
            Self::AgentFault => {
                "The preceding assistant reasoning, content, and tool activity was interrupted because the agent could not record a tool result, and may be incomplete. The results of those tool calls are unavailable; re-run any whose output you still need rather than assuming what it was."
            }
            Self::Killed => {
                "The preceding assistant reasoning, content, and tool activity was interrupted because the child was stopped after its cancellation grace period, and may be incomplete."
            }
            Self::BudgetExhausted(BudgetKind::ModelRequests) => {
                "The preceding assistant reasoning, content, and tool activity was interrupted because the prompt turn reached its model-request limit and may be incomplete. Continue from here if asked, and prefer batching independent tool calls into a single response."
            }
            Self::BudgetExhausted(BudgetKind::ActiveTime) => {
                "The preceding assistant reasoning, content, and tool activity was interrupted because the prompt turn reached its active-time limit and may be incomplete. Continue from here if asked, and prefer the most direct route to the goal."
            }
            Self::BudgetExhausted(BudgetKind::TotalTokens) => {
                "The preceding assistant reasoning, content, and tool activity was interrupted because the prompt turn reached its token limit and may be incomplete. Continue from here if asked, and keep further tool output narrow."
            }
            // The only annotation that says *what to do differently*, because
            // this is the only dimension where continuing unchanged is known to
            // be useless: the run stopped because it was repeating itself.
            Self::BudgetExhausted(BudgetKind::NoProgress) => {
                "The preceding assistant reasoning, content, and tool activity was interrupted because several model requests in a row produced no new successful tool call, and may be incomplete. Before continuing, state what is actually left to do and what is blocking it. Do not re-issue tool calls that have already been made with the same arguments — their results are already above. If a tool keeps rejecting a call, read its error and change the approach rather than retrying it."
            }
        }
    }

    pub fn tool_result(self) -> &'static str {
        match self {
            Self::UserCancellation => "Tool call cancelled because the user interrupted the turn.",
            Self::ProcessEnded => "Tool call cancelled because the agent process ended.",
            Self::AgentFault => {
                "Tool call cancelled because the agent could not record its result."
            }
            Self::Killed => "Tool call cancelled because the child was stopped.",
            Self::BudgetExhausted(_) => {
                "Tool call cancelled because the prompt turn exhausted its budget."
            }
        }
    }
}

/// A `messages` row id.
///
/// Newtyped because it is the one thing that makes a compaction checkpoint
/// reconstructible, and a bare `i64` next to the many counts and byte sizes in
/// this subsystem is an argument waiting to be swapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct MessageId(i64);

impl MessageId {
    pub fn as_i64(self) -> i64 {
        self.0
    }
}

impl From<i64> for MessageId {
    fn from(id: i64) -> Self {
        Self(id)
    }
}

/// A history entry paired with its durable row id.
///
/// Compaction uses the id as its coverage boundary. Keeping it next to the
/// decoded entry avoids reconstructing storage order after flattening.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IdentifiedHistoryEntry {
    pub id: MessageId,
    pub entry: HistoryEntry,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum HistoryEntry {
    Message(Message),
    ToolCancelled {
        tool_call_id: ToolCallId,
        cause: InterruptionCause,
    },
    TurnInterrupted {
        cause: InterruptionCause,
    },
    AgentTransition {
        transition: AgentTransition,
    },
    /// A compaction checkpoint: prose standing in for every entry up to and
    /// including `covers_through_id`.
    ///
    /// Durable history keeps the covered rows, so this entry is additive. It
    /// takes effect only through [`HistoryStore::load_compacted`]; the
    /// flattening loaders skip it, because a request carrying both a summary
    /// and the rows it summarizes states everything twice.
    Summary {
        covers_through_id: MessageId,
        content: String,
    },
    /// Text for the model that belongs to the tool result just before it, kept
    /// apart so replaying a transcript never renders it.
    Attachment {
        tool_call_id: ToolCallId,
        content: String,
    },
}

/// Between a tool result and its attachment in the flattened message.
pub(crate) const ATTACHMENT_SEPARATOR: &str = "\n\n";

/// Entries as provider messages, each attachment folded into its result.
pub(crate) fn flatten(entries: impl IntoIterator<Item = HistoryEntry>) -> Vec<Message> {
    flatten_rows(entries.into_iter().map(|entry| (None, entry)))
        .into_iter()
        .map(|identified| identified.message)
        .collect()
}

/// Entries as request messages without discarding their durable row ids.
pub(crate) fn flatten_identified(
    entries: impl IntoIterator<Item = IdentifiedHistoryEntry>,
) -> Vec<IdentifiedMessage> {
    flatten_rows(
        entries
            .into_iter()
            .map(|identified| (Some(identified.id), identified.entry)),
    )
}

fn flatten_rows(
    rows: impl Iterator<Item = (Option<MessageId>, HistoryEntry)>,
) -> Vec<IdentifiedMessage> {
    let mut messages: Vec<IdentifiedMessage> = Vec::new();
    for (id, entry) in rows {
        match entry {
            HistoryEntry::Attachment {
                tool_call_id,
                content,
            } => match messages.last_mut().filter(|identified| {
                identified.message.tool_call_id.as_deref() == Some(tool_call_id.as_str())
            }) {
                Some(result) => {
                    result.message.content.push_str(ATTACHMENT_SEPARATOR);
                    result.message.content.push_str(&content);
                }
                None => tracing::warn!(
                    tool_call_id = %tool_call_id.as_str(),
                    "dropping an attachment whose tool result is missing"
                ),
            },
            entry => messages.push(IdentifiedMessage {
                id,
                message: entry.into_message(),
            }),
        }
    }
    messages
}

impl HistoryEntry {
    /// Provider-valid representation. Typed interruption records remain typed
    /// on disk but become explicit conversation context at this boundary.
    pub fn into_message(self) -> Message {
        match self {
            Self::Message(message) => message,
            Self::ToolCancelled {
                tool_call_id,
                cause,
            } => Message {
                role: Role::Tool,
                content: cause.tool_result().to_string(),
                tool_call_id: Some(tool_call_id.as_str().to_string()),
                tool_calls: Vec::new(),
                reasoning: None,
                tool_status: Some(ToolOutcome::Cancelled),
            },
            Self::TurnInterrupted { cause } => Message {
                role: Role::System,
                content: cause.annotation().to_string(),
                tool_call_id: None,
                tool_calls: Vec::new(),
                reasoning: None,
                tool_status: None,
            },
            Self::AgentTransition { transition } => Message {
                role: Role::System,
                content: transition_annotation(&transition),
                tool_call_id: None,
                tool_calls: Vec::new(),
                reasoning: None,
                tool_status: None,
            },
            Self::Summary { content, .. } => Message {
                role: Role::System,
                content,
                tool_call_id: None,
                tool_calls: Vec::new(),
                reasoning: None,
                tool_status: None,
            },
            // Only reached alone; `flatten` folds it into its result.
            Self::Attachment {
                tool_call_id,
                content,
            } => Message {
                role: Role::Tool,
                content,
                tool_call_id: Some(tool_call_id.as_str().to_string()),
                tool_calls: Vec::new(),
                reasoning: None,
                tool_status: None,
            },
        }
    }

    /// Whether this entry is a compaction checkpoint rather than conversation.
    ///
    /// Named rather than matched inline at each call site: the flattening
    /// loaders, the tail query, and the boundary scan all need the same
    /// question answered, and three `matches!` are three chances to disagree.
    pub fn is_summary(&self) -> bool {
        matches!(self, Self::Summary { .. })
    }
}

/// A provider message paired with its durable row identity for request assembly.
///
/// This type is request-local; the id is never serialized or put on the wire.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct IdentifiedMessage {
    pub(crate) id: Option<MessageId>,
    pub(crate) message: Message,
}

/// One result and the tool that produced it, resolved by its durable row id.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StoredToolResult {
    pub(crate) message: Message,
    pub(crate) tool_name: String,
}

/// A session's history as a request should carry it once compaction has run.
///
/// The parts are separate because they come from different places and have
/// different rules: the checkpoint is chosen, the pinned prompts are recovered
/// from the span the checkpoint covers, and the tail is everything the
/// checkpoint does not account for.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct CompactedHistory {
    /// The active checkpoint, or `None` when the session has never compacted.
    pub(crate) checkpoint: Option<Checkpoint>,
    /// User prompts from the covered span that must survive it, oldest first.
    ///
    /// Empty when there is no checkpoint, because nothing has been covered and
    /// the tail already holds every prompt.
    pub(crate) pinned: Vec<IdentifiedMessage>,
    /// Entries the checkpoint does not cover, oldest first, checkpoints
    /// excluded.
    pub(crate) tail: Vec<IdentifiedHistoryEntry>,
    /// Entries the checkpoint covers, oldest first, checkpoints excluded.
    pub(crate) covered: Vec<IdentifiedHistoryEntry>,
    /// Estimated bytes of every retained original non-summary entry.
    pub(crate) durable_history_bytes: usize,
    /// Number of original entries covered by the selected checkpoint.
    pub(crate) active_summary_covered_entries: Option<u64>,
}

/// Which of the user's prompts that a checkpoint covers stay in the request:
/// the first one, and the last one unless a newer prompt follows in the tail.
pub(crate) fn pinned_prompts<T>(
    mut covered: impl DoubleEndedIterator<Item = T>,
    tail_has_prompt: bool,
) -> Vec<T> {
    let first = covered.next();
    let last = covered.next_back().filter(|_| !tail_has_prompt);
    first.into_iter().chain(last).collect()
}

impl CompactedHistory {
    /// The messages a request should carry, in order: pinned prompts, then the
    /// checkpoint, then the uncovered tail.
    ///
    /// Pinned prompts precede the checkpoint because the opening task is older
    /// than everything the summary describes, and a request that states the
    /// task after summarizing the work done on it reads as a new instruction.
    pub(crate) fn into_messages(self) -> Vec<IdentifiedMessage> {
        let mut messages = self.pinned;
        if let Some(checkpoint) = self.checkpoint {
            messages.push(IdentifiedMessage {
                id: Some(checkpoint.id),
                message: HistoryEntry::Summary {
                    covers_through_id: checkpoint.covers_through_id,
                    content: checkpoint.content,
                }
                .into_message(),
            });
        }
        messages.extend(flatten_identified(self.tail));
        messages
    }

    #[cfg(test)]
    pub(crate) fn into_plain_messages(self) -> Vec<Message> {
        self.into_messages()
            .into_iter()
            .map(|identified| identified.message)
            .collect()
    }
}

/// One persisted compaction checkpoint.
#[derive(Debug, Clone, PartialEq)]
pub struct Checkpoint {
    /// This row's own id, so a later compaction can supersede it.
    pub id: MessageId,
    /// The newest entry this summary consumed.
    pub covers_through_id: MessageId,
    pub content: String,
}

pub(crate) fn transition_annotation(transition: &AgentTransition) -> String {
    fn tools(snapshot: &crate::agent::AgentCapabilitySnapshot) -> String {
        if snapshot.tools.is_empty() {
            "(none)".to_string()
        } else {
            snapshot.tools.join(", ")
        }
    }
    format!(
        "The active agent changed from '{}' (tools: {}) to '{}' (tools: {}). This transition is system context, not user-authored transcript content.",
        transition.before.agent,
        tools(&transition.before),
        transition.after.agent,
        tools(&transition.after),
    )
}

/// The directory a session ran in, canonicalized so one project cannot become
/// two keys via `.`, a relative path, or a symlink.
///
/// A newtype rather than a bare `PathBuf` because equality here is a *policy*,
/// not a path comparison: two spellings of one directory must match, and a git
/// worktree must deliberately *not* match its main checkout — a worktree is a
/// different working set, and collapsing the two is precisely the confusion
/// this type exists to prevent. Nothing here consults git.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkspaceKey(String);

impl WorkspaceKey {
    /// Canonicalizes `path`, falling back to the path as given when it cannot
    /// be resolved. A best-effort key still groups a session with the directory
    /// the user named; dropping the record instead would lose it entirely.
    pub fn new(path: &Path) -> Self {
        let resolved = std::fs::canonicalize(path).unwrap_or_else(|error| {
            tracing::warn!(
                path = %path.display(),
                %error,
                "workspace path could not be canonicalized; keying it as written"
            );
            path.to_path_buf()
        });
        Self(resolved.display().to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn as_path(&self) -> &Path {
        Path::new(&self.0)
    }
}

impl From<&Path> for WorkspaceKey {
    fn from(path: &Path) -> Self {
        Self::new(path)
    }
}

/// Rebuilds a key from storage. Stored rows were canonicalized when written;
/// re-canonicalizing on read would silently rewrite the key of a session whose
/// directory has since been deleted or moved.
impl From<String> for WorkspaceKey {
    fn from(stored: String) -> Self {
        Self(stored)
    }
}

impl std::fmt::Display for WorkspaceKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A stored grant's row identity.
///
/// A newtype so a revocation cannot be handed a list index, which is what the
/// caller displaying `/permissions` naturally has and what would silently
/// revoke the wrong grant after a list changed underneath it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GrantId(i64);

impl GrantId {
    pub(crate) fn new(id: i64) -> Self {
        Self(id)
    }

    pub(crate) fn get(self) -> i64 {
        self.0
    }
}

impl std::fmt::Display for GrantId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

/// Rebuilds an id a frontend rendered and handed back.
///
/// Fallible on purpose: a frontend carries the id as opaque text, and text
/// that is not an id must be a typed error rather than a silent 0 — which is
/// a row number no `AUTOINCREMENT` table ever issues, so it would delete
/// nothing and report success.
impl std::str::FromStr for GrantId {
    type Err = HistoryError;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        value
            .parse()
            .map(Self)
            .map_err(|_| HistoryError::InvalidGrant {
                detail: format!("{value:?} is not a grant id"),
            })
    }
}

/// A persisted [`PermissionRule`] and the identity needed to revoke it.
///
/// The id lives here rather than on the rule so the domain type stays free of
/// storage identity: a session rule has no row and must not carry a field that
/// only means something for a persisted one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredGrant {
    pub id: GrantId,
    pub rule: PermissionRule,
}

/// Enough of a stored session to identify it without loading its messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: String,
    pub messages: usize,
    /// The session's opening request, which is what a person recognises it by.
    pub opening_prompt: String,
    /// Where the session ran, or `None` for a row written before sessions were
    /// bound to a workspace. Absent is not "nowhere": an unknown workspace must
    /// stay listable and resumable, never filtered out as a mismatch.
    pub workspace: Option<WorkspaceKey>,
    /// When the session last wrote a row, as Unix milliseconds, or `None` when
    /// every row it has predates timestamping. Absent means "unknown": it must
    /// not be rendered as the epoch or compared as if it were old.
    pub last_active_ms: Option<i64>,
}

/// Maximum compact JSON outcome size accepted by the history boundary.
///
/// The supervisor projects and truncates user-facing fields before persistence;
/// the store rejects oversized values.
pub const MAX_SUBAGENT_OUTCOME_BYTES: usize = 16 * 1024;
pub const MAX_SUBAGENT_PAGE_SIZE: u8 = 32;

/// Mode selected when a child was registered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentMode {
    Await,
    Spawn,
    Detached,
}

/// The kind of completion notice a child may produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionNoticeKind {
    Detached,
    Spawn,
}

/// The durable completion-notice state represented by a child row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoticeState {
    /// This child mode does not produce a completion notice.
    Ineligible,
    /// A stable notice id exists, but its message has not been delivered.
    Pending {
        kind: CompletionNoticeKind,
        notice_id: NoticeId,
    },
    /// The notice message was delivered at this time.
    Delivered {
        kind: CompletionNoticeKind,
        notice_id: NoticeId,
        notified_at: SystemTime,
    },
}

/// A durable terminal outcome category for one child run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentTerminalStatus {
    Completed,
    Cancelled,
    Killed,
    Failed,
    BudgetExhausted,
}

impl std::fmt::Display for SubagentTerminalStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::Killed => "killed",
            Self::Failed => "failed",
            Self::BudgetExhausted => "budget_exhausted",
        })
    }
}

/// The persisted lifecycle of a child, independent of its live UI status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentRecordStatus {
    Running,
    Cancelling,
    FinalizationFailed,
    Terminal(SubagentTerminalStatus),
}

/// Input for an occurrence-validated child registration.
#[derive(Debug, Clone)]
pub struct SubagentRegistration {
    pub id: SubagentId,
    pub child_session_id: String,
    /// Finished run whose child conversation this occurrence continues.
    pub continuation_of: Option<SubagentId>,
    pub occurrence: crate::history::ToolCallOccurrence,
    pub operation_id: Option<String>,
    /// The registering root runtime. It is stored beside `operation_id`
    /// because process-local operation ids can repeat across runtimes.
    pub runtime_key: RuntimeKey,
    pub agent: String,
    pub model: String,
    pub mode: SubagentMode,
    pub prompt: String,
    pub title: String,
    pub started_at: SystemTime,
}

/// The rows one operation-page listing may select: a root session's children
/// registered by one runtime under one operation.
#[derive(Debug, Clone, Copy)]
pub struct SubagentOperationScope<'a> {
    pub parent_session_id: &'a str,
    pub operation_id: &'a str,
    pub runtime_key: &'a RuntimeKey,
}

/// The durable child row and its registration-time allocation.
#[derive(Debug, Clone, PartialEq)]
pub struct SubagentRecord {
    pub id: SubagentId,
    pub parent_session_id: String,
    pub child_session_id: String,
    /// Immediate preceding run in this child conversation, when continued.
    pub continuation_of: Option<SubagentId>,
    /// Last durable history row before this run was registered.
    pub history_start_message_id: MessageId,
    pub ordinal: u16,
    pub occurrence: crate::history::ToolCallOccurrence,
    pub operation_id: Option<String>,
    pub agent: String,
    pub model: String,
    pub mode: SubagentMode,
    pub notice: NoticeState,
    pub prompt: String,
    pub title: String,
    pub status: SubagentRecordStatus,
    pub outcome: Option<Value>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub started_at: SystemTime,
    pub ended_at: Option<SystemTime>,
    pub retired_at: Option<SystemTime>,
}

/// Result of registration, where an occurrence replay returns the original row.
#[derive(Debug, Clone, PartialEq)]
pub struct SubagentRegistrationResult {
    pub record: SubagentRecord,
    pub created: bool,
}

/// Terminal data committed atomically with a child lifecycle transition.
#[derive(Debug, Clone, PartialEq)]
pub struct SubagentTerminalUpdate {
    pub status: SubagentTerminalStatus,
    pub outcome: Value,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub ended_at: SystemTime,
    pub retired_at: SystemTime,
}

/// Maximum UTF-8 bytes in a completion notice, including its id,
/// bounded title, status, and report-retrieval hint.
pub const MAX_NOTICE_BYTES: usize = 512;
/// Maximum UTF-8 bytes retained from a title before quoting. Spawn notices also
/// charge quote and backslash escapes against this cap.
pub const MAX_NOTICE_TITLE_BYTES: usize = 160;
pub const MAX_COMPLETION_NOTICE_PAGE_SIZE: u8 = 32;

/// A finished detached or spawned child whose compact completion notice is pending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingCompletionNotice {
    pub kind: CompletionNoticeKind,
    pub notice_id: NoticeId,
    pub subagent_id: SubagentId,
    pub ordinal: u16,
    pub title: String,
    pub status: SubagentTerminalStatus,
}

impl PendingCompletionNotice {
    /// Builds the root-history message accepted for this notice.
    pub fn message(&self) -> Message {
        let title = bounded_notice_title(self.kind, &self.title);
        let title = if title.is_empty() {
            String::new()
        } else {
            format!(" ({})", quote_notice_title(&title))
        };
        let content = match self.kind {
            CompletionNoticeKind::Detached => format!(
                "Detached subagent {}{title} finished with status {}. Use subagent_result to read its report.",
                self.subagent_id, self.status
            ),
            CompletionNoticeKind::Spawn => format!(
                "Spawned subagent {} (#{}){title} finished with status {}. Retrieve its stored report with subagent_result using the explicit id above; it remains available after the original operation ends.",
                self.subagent_id, self.ordinal, self.status
            ),
        };
        Message {
            role: Role::System,
            content,
            tool_call_id: None,
            tool_calls: Vec::new(),
            reasoning: None,
            tool_status: None,
        }
    }
}

/// One page slot. A corrupt row retains its ordinal so paging can proceed.
#[derive(Debug)]
pub struct CompletionNoticePageEntry {
    /// `None` when the durable primary key is not a canonical subagent ID.
    pub subagent_id: Option<SubagentId>,
    /// Raw SQLite ordinal so even an out-of-range value remains a page slot.
    pub ordinal: i64,
    pub notice: Result<PendingCompletionNotice>,
}

/// A bounded keyset page of pending completion notices.
#[derive(Debug)]
pub struct CompletionNoticePage {
    pub entries: Vec<CompletionNoticePageEntry>,
    /// Raw high-water value, including values outside the valid `u16` range.
    pub high_water_ordinal: i64,
    pub has_more: bool,
}

/// Result of atomically inserting a completion notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryOutcome {
    Delivered,
    AlreadyDelivered,
}

fn bounded_notice_title(kind: CompletionNoticeKind, title: &str) -> String {
    let marker = "…";
    let mut bounded = String::with_capacity(MAX_NOTICE_TITLE_BYTES);
    let mut measured_bytes = 0;
    let mut truncated = false;
    for character in title.chars() {
        let character = if character.is_control() {
            ' '
        } else {
            character
        };
        let character_bytes = match kind {
            CompletionNoticeKind::Detached => character.len_utf8(),
            CompletionNoticeKind::Spawn => escaped_notice_title_char_len(character),
        };
        if measured_bytes + character_bytes > MAX_NOTICE_TITLE_BYTES {
            truncated = true;
            break;
        }
        bounded.push(character);
        measured_bytes += character_bytes;
    }
    if truncated {
        while measured_bytes + marker.len() > MAX_NOTICE_TITLE_BYTES {
            let Some(character) = bounded.pop() else {
                break;
            };
            measured_bytes -= match kind {
                CompletionNoticeKind::Detached => character.len_utf8(),
                CompletionNoticeKind::Spawn => escaped_notice_title_char_len(character),
            };
        }
        bounded.push_str(marker);
    }
    bounded
}

fn escaped_notice_title_char_len(character: char) -> usize {
    character.len_utf8() + usize::from(matches!(character, '"' | '\\'))
}

fn quote_notice_title(title: &str) -> String {
    let mut quoted = String::with_capacity(title.len() + 2);
    quoted.push('"');
    for character in title.chars() {
        if matches!(character, '"' | '\\') {
            quoted.push('\\');
        }
        quoted.push(character);
    }
    quoted.push('"');
    quoted
}

/// One keyset page slot. Invalid rows retain their raw ordinal and any
/// canonical id so callers can advance past them without fabricating identity.
#[derive(Debug)]
pub enum SubagentPageEntry {
    /// The box keeps page slots compact beside row-specific errors.
    Record(Box<SubagentRecord>),
    Failure {
        ordinal: i64,
        id: Option<SubagentId>,
        error: HistoryError,
    },
}

impl SubagentPageEntry {
    /// The raw ordinal used to page past this row.
    pub fn ordinal(&self) -> i64 {
        match self {
            Self::Record(record) => i64::from(record.ordinal),
            Self::Failure { ordinal, .. } => *ordinal,
        }
    }

    /// The row's canonical identity, if its id could be decoded.
    pub fn id(&self) -> Option<&SubagentId> {
        match self {
            Self::Record(record) => Some(&record.id),
            Self::Failure { id, .. } => id.as_ref(),
        }
    }

    /// Return the decoded record or the row-specific validation error.
    pub fn into_record(self) -> Result<SubagentRecord> {
        match self {
            Self::Record(record) => Ok(*record),
            Self::Failure { error, .. } => Err(error),
        }
    }
}

/// A bounded child page scoped to one parent and a captured high-water mark.
#[derive(Debug)]
pub struct SubagentPage {
    pub entries: Vec<SubagentPageEntry>,
    pub high_water_ordinal: i64,
    pub has_more: bool,
}

/// Result of conditionally writing a terminal row.
#[derive(Debug, Clone, PartialEq)]
pub enum SubagentTerminalWrite {
    Applied,
    AlreadyApplied,
    AlreadyTerminal(Box<SubagentRecord>),
    NotFound,
}

/// Durable evidence that failed terminal finalization can be retired safely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubagentFinalizationCheckpoint {
    /// A `finalization_failed` status is stored, either now or already.
    Marked,
    /// A terminal status is already stored.
    AlreadyTerminal,
    /// The parent-scoped subagent row no longer exists.
    Missing,
}

#[async_trait]
pub(crate) trait HistoryStore: Send + Sync {
    async fn load_identified_entries(
        &self,
        session_id: &str,
    ) -> Result<Vec<IdentifiedHistoryEntry>>;

    async fn load_entries(&self, session_id: &str) -> Result<Vec<HistoryEntry>> {
        Ok(self
            .load_identified_entries(session_id)
            .await?
            .into_iter()
            .map(|identified| identified.entry)
            .collect())
    }

    /// Non-summary rows strictly after `after` and through `through`, oldest
    /// first. Used to build a checkpoint from only the newly covered span.
    async fn load_entries_span(
        &self,
        session_id: &str,
        after: Option<MessageId>,
        through: MessageId,
    ) -> Result<Vec<IdentifiedHistoryEntry>>;

    /// Every entry as a provider message, checkpoints excluded.
    ///
    /// Checkpoints are skipped rather than flattened: this is the *durable*
    /// view, and a request carrying both a summary and the rows it summarizes
    /// states everything twice. Callers that want the compacted shape ask for
    /// it by name through [`Self::load_compacted`].
    async fn load_history(&self, session_id: &str) -> Result<Vec<Message>> {
        let entries = self.load_entries(session_id).await?;
        Ok(flatten(
            entries.into_iter().filter(|entry| !entry.is_summary()),
        ))
    }

    /// Saves a tool result together with the attachment the model reads after
    /// it, both or neither.
    async fn save_attached_result(
        &self,
        session_id: &str,
        result: Message,
        tool_call_id: &ToolCallId,
        attachment: &str,
    ) -> Result<()>;

    /// The active checkpoint, the prompts pinned out of the span it covers, and
    /// the entries it does not cover.
    ///
    /// Returns an empty checkpoint and the whole history as `tail` for a
    /// session that has never compacted, so a caller needs no special case for
    /// the first turn.
    async fn load_compacted(&self, session_id: &str) -> Result<CompactedHistory>;

    /// Loads one tool-result row only when both its session and row id match.
    async fn load_tool_result(
        &self,
        session_id: &str,
        id: MessageId,
    ) -> Result<Option<StoredToolResult>>;

    /// Publish a checkpoint covering every entry through `covers_through_id`.
    ///
    /// A single insert that deletes nothing, which is what makes this atomic
    /// without a transaction: a crash leaves either the previous checkpoint or
    /// this one, and no interleaving produces a third state.
    async fn save_checkpoint(
        &self,
        session_id: &str,
        covers_through_id: MessageId,
        content: &str,
    ) -> Result<()>;

    /// Every `tool_call_id` appearing at or below `boundary`.
    ///
    /// Lives here because ids do: the flattening loaders discard them, so a
    /// caller cannot tell a call inside a checkpoint's span from one in the
    /// live tail. Forgetting a tail call's artifacts would invalidate evidence
    /// the model can still see.
    ///
    /// Both halves of a tool-call group contribute — the assistant message
    /// that issued the call and the row that answered it — because a call
    /// whose result was cancelled appears only in the second.
    async fn covered_tool_call_ids(
        &self,
        session_id: &str,
        boundary: MessageId,
    ) -> Result<Vec<String>>;

    /// The newest entry id at or below which a checkpoint boundary may be
    /// placed, scanning back from the newest entry and stopping `keep_recent`
    /// entries short of it.
    ///
    /// Returns `None` when no legal boundary exists. A boundary is legal only
    /// between complete tool-call groups: every `tool_calls` issued at or below
    /// it must have its results at or below it too, or the request opens with
    /// an orphaned tool result that providers reject.
    async fn checkpoint_boundary(
        &self,
        session_id: &str,
        keep_recent: usize,
    ) -> Result<Option<MessageId>>;
    async fn append_message_identified(&self, session_id: &str, msg: Message) -> Result<MessageId>;

    async fn save_message(&self, session_id: &str, msg: Message) -> Result<()> {
        self.append_message_identified(session_id, msg)
            .await
            .map(|_| ())
    }
    async fn save_messages(&self, session_id: &str, messages: &[Message]) -> Result<()>;
    async fn save_agent_transition(
        &self,
        session_id: &str,
        transition: AgentTransition,
    ) -> Result<()>;
    async fn get_state(&self, session_id: &str) -> Result<AgentState>;
    async fn update_state(&self, session_id: &str, state: AgentState) -> Result<()>;

    /// Atomically close unresolved tool calls, record the interruption, and
    /// normalize the session to Idle. Repeating the same reconciliation is a
    /// no-op and returns no calls.
    async fn finalize_interruption(
        &self,
        session_id: &str,
        unresolved: &[ToolCallId],
        cause: InterruptionCause,
    ) -> Result<Vec<ToolCallId>>;

    /// Binds `session_id` to the workspace it runs in.
    ///
    /// Idempotent, and deliberately first-write-wins: a session's workspace is
    /// the directory it was born in. Resuming it elsewhere must surface as a
    /// mismatch, not quietly rewrite where it came from.
    async fn register_session(&self, session_id: &str, workspace: &WorkspaceKey) -> Result<()>;

    /// Stored sessions, most recently active first.
    ///
    /// Recency comes from the message id, which is monotonic across the whole
    /// table, so ordering needs no timestamp column and cannot disagree with
    /// insertion order.
    async fn list_sessions(&self) -> Result<Vec<SessionSummary>>;

    /// Persist a host-approval grant for `workspace`.
    ///
    /// Rejects a rule whose scope is not [`GrantScope::Workspace`]: a session
    /// grant has no expiry, and writing one here would create the
    /// never-expiring row this schema deliberately cannot represent.
    async fn save_grant(&self, workspace: &WorkspaceKey, rule: &PermissionRule) -> Result<GrantId>;

    /// Grants for `workspace` that are still live at `now`.
    ///
    /// Deletes the expired rows it passes over: they are the only reader, so
    /// pruning here is what keeps a long-lived project's table from growing
    /// without bound.
    ///
    /// A row that will not decode is logged and skipped, never fatal. One
    /// unusable grant must not cost the user the working grants beside it.
    async fn load_grants(
        &self,
        workspace: &WorkspaceKey,
        now: SystemTime,
    ) -> Result<Vec<StoredGrant>>;

    /// Remove one grant. Revoking an id that is already gone is not an error —
    /// the caller's intent is satisfied either way.
    async fn revoke_grant(&self, id: GrantId) -> Result<()>;

    async fn register_subagent(
        &self,
        registration: SubagentRegistration,
    ) -> Result<SubagentRegistrationResult>;
    async fn get_subagent(
        &self,
        parent_session_id: &str,
        id: &SubagentId,
    ) -> Result<Option<SubagentRecord>>;
    async fn get_subagent_by_occurrence(
        &self,
        occurrence: &crate::history::ToolCallOccurrence,
    ) -> Result<Option<SubagentRecord>>;
    async fn list_subagents_page(
        &self,
        parent_session_id: &str,
        after_ordinal: Option<i64>,
        high_water_ordinal: Option<i64>,
        limit: u8,
    ) -> Result<SubagentPage>;
    /// Reads a keyset page of `scope`'s rows. `high_water_ordinal` is captured
    /// from the scoped rows when `None` and returned for the next cursor.
    async fn list_operation_subagents_page(
        &self,
        scope: SubagentOperationScope<'_>,
        after_ordinal: Option<i64>,
        high_water_ordinal: Option<i64>,
        limit: u8,
    ) -> Result<SubagentPage>;
    async fn mark_subagent_cancelling(
        &self,
        parent_session_id: &str,
        id: &SubagentId,
    ) -> Result<Option<SubagentRecord>>;
    async fn mark_subagent_finalization_failed(
        &self,
        parent_session_id: &str,
        id: &SubagentId,
    ) -> Result<Option<SubagentRecord>>;
    async fn checkpoint_subagent_finalization_failed(
        &self,
        parent_session_id: &str,
        id: &SubagentId,
    ) -> Result<SubagentFinalizationCheckpoint>;
    async fn finish_subagent(
        &self,
        parent_session_id: &str,
        id: &SubagentId,
        update: SubagentTerminalUpdate,
    ) -> Result<SubagentTerminalWrite>;
    async fn load_reconcilable_subagents(
        &self,
        parent_session_id: &str,
    ) -> Result<Vec<SubagentPageEntry>>;

    async fn insert_completion_notice(
        &self,
        parent_session_id: &str,
        notice_id: &NoticeId,
        message: Message,
    ) -> Result<DeliveryOutcome>;

    async fn list_pending_completion_notices_page(
        &self,
        parent_session_id: &str,
        after_ordinal: Option<i64>,
        high_water_ordinal: Option<i64>,
        limit: u8,
    ) -> Result<CompletionNoticePage>;
}
