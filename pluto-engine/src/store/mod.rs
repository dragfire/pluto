mod sqlite;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
pub(crate) use sqlite::SqliteStore;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use thiserror::Error;

use crate::agent::{AgentState, AgentTransition, BudgetKind, ToolStatus};
use crate::providers::ToolCall;
use crate::providers::ToolCallId;
use crate::tools::PermissionRule;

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

/// Both encodings are renamed together on purpose. `sqlx` was lowercasing while
/// serde defaulted to the variant names, so rows written through one path could
/// not be read through the other: a store that predates this holds `"User"` and
/// fails to decode with `invalid value "\"User\"" for enum Role`.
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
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

/// A session's history as a request should carry it once compaction has run.
///
/// The three parts are separate because they come from different places and
/// have different rules: the checkpoint is chosen, the pinned prompts are
/// recovered from the span the checkpoint covers, and the tail is everything
/// the checkpoint does not account for.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompactedHistory {
    /// The active checkpoint, or `None` when the session has never compacted.
    pub checkpoint: Option<Checkpoint>,
    /// User prompts from the covered span that must survive it, oldest first.
    ///
    /// Empty when there is no checkpoint, because nothing has been covered and
    /// the tail already holds every prompt.
    pub pinned: Vec<Message>,
    /// Entries the checkpoint does not cover, oldest first, checkpoints
    /// excluded.
    pub tail: Vec<HistoryEntry>,
    /// Estimated bytes of every retained original non-summary entry.
    pub durable_history_bytes: usize,
    /// Number of original entries covered by the selected checkpoint.
    pub active_summary_covered_entries: Option<u64>,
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

impl CompactedHistory {
    /// The messages a request should carry, in order: pinned prompts, then the
    /// checkpoint, then the uncovered tail.
    ///
    /// Pinned prompts precede the checkpoint because the opening task is older
    /// than everything the summary describes, and a request that states the
    /// task after summarizing the work done on it reads as a new instruction.
    pub fn into_messages(self) -> Vec<Message> {
        let mut messages = self.pinned;
        if let Some(checkpoint) = self.checkpoint {
            messages.push(
                HistoryEntry::Summary {
                    covers_through_id: checkpoint.covers_through_id,
                    content: checkpoint.content,
                }
                .into_message(),
            );
        }
        messages.extend(self.tail.into_iter().map(HistoryEntry::into_message));
        messages
    }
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

#[async_trait]
pub(crate) trait HistoryStore: Send + Sync {
    async fn load_entries(&self, session_id: &str) -> Result<Vec<HistoryEntry>>;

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
        Ok(self
            .load_entries(session_id)
            .await?
            .into_iter()
            .filter(|entry| !entry.is_summary())
            .map(HistoryEntry::into_message)
            .collect())
    }

    /// The active checkpoint, the prompts pinned out of the span it covers, and
    /// the entries it does not cover.
    ///
    /// Returns an empty checkpoint and the whole history as `tail` for a
    /// session that has never compacted, so a caller needs no special case for
    /// the first turn.
    async fn load_compacted(&self, session_id: &str) -> Result<CompactedHistory>;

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
    async fn save_message(&self, session_id: &str, msg: Message) -> Result<()>;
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
}
