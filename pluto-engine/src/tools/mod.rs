pub mod background;
pub mod bash;
pub mod context;
pub mod diff;
pub(crate) mod external;
pub mod fs;
pub mod grants;
mod lookup;
pub(crate) mod mcp;
#[cfg(test)]
pub(crate) mod namespace_tests;
mod origin;
pub mod plan;
#[cfg(test)]
pub(crate) mod race;
pub(crate) mod reach;
pub mod sandbox;
pub mod search;
pub mod session_changes;
pub(crate) mod skills;
pub mod subagent;
mod view;
pub(crate) mod walk;
pub mod web_search;

use std::{collections::BTreeSet, fmt, sync::Arc};

use async_trait::async_trait;
use serde::de::Error as _;
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use crate::access::ExternalAccessMode;
use crate::agent::ToolFilter;
use crate::providers::{ToolCall, ToolCallArgs};
use crate::registry::{Named, Registry};

#[derive(Debug, Error)]
pub enum ToolConfigError {
    #[error("invalid web search configuration: {0}")]
    WebSearch(#[from] web_search::WebSearchError),
}

pub use background::{
    BACKGROUND_DETAIL_OUTPUT_LINES, BackgroundCommandManager, BackgroundDrain, BackgroundJobDetail,
    BackgroundJobSummary, BackgroundOutputLine, BackgroundTaskStatus, BackgroundUiSnapshot,
};
pub use context::{
    ApprovalPolicy, ExecutionContext, ExecutionPolicy, MutationAdmissionError, MutationDrain,
    MutationSupervisor, TargetBoundary, TargetPath, WorkspacePath,
};
pub use external::{
    CanonicalTarget, ExternalAction, ExternalFilesystemRequest, ExternalOperation,
    ExternalReadGrant, ExternalTarget, PathArgument,
};
pub use grants::{GrantKey, GrantScope, PermissionRule};
pub(crate) use origin::NAMESPACE_PREFIX;
pub use origin::{NamespaceId, NamespaceIdError, ToolOrigin};
pub use plan::{PlanItem, PlanReport, PlanStatus};
pub use reach::ApprovedFile;
pub use sandbox::{ExternalRunnerConfig, SandboxBackend};
pub use session_changes::{ChangeKind, ChangeLedgerHandle, DiffError, DiffOutcome};
pub use subagent::{
    ChildCleanup, ChildCleanupOutcome, CleanupIncompleteReason, CleanupReport, DelegateMode,
    MessageRejectionReason, SubagentCleanup, SubagentError, SubagentHost, TerminalStatus,
};
pub use view::FilteredToolView;

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, Serialize, Deserialize, strum::VariantArray)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalReason {
    /// The model explicitly requested execution with the host policy.
    ExplicitHostRequest,
    /// The model requested the default sandbox policy, but no backend can
    /// provide that policy in this runtime.
    SandboxUnavailable,
    /// The tool sends model-derived data to an external network service.
    ExternalNetworkRequest,
    /// The call runs a tool on an MCP server outside Pluto's control.
    McpToolCall,
    /// The call reads a file outside the workspace and the configured roots.
    ExternalFileRead,
    /// The call writes a file outside the workspace.
    ExternalFileWrite,
}

/// Every reason, in declaration order.
pub const ALL_APPROVAL_REASONS: &[ApprovalReason] =
    <ApprovalReason as strum::VariantArray>::VARIANTS;

impl ApprovalReason {
    /// Whether only the user's answer to this exact call can authorize it.
    ///
    /// Automatic approval and a generic host grant never do.
    pub fn requires_explicit_answer(self) -> bool {
        match self {
            Self::ExternalFileRead | Self::ExternalFileWrite => true,
            Self::ExplicitHostRequest
            | Self::SandboxUnavailable
            | Self::ExternalNetworkRequest
            | Self::McpToolCall => false,
        }
    }

    /// Whether approving one call may found a [`PermissionRule`] for later ones.
    pub fn may_found_rule(self) -> bool {
        match self {
            Self::ExplicitHostRequest | Self::SandboxUnavailable | Self::ExternalNetworkRequest => {
                true
            }
            Self::McpToolCall | Self::ExternalFileRead | Self::ExternalFileWrite => false,
        }
    }

    /// Whether an answer that allows the call may cover no other call.
    pub fn is_allowed_alone(self) -> bool {
        match self {
            Self::McpToolCall => true,
            Self::ExplicitHostRequest
            | Self::SandboxUnavailable
            | Self::ExternalNetworkRequest
            | Self::ExternalFileRead
            | Self::ExternalFileWrite => false,
        }
    }
}

/// How a call that requires host approval got — or did not get — it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrantResolution {
    /// Policy or a live session grant already covers this call.
    AutoApproved(ApprovalReason),
    /// The host must be asked.
    NeedsAsk(ApprovalReason),
}

impl Serialize for GrantResolution {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            // Keep the pre-resolution representation readable so a session
            // paused by an older Pluto can still resume after an upgrade.
            Self::NeedsAsk(reason) => reason.serialize(serializer),
            Self::AutoApproved(reason) => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("resolution", "auto_approved")?;
                map.serialize_entry("reason", reason)?;
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for GrantResolution {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        match value {
            serde_json::Value::String(_) => serde_json::from_value(value)
                .map(Self::NeedsAsk)
                .map_err(D::Error::custom),
            serde_json::Value::Object(object)
                if object.get("resolution").and_then(serde_json::Value::as_str)
                    == Some("auto_approved") =>
            {
                let reason = object
                    .get("reason")
                    .cloned()
                    .ok_or_else(|| D::Error::custom("auto-approved grant has no reason"))?;
                serde_json::from_value(reason)
                    .map(Self::AutoApproved)
                    .map_err(D::Error::custom)
            }
            _ => Err(D::Error::custom("invalid grant resolution")),
        }
    }
}

/// What the reason means *for this call*, which is the only thing worth saying
/// next to a command the user is deciding about.
///
/// Both strings named a configuration fact before: "no sandbox runner is
/// configured" is identical on every prompt in the default setup, so it carried
/// no per-call information and sat exactly where a warning goes. The remedy for
/// that fact is a startup notice, not a line on every approval.
///
/// The two stay deliberately unalike in tone. `SandboxUnavailable` is the
/// routine case and reads flatly; `ExplicitHostRequest` is the model asking to
/// leave the sandbox, which is rarer and worth sounding different — levelling
/// their wording would hide the one that matters inside the one that does not.
impl fmt::Display for ApprovalReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ExplicitHostRequest => {
                formatter.write_str("the model asked to bypass the sandbox")
            }
            Self::SandboxUnavailable => formatter.write_str("runs directly on your machine"),
            Self::ExternalNetworkRequest => {
                formatter.write_str("sends your query to an outside service")
            }
            Self::McpToolCall => formatter.write_str("calls a tool on an MCP server"),
            Self::ExternalFileRead => formatter.write_str("reads a file outside the workspace"),
            Self::ExternalFileWrite => formatter.write_str("writes a file outside the workspace"),
        }
    }
}

/// Why a call needs host approval.
///
/// The external file reasons are not among them, because such a call must say
/// which files it means: see [`ExecutionRequirement::ExternalFilesystem`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostApprovalReason {
    ExplicitHostRequest,
    SandboxUnavailable,
    ExternalNetworkRequest,
    McpToolCall,
}

impl From<HostApprovalReason> for ApprovalReason {
    fn from(reason: HostApprovalReason) -> Self {
        match reason {
            HostApprovalReason::ExplicitHostRequest => Self::ExplicitHostRequest,
            HostApprovalReason::SandboxUnavailable => Self::SandboxUnavailable,
            HostApprovalReason::ExternalNetworkRequest => Self::ExternalNetworkRequest,
            HostApprovalReason::McpToolCall => Self::McpToolCall,
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
#[error("host approval cannot cover a call that {0}")]
pub struct NotAHostApprovalReason(ApprovalReason);

impl TryFrom<ApprovalReason> for HostApprovalReason {
    type Error = NotAHostApprovalReason;

    fn try_from(reason: ApprovalReason) -> std::result::Result<Self, Self::Error> {
        match reason {
            ApprovalReason::ExplicitHostRequest => Ok(Self::ExplicitHostRequest),
            ApprovalReason::SandboxUnavailable => Ok(Self::SandboxUnavailable),
            ApprovalReason::ExternalNetworkRequest => Ok(Self::ExternalNetworkRequest),
            ApprovalReason::McpToolCall => Ok(Self::McpToolCall),
            ApprovalReason::ExternalFileRead | ApprovalReason::ExternalFileWrite => {
                Err(NotAHostApprovalReason(reason))
            }
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub enum ExecutionRequirement {
    #[default]
    Sandboxed,
    HostApproval(HostApprovalReason),
    ExternalFilesystem(ExternalFilesystemRequest),
}

impl ExecutionRequirement {
    pub fn approval_reason(&self) -> Option<ApprovalReason> {
        match self {
            Self::Sandboxed => None,
            Self::HostApproval(reason) => Some((*reason).into()),
            Self::ExternalFilesystem(request) => Some(request.approval_reason()),
        }
    }
}

/// What one call may do. Not `Clone`, and dispatch consumes it, so it cannot
/// serve a second call.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ExecutionGrant(GrantKind);

#[derive(Debug, Default, PartialEq, Eq)]
enum GrantKind {
    #[default]
    Sandboxed,
    HostApproved(HostApprovalReason),
    ExternalFilesystem(ExternalFilesystemRequest),
    HostDenied,
    AnswerRejected,
}

impl ExecutionGrant {
    pub fn sandboxed() -> Self {
        Self(GrantKind::Sandboxed)
    }

    /// What the tool may act on, if this grant is for exactly what the call
    /// needs now. A read that nobody was asked about because `scopes` cover it
    /// gets a grant for the files `required` names.
    fn authorize(
        self,
        required: ExecutionRequirement,
        scopes: &external::ExternalReadScopes,
    ) -> Result<Self> {
        use ExecutionRequirement as Required;

        match (self.0, required) {
            (GrantKind::HostDenied, _) => Err(ToolError::HostApprovalDenied),
            (GrantKind::AnswerRejected, _) => Err(ToolError::ApprovalAnswerRejected),
            (GrantKind::Sandboxed, Required::Sandboxed) => Ok(Self::sandboxed()),
            (GrantKind::Sandboxed, Required::HostApproval(_)) => {
                Err(ToolError::HostApprovalRequired)
            }
            (GrantKind::Sandboxed, Required::ExternalFilesystem(request))
                if scopes.cover(&request) =>
            {
                Ok(Self::external_filesystem(request))
            }
            (GrantKind::Sandboxed, Required::ExternalFilesystem(request)) => Err(
                ToolError::ExternalApprovalRequired(request.approval_reason()),
            ),
            (GrantKind::HostApproved(approved), Required::HostApproval(needed))
                if approved == needed =>
            {
                Ok(Self::host_approved(approved))
            }
            (GrantKind::ExternalFilesystem(approved), Required::ExternalFilesystem(needed))
                if approved == needed =>
            {
                Ok(Self::external_filesystem(approved))
            }
            (GrantKind::HostApproved(_) | GrantKind::ExternalFilesystem(_), _) => {
                Err(ToolError::ApprovalMismatch)
            }
        }
    }

    /// The files this grant lets a filesystem tool reach beyond its configured
    /// roots.
    pub(crate) fn into_file_authority(self) -> reach::FileAuthority {
        match self.0 {
            GrantKind::ExternalFilesystem(request) => reach::FileAuthority::external(request),
            GrantKind::Sandboxed
            | GrantKind::HostApproved(_)
            | GrantKind::HostDenied
            | GrantKind::AnswerRejected => reach::FileAuthority::default(),
        }
    }

    pub(crate) fn host_approved(reason: HostApprovalReason) -> Self {
        Self(GrantKind::HostApproved(reason))
    }

    /// Only for a request the user allowed. Outside this file,
    /// `execution_grant_for_call` is the one caller in production.
    pub(crate) fn external_filesystem(request: ExternalFilesystemRequest) -> Self {
        Self(GrantKind::ExternalFilesystem(request))
    }

    pub(crate) fn host_denied() -> Self {
        Self(GrantKind::HostDenied)
    }

    /// The user's answer could not be accepted, which is not a denial.
    pub(crate) fn answer_rejected() -> Self {
        Self(GrantKind::AnswerRejected)
    }

    pub(crate) fn is_host_approved(&self) -> bool {
        matches!(self.0, GrantKind::HostApproved(_))
    }
}

/// Errors produced by the tool registry during `execute_call`.
///
/// Distinguishes "tool not found" from "tool ran but returned an error" so the
/// FSM can emit `ToolFailed` appropriately (D6).
#[derive(Debug, Error)]
pub enum ToolError {
    #[error("unknown tool: {0}")]
    UnknownTool(String),
    #[error("invalid tool arguments: {0}")]
    InvalidArguments(String),
    #[error("tool execution failed: {message}")]
    Execution { message: String },
    /// A failed tool call still established a path-keyed ledger fact that the
    /// runner must be able to revoke if this error result is trimmed.
    #[error("tool execution failed: {message}")]
    ExecutionWithArtifact {
        message: String,
        artifact_path: String,
    },
    #[error("host execution was not approved")]
    HostApprovalRequired,
    #[error("the user denied this call, so it was not run")]
    HostApprovalDenied,
    #[error(
        "the approval answer did not match what was offered for this call, so the call was not run"
    )]
    ApprovalAnswerRejected,
    #[error("the call {0}, which was not approved, so it was not run")]
    ExternalApprovalRequired(ApprovalReason),
    #[error(
        "what this call needs is not what was approved, so it was not run. Something it depends \
         on changed in between; issue the call again to ask for approval"
    )]
    ApprovalMismatch,
}

impl ToolError {
    /// A stable slug for the variant, safe to log and to aggregate on.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::UnknownTool(_) => "unknown_tool",
            Self::InvalidArguments(_) => "invalid_arguments",
            Self::Execution { .. } => "execution",
            Self::ExecutionWithArtifact { .. } => "execution_with_artifact",
            Self::HostApprovalRequired => "host_approval_required",
            Self::HostApprovalDenied => "host_approval_denied",
            Self::ApprovalAnswerRejected => "approval_answer_rejected",
            Self::ExternalApprovalRequired(_) => "external_approval_required",
            Self::ApprovalMismatch => "approval_mismatch",
        }
    }

    /// What may go in a default log line about this error.
    ///
    /// `InvalidArguments` is serde's text, which quotes the rejected value
    /// (`unknown variant "…"`), and the model chose that value, so it is
    /// measured rather than quoted. `Execution*` wrap whatever a tool wrote
    /// about its failure, which can include file content or command output.
    /// `UnknownTool` carries its name: a tool name is the same class of
    /// lifecycle metadata as the provider and model this log line already
    /// names, and which tool the model asked for is the whole diagnostic
    /// value of an unknown-tool line. The approval variants are fixed
    /// text. The full message still goes to the tool result the model reads
    /// and, with `payload_logging_enabled`, to the log.
    pub fn safe_detail(&self) -> String {
        match self {
            Self::UnknownTool(name) => format!("name={name}"),
            Self::InvalidArguments(message)
            | Self::Execution { message }
            | Self::ExecutionWithArtifact { message, .. } => {
                format!("message_bytes={}", message.len())
            }
            Self::HostApprovalRequired
            | Self::HostApprovalDenied
            | Self::ApprovalAnswerRejected
            | Self::ExternalApprovalRequired(_)
            | Self::ApprovalMismatch => self.to_string(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct ToolFailureArtifact {
    pub(crate) message: String,
    pub(crate) artifact_path: String,
}

impl fmt::Display for ToolFailureArtifact {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ToolFailureArtifact {}

pub(crate) fn tool_error_with_artifact(
    message: impl Into<String>,
    artifact_path: impl Into<String>,
) -> anyhow::Error {
    anyhow::Error::new(ToolFailureArtifact {
        message: message.into(),
        artifact_path: artifact_path.into(),
    })
}

impl From<anyhow::Error> for ToolError {
    fn from(error: anyhow::Error) -> Self {
        if let Some(artifact) = error.downcast_ref::<ToolFailureArtifact>() {
            return Self::ExecutionWithArtifact {
                message: artifact.message.clone(),
                artifact_path: artifact.artifact_path.clone(),
            };
        }
        Self::Execution {
            message: error.to_string(),
        }
    }
}

impl ToolError {
    pub(crate) fn artifact_path(&self) -> Option<&str> {
        match self {
            Self::ExecutionWithArtifact { artifact_path, .. } => Some(artifact_path),
            Self::UnknownTool(_)
            | Self::InvalidArguments(_)
            | Self::Execution { .. }
            | Self::HostApprovalRequired
            | Self::HostApprovalDenied
            | Self::ApprovalAnswerRejected
            | Self::ExternalApprovalRequired(_)
            | Self::ApprovalMismatch => None,
        }
    }
}

impl From<serde_json::Error> for ToolError {
    fn from(error: serde_json::Error) -> Self {
        Self::InvalidArguments(error.to_string())
    }
}

pub type Result<T> = std::result::Result<T, ToolError>;

/// A re-fetchable artifact a tool's result reflects.
///
/// Populated by every tool that establishes read-ledger evidence for a path:
/// `read_file` for a whole-file read, and `write_file` and `edit_file` for the
/// post-image each leaves behind. A failed `edit_file` can establish
/// revision-only evidence before it returns its refusal, so that path travels
/// on [`ToolError::ExecutionWithArtifact`] instead of a successful output.
/// It exists so a later trim of the conversation can tell the session read
/// ledger to forget the path *without re-parsing the call's JSON arguments* —
/// the agent runtime has no business knowing what shape any tool's arguments
/// take.
///
/// The two are a pair: a tool that touches the ledger without attaching this
/// leaves evidence a trim can never revoke, so the freshness gate keeps
/// vouching for bytes the model can no longer see.
/// Several paths, not one: `edit_file`'s multi-file batch refreshes the read
/// ledger for every file it wrote, so a result that could name only one of them
/// would leave the rest authorized after a trim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolResultMetadata {
    pub artifact_paths: Vec<String>,
}

impl ToolResultMetadata {
    /// The single-path case: `read_file`, `write_file`, and any tool whose
    /// result stands for exactly one file.
    pub fn single(path: impl Into<String>) -> Self {
        Self {
            artifact_paths: vec![path.into()],
        }
    }

    /// Every path a batched result vouches for.
    pub fn many(paths: impl IntoIterator<Item = String>) -> Self {
        Self {
            artifact_paths: paths.into_iter().collect(),
        }
    }
}

/// A tool's result: the text a provider sees, plus whatever re-fetchable
/// identity the tool that produced it chose to attach.
///
/// Most tools never set `metadata` — `bash`, `search_files`, and
/// `list_directory` return output nothing else can re-derive by path, so
/// there is nothing to record.
#[derive(Clone, Debug, Default)]
pub struct ToolOutput {
    pub content: String,
    pub metadata: Option<ToolResultMetadata>,
    /// The files a successful call read or changed. Unlike `metadata`, this
    /// says nothing about the read ledger.
    pub files: Vec<TouchedFile>,
}

impl From<String> for ToolOutput {
    fn from(content: String) -> Self {
        Self {
            content,
            metadata: None,
            files: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TouchedFile {
    /// Canonical, as the tool resolved it.
    pub path: std::path::PathBuf,
    /// The result text shows the whole file.
    pub shown_whole: bool,
}

/// The JSON schema a tool advertises for its arguments, derived from `T`.
///
/// `schemars::schema_for!` walks the derived `JsonSchema` impl and cannot fail,
/// and serializing the `RootSchema` it returns cannot fail either: every map in
/// it is keyed by `String` and every value is a JSON-representable `Schema`
/// node. One helper states that once, instead of every `schema()` impl
/// carrying its own `unwrap` on a production path.
///
/// The fallback is deliberate rather than an `unwrap` in disguise: if a future
/// `JsonSchema` impl did produce something unserializable, the model loses a
/// precise tool description rather than the session losing its terminal.
pub(crate) fn schema_json<T: schemars::JsonSchema>() -> serde_json::Value {
    let schema = schemars::schema_for!(T);
    serde_json::to_value(schema).unwrap_or_else(|error| {
        tracing::error!(%error, "could not serialize a tool's argument schema");
        serde_json::json!({"type": "object"})
    })
}

/// Recursively sort every JSON object key while preserving array element
/// order (never reorder `required`, `enum`, or any other array). Rebuilding
/// each object by inserting keys in ascending order yields identical iteration
/// order under both `serde_json` map implementations (`BTreeMap` and
/// `preserve_order`'s `IndexMap`).
pub fn canonicalize_json_keys(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut pairs: Vec<(&String, &serde_json::Value)> = map.iter().collect();
            pairs.sort_by(|left, right| left.0.cmp(right.0));
            let mut sorted = serde_json::Map::with_capacity(pairs.len());
            for (key, entry) in pairs {
                sorted.insert(key.clone(), canonicalize_json_keys(entry));
            }
            serde_json::Value::Object(sorted)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(canonicalize_json_keys).collect())
        }
        other => other.clone(),
    }
}

/// Complete provider-facing tool schema with recursively canonical object keys.
fn complete_tool_schema(tool: &dyn Tool) -> serde_json::Value {
    let envelope = serde_json::json!({
        "type": "function",
        "function": {
            "name": tool.name(),
            "description": tool.description(),
            "parameters": tool.schema(),
        }
    });
    canonicalize_json_keys(&envelope)
}

/// How this tool can change workspace files.
///
/// `Tracked` writes use the shared mutation lock and change ledger. `Untracked`
/// tools can change files through another channel, as `bash` can.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WriteCapability {
    #[default]
    ReadOnly,
    Tracked,
    Untracked,
}

/// Immutable metadata for one dispatched tool call.
///
/// It travels with the call instead of living in [`ExecutionContext`], which
/// is shared by concurrently executing calls in the same response.
#[derive(Clone, Debug, Default)]
pub struct ToolInvocation {
    pub occurrence: Option<crate::history::ToolCallOccurrence>,
    pub operation_id: Option<crate::identity::OperationId>,
    /// Names exposed to the agent that made the call, when the runtime knows
    /// them.
    pub offered: Option<BTreeSet<String>>,
}

#[async_trait]
pub trait Tool: Named + Send + Sync + fmt::Debug {
    fn description(&self) -> &str;
    fn schema(&self) -> serde_json::Value;
    /// Decides which namespace wildcards match this tool; its name never does.
    fn origin(&self) -> ToolOrigin {
        ToolOrigin::Native
    }
    /// What [`Tool::origin`] calls this tool. It can hold any character.
    fn name_at_origin(&self) -> &str {
        self.name()
    }
    fn write_capability(&self) -> WriteCapability {
        WriteCapability::ReadOnly
    }
    /// What the call needs before it may run.
    ///
    /// Asked when the call is planned and again just before it runs. The call
    /// is refused if the second answer is not what was granted.
    fn execution_requirement(
        &self,
        _raw_args: &str,
        _ctx: &ExecutionContext,
    ) -> Result<ExecutionRequirement> {
        Ok(ExecutionRequirement::Sandboxed)
    }
    /// How a host approval of this call may be reused for later calls.
    ///
    /// Only meaningful for a tool whose [`Tool::execution_requirement`] can
    /// return [`ExecutionRequirement::HostApproval`]; nothing asks an
    /// auto-sandboxed tool for a key, and approval of external files is never
    /// reused.
    ///
    /// The tool answers rather than the runner because the argument schema is
    /// the tool's own. A runner that matched on tool names would need a new arm
    /// per approval-requiring tool, and the arm nobody remembered to add would
    /// fail *open* — the default here fails closed instead.
    fn grant_key(&self, _raw_args: &str) -> GrantKey {
        GrantKey::Opaque
    }
    async fn execute(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
        grant: ExecutionGrant,
    ) -> Result<ToolOutput>;

    async fn execute_invocation(
        &self,
        raw_args: &str,
        ctx: &ExecutionContext,
        grant: ExecutionGrant,
        _invocation: &ToolInvocation,
    ) -> Result<ToolOutput> {
        self.execute(raw_args, ctx, grant).await
    }
}

pub type ToolRegistry = Registry<dyn Tool>;

impl ToolRegistry {
    pub fn schemas(&self) -> Vec<serde_json::Value> {
        self.schemas_matching(&ToolFilter::All)
    }

    /// Return schemas for tools `filter` admits.
    pub fn schemas_matching(&self, filter: &ToolFilter) -> Vec<serde_json::Value> {
        FilteredToolView::new(self, filter).schemas()
    }

    /// Names exposed by the same registry filter used to build provider
    /// schemas. Keeping this derived from the registry, rather than the
    /// configured filter strings, prevents stale claims after a switch.
    pub fn exposed_tool_names(&self, filter: &ToolFilter) -> Vec<String> {
        FilteredToolView::new(self, filter)
            .exposed_names()
            .map(str::to_string)
            .collect()
    }

    /// Executes a single tool call, returning the tool's output on success or
    /// a `ToolError` on failure (unknown tool or tool execution error). The
    /// caller (spawn_tool_task) maps `Err` to `AgentInput::ToolFailed`.
    pub async fn execute_call(
        &self,
        call: &ToolCall,
        ctx: &ExecutionContext,
        grant: ExecutionGrant,
    ) -> std::result::Result<ToolOutput, ToolError> {
        self.execute_invocation(call, ctx, grant, ToolInvocation::default())
            .await
    }

    /// Executes one persisted call with its immutable transcript occurrence
    /// and accepted-operation identity.
    pub async fn execute_call_at(
        &self,
        call: &ToolCall,
        occurrence: crate::history::ToolCallOccurrence,
        operation_id: Option<crate::identity::OperationId>,
        ctx: &ExecutionContext,
        grant: ExecutionGrant,
    ) -> std::result::Result<ToolOutput, ToolError> {
        self.execute_invocation(
            call,
            ctx,
            grant,
            ToolInvocation {
                occurrence: Some(occurrence),
                operation_id,
                offered: None,
            },
        )
        .await
    }

    /// Executes a call carrying metadata prepared by the runtime.
    pub async fn execute_invocation(
        &self,
        call: &ToolCall,
        ctx: &ExecutionContext,
        grant: ExecutionGrant,
        invocation: ToolInvocation,
    ) -> std::result::Result<ToolOutput, ToolError> {
        match self.get(&call.name) {
            Some(tool) => {
                let args = executable_args(call)?;
                // Built again, because the filesystem may have changed since
                // the user was asked.
                let required = self.look_up_requirement(call, ctx).await?;
                let grant = grant.authorize(required, ctx.read_scopes())?;
                tool.execute_invocation(args, ctx, grant, &invocation).await
            }
            None => Err(ToolError::UnknownTool(call.name.clone())),
        }
    }

    pub fn execution_requirement(
        &self,
        call: &ToolCall,
        ctx: &ExecutionContext,
    ) -> std::result::Result<ExecutionRequirement, ToolError> {
        match self.get(&call.name) {
            Some(tool) => tool.execution_requirement(executable_args(call)?, ctx),
            None => Err(ToolError::UnknownTool(call.name.clone())),
        }
    }

    /// [`Self::execution_requirement`], on a thread of its own if it may look
    /// up paths, so that one on a dead mount holds up this call only. Dropping
    /// the future abandons the lookup at once.
    pub(crate) async fn look_up_requirement(
        &self,
        call: &ToolCall,
        ctx: &ExecutionContext,
    ) -> std::result::Result<ExecutionRequirement, ToolError> {
        match ctx.external_access() {
            // No tool looks up a path to say what it needs here.
            ExternalAccessMode::RejectOutsideConfiguredRoots => {
                self.execution_requirement(call, ctx)
            }
            ExternalAccessMode::ScopedApprovalInteractive => {
                let Some(tool) = self.get(&call.name) else {
                    return Err(ToolError::UnknownTool(call.name.clone()));
                };
                let args = executable_args(call)?.to_string();
                let context = ctx.same_context();
                ctx.lookups()
                    .run(move || tool.execution_requirement(&args, &context))
                    .await
                    .map_err(anyhow::Error::from)?
            }
        }
    }

    /// The grant key for `call`, or [`GrantKey::Opaque`] for a tool this
    /// registry does not hold.
    ///
    /// An unknown tool is `Opaque` rather than an error because this is only
    /// ever consulted for a call whose requirement already resolved, and a key
    /// that matches nothing is the same answer an error would have to be
    /// turned into here.
    pub fn grant_key(&self, call: &ToolCall) -> GrantKey {
        match (self.get(&call.name), &call.args) {
            (Some(tool), ToolCallArgs::Object(args)) => tool.grant_key(args),
            // A call that cannot run has nothing to approve, so it has no key.
            (Some(_), ToolCallArgs::Malformed(_)) | (None, _) => GrantKey::Opaque,
        }
    }
}

/// The argument text a tool may be handed, or the error the model reads back.
///
/// The single gate between a classified call and tool code: a truncated
/// argument string must not reach `execution_requirement` or `execute`, where
/// a tool with lenient parsing could act on a prefix of what the model meant.
fn executable_args(call: &ToolCall) -> std::result::Result<&str, ToolError> {
    match &call.args {
        ToolCallArgs::Object(args) => Ok(args),
        ToolCallArgs::Malformed(raw) => Err(ToolError::InvalidArguments(format!(
            "the arguments arrived truncated or malformed ({} bytes, not a complete JSON \
             object), so the call was not run. Re-issue the call with complete arguments; \
             if it carries a large file, split the content across smaller calls.",
            raw.len()
        ))),
    }
}

/// Build the complete registry of tools compiled into Pluto.
///
/// Agent-level filters decide which of these tools an agent may use. Keeping
/// registration independent of configuration ensures built-in agent behavior
/// cannot be weakened by a local config file.
pub fn build_registry() -> ToolRegistry {
    build_base_registry()
}

/// Build the tool registry with optional configured network-backed tools.
///
/// The plain [`build_registry`] path remains deterministic and offline for
/// library callers and tests. Runtime construction supplies the parsed config;
/// its default enables keyless metasearch, while `enabled = false` omits it.
pub fn build_registry_with_web_search(
    config: Option<&crate::config::WebSearchConfig>,
    credentials: &crate::credentials::Credentials,
    client: reqwest::Client,
) -> std::result::Result<ToolRegistry, ToolConfigError> {
    let mut reg = build_base_registry();
    if let Some(config) = config
        && let Some((backend, default_max_results)) =
            web_search::configured_backend(config, credentials, client)?
    {
        reg.add(Arc::new(web_search::WebSearchTool::new(
            backend,
            default_max_results,
        )?));
    }
    Ok(reg)
}

fn build_base_registry() -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    let tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(fs::ReadFileTool),
        Arc::new(fs::ListDirectoryTool),
        Arc::new(fs::WriteFileTool),
        Arc::new(fs::EditFileTool),
        Arc::new(search::SearchFilesTool),
        Arc::new(bash::BashTool),
        Arc::new(background::BashOutputTool),
        Arc::new(background::BashKillTool),
        Arc::new(plan::UpdatePlanTool),
    ];

    for tool in tools {
        reg.add(tool);
    }

    reg
}

#[cfg(test)]
mod tests {
    use super::external::PathAccess;
    use super::*;

    /// `schema_json` is the only place a tool's argument schema is serialized.
    /// If its fallback ever fired, every tool would advertise an empty object
    /// schema and the model would lose its argument descriptions, so assert the
    /// derived content survives for every registered tool.
    #[test]
    fn every_tool_schema_carries_its_derived_properties() {
        let registry = build_registry();
        for schema in registry.schemas() {
            let name = schema["function"]["name"].as_str().unwrap();
            let parameters = &schema["function"]["parameters"];
            let properties = parameters["properties"]
                .as_object()
                .unwrap_or_else(|| panic!("{name} advertises no properties: {parameters}"));
            assert!(
                !properties.is_empty(),
                "{name} advertises an empty property set"
            );
        }
    }

    #[test]
    fn a_failed_tool_call_can_carry_an_artifact_for_history_trim() {
        let error = ToolError::from(tool_error_with_artifact(
            "the edit needs a read",
            "/workspace/file.txt",
        ));

        assert_eq!(
            error.to_string(),
            "tool execution failed: the edit needs a read"
        );
        assert_eq!(error.artifact_path(), Some("/workspace/file.txt"));
    }

    #[test]
    fn registry_exposes_edit_file_and_has_no_list_dir_compatibility_alias() {
        let registry = build_registry();
        let names: Vec<_> = registry
            .schemas()
            .into_iter()
            .map(|schema| schema["function"]["name"].as_str().unwrap().to_owned())
            .collect();
        assert!(names.iter().any(|name| name == "edit_file"));
        assert!(names.iter().any(|name| name == "list_directory"));
        // `list_dir` stays unknown rather than quietly aliasing to
        // `list_directory`.
        assert!(!names.iter().any(|name| name == "list_dir"));
    }

    /// Every tool that can demand host approval must describe its calls, or a
    /// grant for it can never be reused and the approval prompt becomes noise
    /// no "approve for this session" can quiet. `bash` is the only such tool
    /// today; this fails when the next one arrives without a key.
    #[test]
    fn every_approval_requiring_tool_produces_a_grant_key() {
        let registry = build_registry();
        let workspace = tempfile::tempdir().unwrap();
        let ctx = ExecutionContext::with_test_policy(workspace.path().to_path_buf());

        for (_, tool) in registry.items() {
            let probe = match tool.name() {
                "bash" => r#"{"command":"cargo test"}"#,
                _ => continue,
            };
            assert!(
                tool.execution_requirement(probe, &ctx)
                    .unwrap()
                    .approval_reason()
                    .is_some(),
                "{} was expected to require approval for {probe}",
                tool.name()
            );
            assert_ne!(
                tool.grant_key(probe),
                GrantKey::Opaque,
                "{} requires approval but cannot describe the call",
                tool.name()
            );
        }
    }

    /// The trait default is deliberately unusable, so a tool author who adds
    /// host approval and forgets the key gets repeated prompts rather than a
    /// grant that silently covers more than they intended.
    #[test]
    fn a_tool_that_does_not_opt_in_has_an_unusable_key() {
        let registry = build_registry();
        let call = ToolCall {
            id: "1".into(),
            name: "read_file".to_string(),
            args: r#"{"path":"a.txt"}"#.into(),
        };
        assert_eq!(registry.grant_key(&call), GrantKey::Opaque);
    }

    /// Drives the registry rather than the tool, so the lookup actually hands
    /// the call's own arguments to the tool that answers. Asserting only the
    /// `Opaque` cases above passes even when the registry forwards nothing.
    #[test]
    fn the_registry_keys_a_call_from_that_call_s_arguments() {
        let registry = build_registry();
        let call = |command: &str| ToolCall {
            id: "1".into(),
            name: "bash".to_string(),
            args: format!(r#"{{"command":"{command}"}}"#).into(),
        };

        assert_eq!(
            registry.grant_key(&call("cargo test")),
            GrantKey::Argv(vec!["cargo".to_string(), "test".to_string()])
        );
        assert_eq!(
            registry.grant_key(&call("npm run build")),
            GrantKey::Argv(vec![
                "npm".to_string(),
                "run".to_string(),
                "build".to_string()
            ])
        );
    }

    #[test]
    fn an_unknown_tool_has_an_unusable_key() {
        let registry = build_registry();
        let call = ToolCall {
            id: "1".into(),
            name: "no_such_tool".to_string(),
            args: "{}".into(),
        };
        assert_eq!(registry.grant_key(&call), GrantKey::Opaque);
    }

    #[test]
    fn schema_filter_hides_tools_an_agent_cannot_use() {
        let registry = build_registry();
        let filter = ToolFilter::subset(["read_file", "list_directory", "search_files"]).unwrap();
        let schemas = registry.schemas_matching(&filter);
        let names = schemas
            .iter()
            .map(|schema| schema["function"]["name"].as_str().unwrap())
            .collect::<Vec<_>>();

        assert_eq!(names, vec!["list_directory", "read_file", "search_files"]);
        assert_eq!(
            registry.exposed_tool_names(&filter),
            vec!["list_directory", "read_file", "search_files"]
        );
        assert!(registry.exposed_tool_names(&ToolFilter::None).is_empty());
    }

    #[test]
    fn configured_web_search_appears_when_enabled_and_hides_when_disabled() {
        let config = crate::config::WebSearchConfig {
            enabled: true,
            provider: "tavily".to_string(),
            fallback_providers: Vec::new(),
            api_key_env: Some("PLUTO_TEST_TAVILY_KEY".to_string()),
            base_url: Some("https://example.test".to_string()),
            timeout_secs: 30,
            default_max_results: 5,
        };
        let mut credentials = crate::credentials::Credentials::default();
        credentials.set("tavily", "test-key");
        let registry =
            build_registry_with_web_search(Some(&config), &credentials, reqwest::Client::new())
                .unwrap();
        let names: Vec<_> = registry
            .schemas_matching(&ToolFilter::subset(["web_search"]).unwrap())
            .into_iter()
            .map(|schema| schema["function"]["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(names, vec!["web_search"]);

        let disabled = crate::config::WebSearchConfig {
            enabled: false,
            ..config
        };
        let registry =
            build_registry_with_web_search(Some(&disabled), &credentials, reqwest::Client::new())
                .unwrap();
        assert!(
            !registry
                .schemas()
                .iter()
                .any(|schema| schema["function"]["name"] == "web_search")
        );
    }

    #[test]
    fn configured_web_search_rejects_unknown_provider() {
        let config = crate::config::WebSearchConfig {
            enabled: true,
            provider: "unknown".to_string(),
            fallback_providers: Vec::new(),
            api_key_env: Some("PLUTO_TEST_TAVILY_KEY".to_string()),
            base_url: Some("https://example.test".to_string()),
            timeout_secs: 30,
            default_max_results: 5,
        };
        let mut credentials = crate::credentials::Credentials::default();
        credentials.set("unknown", "test-key");
        let error =
            build_registry_with_web_search(Some(&config), &credentials, reqwest::Client::new())
                .err()
                .unwrap();
        assert!(error.to_string().contains("unknown"));
    }

    #[test]
    fn configured_web_search_supports_keyless_duckduckgo() {
        let config = crate::config::WebSearchConfig {
            enabled: true,
            provider: "duckduckgo".to_string(),
            fallback_providers: Vec::new(),
            api_key_env: None,
            base_url: Some("https://example.test".to_string()),
            timeout_secs: 30,
            default_max_results: 5,
        };
        let registry = build_registry_with_web_search(
            Some(&config),
            &crate::credentials::Credentials::default(),
            reqwest::Client::new(),
        )
        .unwrap();

        assert!(
            registry
                .schemas()
                .iter()
                .any(|schema| schema["function"]["name"] == "web_search")
        );
    }

    #[test]
    fn configured_web_search_supports_keyless_metasearch_without_credentials() {
        let config = crate::config::WebSearchConfig {
            enabled: true,
            provider: "metasearch".to_string(),
            fallback_providers: Vec::new(),
            api_key_env: None,
            base_url: None,
            timeout_secs: 30,
            default_max_results: 5,
        };
        let registry = build_registry_with_web_search(
            Some(&config),
            &crate::credentials::Credentials::default(),
            reqwest::Client::new(),
        )
        .unwrap();

        assert!(
            registry
                .schemas()
                .iter()
                .any(|schema| schema["function"]["name"] == "web_search")
        );
    }

    #[test]
    fn engine_defaults_register_keyless_web_search() {
        let config = crate::config::EngineConfig::default();
        let registry = build_registry_with_web_search(
            config.tools.web_search.as_ref(),
            &crate::credentials::Credentials::default(),
            reqwest::Client::new(),
        )
        .unwrap();

        assert!(
            registry
                .schemas()
                .iter()
                .any(|schema| schema["function"]["name"] == "web_search")
        );
    }

    #[tokio::test]
    async fn web_search_requires_approval_before_network_execution() {
        let config = crate::config::EngineConfig::default();
        let registry = build_registry_with_web_search(
            config.tools.web_search.as_ref(),
            &crate::credentials::Credentials::default(),
            reqwest::Client::new(),
        )
        .unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let context = ExecutionContext::with_test_policy(workspace.path().to_path_buf());
        let call = crate::providers::ToolCall {
            id: "search-1".into(),
            name: "web_search".to_string(),
            args: r#"{"query":"rust"}"#.into(),
        };

        assert_eq!(
            registry.execution_requirement(&call, &context).unwrap(),
            ExecutionRequirement::HostApproval(HostApprovalReason::ExternalNetworkRequest)
        );
        let error = registry
            .execute_call(&call, &context, ExecutionGrant::sandboxed())
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::HostApprovalRequired));
    }

    #[test]
    fn configured_web_search_skips_a_missing_primary_credential() {
        let config = crate::config::WebSearchConfig {
            enabled: true,
            provider: "tavily".to_string(),
            fallback_providers: vec!["duckduckgo".to_string()],
            api_key_env: Some("PLUTO_TEST_MISSING_SEARCH_KEY".to_string()),
            base_url: Some("https://example.test".to_string()),
            timeout_secs: 30,
            default_max_results: 5,
        };

        let registry = build_registry_with_web_search(
            Some(&config),
            &crate::credentials::Credentials::default(),
            reqwest::Client::new(),
        )
        .unwrap();

        assert!(
            registry
                .schemas()
                .iter()
                .any(|schema| schema["function"]["name"] == "web_search")
        );
    }

    #[test]
    fn web_search_credential_environment_follows_provider_defaults() {
        let brave = crate::config::WebSearchConfig {
            enabled: true,
            provider: "brave".to_string(),
            fallback_providers: Vec::new(),
            api_key_env: None,
            base_url: None,
            timeout_secs: 30,
            default_max_results: 5,
        };
        assert_eq!(
            web_search::credential_environment(&brave).as_deref(),
            Some("BRAVE_SEARCH_API_KEY")
        );

        let duckduckgo = crate::config::WebSearchConfig {
            provider: "duckduckgo".to_string(),
            ..brave.clone()
        };
        assert_eq!(web_search::credential_environment(&duckduckgo), None);

        let custom = crate::config::WebSearchConfig {
            provider: "brave".to_string(),
            api_key_env: Some("MY_BRAVE_KEY".to_string()),
            fallback_providers: vec!["tavily".to_string()],
            ..brave
        };
        assert_eq!(
            web_search::credential_environment(&custom).as_deref(),
            Some("MY_BRAVE_KEY")
        );
        assert_eq!(
            web_search::credential_environments(&custom),
            vec!["MY_BRAVE_KEY", "TAVILY_API_KEY"]
        );
    }

    #[test]
    fn grant_resolution_keeps_pending_approval_state_backward_compatible() {
        let needs_ask = GrantResolution::NeedsAsk(ApprovalReason::ExplicitHostRequest);
        assert_eq!(
            serde_json::to_value(needs_ask).unwrap(),
            serde_json::json!("explicit_host_request")
        );
        assert_eq!(
            serde_json::from_value::<GrantResolution>(serde_json::json!("explicit_host_request"))
                .unwrap(),
            needs_ask
        );
    }

    #[test]
    fn auto_approved_grants_are_tagged_in_persisted_state() {
        let resolution = GrantResolution::AutoApproved(ApprovalReason::SandboxUnavailable);
        let encoded = serde_json::to_value(resolution).unwrap();
        assert_eq!(
            encoded,
            serde_json::json!({
                "resolution": "auto_approved",
                "reason": "sandbox_unavailable"
            })
        );
        assert_eq!(
            serde_json::from_value::<GrantResolution>(encoded).unwrap(),
            resolution
        );
    }

    #[tokio::test]
    async fn registry_rejects_host_bash_without_an_approval_grant() {
        let workspace = tempfile::tempdir().unwrap();
        let context = ExecutionContext::with_test_policy(workspace.path().to_path_buf());
        let call = ToolCall {
            id: "host-1".into(),
            name: "bash".to_string(),
            args: r#"{"command":"printf should-not-run","execution":"host"}"#.into(),
        };
        let error = build_registry()
            .execute_call(&call, &context, ExecutionGrant::sandboxed())
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::HostApprovalRequired));
    }

    /// One of each kind of requirement, and for external files one that
    /// differs from the first in each thing a request records.
    fn distinct_requirements() -> Vec<ExecutionRequirement> {
        let file = |name: &str| CanonicalTarget::Existing(format!("/outside/{name}").into());
        let first = || (PathArgument::InFiles(0), "a", file("a"));
        let second = || (PathArgument::InFiles(1), "b", file("b"));
        let external = |access, targets| {
            ExecutionRequirement::ExternalFilesystem(ExternalFilesystemRequest::for_test(
                access, targets, None,
            ))
        };
        let read = |targets| external(PathAccess::ReadFile, targets);
        vec![
            ExecutionRequirement::Sandboxed,
            ExecutionRequirement::HostApproval(HostApprovalReason::ExplicitHostRequest),
            ExecutionRequirement::HostApproval(HostApprovalReason::SandboxUnavailable),
            ExecutionRequirement::HostApproval(HostApprovalReason::ExternalNetworkRequest),
            ExecutionRequirement::HostApproval(HostApprovalReason::McpToolCall),
            read(vec![first(), second()]),
            external(PathAccess::ReadTree, vec![first(), second()]),
            external(PathAccess::Edit, vec![first(), second()]),
            external(PathAccess::PreviewEdit, vec![first(), second()]),
            external(PathAccess::Append, vec![first(), second()]),
            external(PathAccess::Overwrite, vec![first(), second()]),
            read(vec![second(), first()]),
            read(vec![first()]),
            read(vec![first(), second(), second()]),
            read(vec![(PathArgument::InFiles(2), "a", file("a")), second()]),
            read(vec![
                (PathArgument::InFiles(0), "other/a", file("a")),
                second(),
            ]),
            read(vec![(PathArgument::InFiles(0), "a", file("c")), second()]),
            read(vec![
                (
                    PathArgument::InFiles(0),
                    "a",
                    CanonicalTarget::New {
                        parent: "/outside".into(),
                        file_name: "a".into(),
                    },
                ),
                second(),
            ]),
        ]
    }

    #[derive(Debug)]
    struct Guarded {
        /// An index into [`distinct_requirements`].
        required: usize,
        executions: std::sync::atomic::AtomicUsize,
    }

    impl Named for Guarded {
        fn name(&self) -> &'static str {
            "guarded"
        }
    }

    #[async_trait]
    impl Tool for Guarded {
        fn description(&self) -> &'static str {
            "has one fixed requirement"
        }
        fn schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        fn execution_requirement(
            &self,
            _raw_args: &str,
            _ctx: &ExecutionContext,
        ) -> Result<ExecutionRequirement> {
            Ok(distinct_requirements().swap_remove(self.required))
        }
        async fn execute(
            &self,
            _raw_args: &str,
            _ctx: &ExecutionContext,
            _grant: ExecutionGrant,
        ) -> Result<ToolOutput> {
            self.executions
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ToolOutput::from("ran".to_string()))
        }
    }

    #[tokio::test]
    async fn a_grant_runs_only_a_call_that_needs_exactly_what_it_grants() {
        let grant_for = |requirement| match requirement {
            ExecutionRequirement::Sandboxed => ExecutionGrant::sandboxed(),
            ExecutionRequirement::HostApproval(reason) => ExecutionGrant::host_approved(reason),
            ExecutionRequirement::ExternalFilesystem(request) => {
                ExecutionGrant::external_filesystem(request)
            }
        };
        let workspace = tempfile::tempdir().unwrap();
        let context = ExecutionContext::with_test_policy(workspace.path().to_path_buf());
        let call = call_with("guarded", "{}");

        for (required, requirement) in distinct_requirements().into_iter().enumerate() {
            let tool = Arc::new(Guarded {
                required,
                executions: Default::default(),
            });
            let mut registry = ToolRegistry::new();
            registry.add(tool.clone());
            let run = |grant| registry.execute_call(&call, &context, grant);

            for (granted, for_grant) in distinct_requirements().into_iter().enumerate() {
                let case = format!("{for_grant:?} granted, {requirement:?} needed");
                let result = run(grant_for(for_grant)).await;
                if granted == required {
                    assert_eq!(result.unwrap().content, "ran", "{case}");
                    continue;
                }
                let error = result.expect_err(&case);
                let expected = match &requirement {
                    ExecutionRequirement::HostApproval(_) if granted == 0 => {
                        "host_approval_required"
                    }
                    ExecutionRequirement::ExternalFilesystem(_) if granted == 0 => {
                        "external_approval_required"
                    }
                    ExecutionRequirement::Sandboxed
                    | ExecutionRequirement::HostApproval(_)
                    | ExecutionRequirement::ExternalFilesystem(_) => "approval_mismatch",
                };
                assert_eq!(error.kind(), expected, "{case}");
            }
            for (grant, expected) in [
                (ExecutionGrant::host_denied(), "host_approval_denied"),
                (
                    ExecutionGrant::answer_rejected(),
                    "approval_answer_rejected",
                ),
            ] {
                let error = run(grant).await.unwrap_err();
                assert_eq!(error.kind(), expected, "{requirement:?}");
            }
            assert_eq!(counted(&tool.executions), 1, "{requirement:?}");
        }
    }

    #[test]
    fn host_approval_covers_every_reason_except_external_files() {
        for reason in ALL_APPROVAL_REASONS.iter().copied() {
            match HostApprovalReason::try_from(reason) {
                Ok(host) => {
                    assert_eq!(ApprovalReason::from(host), reason);
                    assert!(!reason.requires_explicit_answer(), "{reason:?}");
                }
                Err(_) => assert!(reason.requires_explicit_answer(), "{reason:?}"),
            }
        }
    }

    /// Counts every way a call can reach tool code, so "never executes" is an
    /// observation rather than an inference from an error being returned.
    #[derive(Debug, Default)]
    struct Tripwire {
        requirement_probes: std::sync::atomic::AtomicUsize,
        key_probes: std::sync::atomic::AtomicUsize,
        executions: std::sync::atomic::AtomicUsize,
    }

    impl Named for Tripwire {
        fn name(&self) -> &'static str {
            "tripwire"
        }
    }

    #[async_trait]
    impl Tool for Tripwire {
        fn description(&self) -> &'static str {
            "records whether it was reached"
        }
        fn schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        fn execution_requirement(
            &self,
            _raw_args: &str,
            _ctx: &ExecutionContext,
        ) -> Result<ExecutionRequirement> {
            self.requirement_probes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ExecutionRequirement::Sandboxed)
        }
        fn grant_key(&self, _raw_args: &str) -> GrantKey {
            self.key_probes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            GrantKey::Opaque
        }
        async fn execute(
            &self,
            _raw_args: &str,
            _ctx: &ExecutionContext,
            _grant: ExecutionGrant,
        ) -> Result<ToolOutput> {
            self.executions
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ToolOutput::from("ran".to_string()))
        }
    }

    fn counted(counter: &std::sync::atomic::AtomicUsize) -> usize {
        counter.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn call_with(name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: "c1".into(),
            name: name.to_string(),
            args: args.into(),
        }
    }

    #[tokio::test]
    async fn a_malformed_call_is_refused_before_any_tool_code_runs() {
        let tripwire = Arc::new(Tripwire::default());
        let mut registry = ToolRegistry::new();
        registry.add(tripwire.clone());
        let workspace = tempfile::tempdir().unwrap();
        let context = ExecutionContext::with_test_policy(workspace.path().to_path_buf());
        let truncated = crate::providers::test_fixtures::truncated_write_file_args();
        let malformed = call_with("tripwire", &truncated);

        let error = registry
            .execute_call(&malformed, &context, ExecutionGrant::sandboxed())
            .await
            .unwrap_err();
        let classified = registry.execution_requirement(&malformed, &context);
        let key = registry.grant_key(&malformed);

        assert!(matches!(error, ToolError::InvalidArguments(_)), "{error:?}");
        assert!(matches!(classified, Err(ToolError::InvalidArguments(_))));
        assert_eq!(key, GrantKey::Opaque);
        assert_eq!(counted(&tripwire.requirement_probes), 0);
        assert_eq!(counted(&tripwire.key_probes), 0);
        assert_eq!(counted(&tripwire.executions), 0);

        // Control: the same tool, reached through the same registry, runs when
        // the arguments are whole — so the zeros above are the gate's doing.
        let whole = call_with("tripwire", r#"{"anything":true}"#);
        registry
            .execute_call(&whole, &context, ExecutionGrant::sandboxed())
            .await
            .unwrap();
        assert_eq!(counted(&tripwire.executions), 1);
    }

    /// The text becomes the tool result the model reads, so it has to say what
    /// went wrong and what to do, without echoing the payload.
    #[tokio::test]
    async fn the_error_for_a_malformed_call_tells_the_model_to_reissue_it() {
        let workspace = tempfile::tempdir().unwrap();
        let context = ExecutionContext::with_test_policy(workspace.path().to_path_buf());
        let truncated = crate::providers::test_fixtures::truncated_write_file_args();

        let error = build_registry()
            .execute_call(
                &call_with("write_file", &truncated),
                &context,
                ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap_err();

        let message = error.to_string();
        assert!(message.contains("truncated or malformed"), "{message}");
        assert!(message.contains("1766 bytes"), "{message}");
        assert!(message.contains("was not run"), "{message}");
        assert!(message.contains("Re-issue"), "{message}");
        assert!(
            !message.contains("Collider"),
            "the model's own payload must not be echoed back: {message}"
        );
    }

    /// Drives the real `write_file` and checks the disk. `write_file` rejects a
    /// fragment on its own, so this does not isolate the registry gate (the
    /// tripwire test does); it covers a tool that later parses leniently.
    #[tokio::test]
    async fn a_truncated_write_file_call_writes_nothing() {
        let workspace = tempfile::tempdir().unwrap();
        let context = ExecutionContext::with_test_policy(workspace.path().to_path_buf());
        let target = workspace.path().join("partial.ts");
        let truncated = format!(
            r#"{{"absolute_path": {}, "content": "export const a = 1; // In prac"#,
            serde_json::to_string(&target).unwrap()
        );
        let registry = build_registry();

        let refused = registry
            .execute_call(
                &call_with("write_file", &truncated),
                &context,
                ExecutionGrant::sandboxed(),
            )
            .await;
        assert!(matches!(refused, Err(ToolError::InvalidArguments(_))));
        assert!(!target.exists(), "a truncated call must not touch the disk");

        // Control: whole arguments to the same tool and path do write.
        let whole = format!(
            r#"{{"absolute_path": {}, "content": "export const a = 1;"}}"#,
            serde_json::to_string(&target).unwrap()
        );
        registry
            .execute_call(
                &call_with("write_file", &whole),
                &context,
                ExecutionGrant::sandboxed(),
            )
            .await
            .unwrap();
        assert!(target.exists());
    }

    /// `""` is what providers send for a tool with no arguments. Before
    /// classification it reached `list_directory` as `EOF while parsing`.
    #[tokio::test]
    async fn a_no_argument_call_sent_as_an_empty_string_runs() {
        let workspace = tempfile::tempdir().unwrap();
        let context = ExecutionContext::with_test_policy(workspace.path().to_path_buf());

        let output = build_registry()
            .execute_call(
                &call_with("list_directory", ""),
                &context,
                ExecutionGrant::sandboxed(),
            )
            .await;

        assert!(output.is_ok(), "{output:?}");
    }
}
