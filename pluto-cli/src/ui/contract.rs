//! UI framework contracts: the event boundary, application effects, and the
//! `Reducer` shape.
//!
//! The controller owns the boundary. It translates raw terminal/engine events
//! and driver bridge messages into `UiEvent`, feeds the `Reducer`,
//! then executes the `UiEffect`s the reducer returns. The UI model never names
//! a terminal or engine type directly.

use std::fmt;
use std::time::Duration;

use pluto_engine::agent::AgentEvent;

pub use pluto_tui::contract::{Key, Reducer};

use crate::ui::permissions_picker::GrantChoice;
use crate::ui::screen::statusline::UiLayout;
use crate::ui::session_picker::SessionChoice;

/// Below this width, the phased live block keeps only its glyph/clock identity
/// and the status line omits its phase word. Keeping the threshold here makes
/// transcript and status degradation one presentation policy rather than two
/// independently drifting guesses.
pub(crate) const LLM_LIVE_COMPACT_WIDTH: u16 = 40;

/// The exact source slice of a finalized built-in plan response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanArtifact {
    markdown: String,
}

impl PlanArtifact {
    pub fn new(markdown: impl Into<String>) -> Option<Self> {
        let markdown = markdown.into();
        (!markdown.trim().is_empty()).then_some(Self { markdown })
    }

    pub fn markdown(&self) -> &str {
        &self.markdown
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanHandoffChoice {
    ImplementHere,
    ImplementInNewSession,
    ModifyPlan,
}

/// A typed request to rebuild the interactive runtime. Resume keeps its old
/// durable history; Fresh deliberately carries only the new session's first
/// prompt and agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionLaunch {
    Resume {
        session_id: String,
    },
    Fresh {
        session_id: String,
        agent: String,
        initial_prompt: PlanArtifact,
    },
}

impl SessionLaunch {
    pub fn fresh(agent: impl Into<String>, initial_prompt: PlanArtifact) -> Self {
        Self::Fresh {
            session_id: uuid::Uuid::new_v4().to_string(),
            agent: agent.into(),
            initial_prompt,
        }
    }
}

/// Names the current child transcript generation. A newer load request or
/// reduced child presentation event advances it, so stale completions are
/// discarded rather than installed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TranscriptRequestId(u64);

impl TranscriptRequestId {
    pub(crate) fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}

/// Identifies one action submitted from the subagent list. Monotonic across
/// overlay openings so a delayed result cannot update a newer request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SubagentActionRequestId(u64);

impl SubagentActionRequestId {
    pub(crate) fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }

    #[cfg(test)]
    pub(crate) fn from_raw(value: u64) -> Self {
        Self(value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentActionKind {
    Message,
    Cancel,
    FollowUp,
}

#[derive(Clone, PartialEq, Eq)]
pub enum SubagentAction {
    Message(String),
    Cancel,
    FollowUp(String),
}

impl fmt::Debug for SubagentAction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Message(text) => formatter
                .debug_tuple("Message")
                .field(&format_args!("{} chars", text.chars().count()))
                .finish(),
            Self::Cancel => formatter.write_str("Cancel"),
            Self::FollowUp(text) => formatter
                .debug_tuple("FollowUp")
                .field(&format_args!("{} chars", text.chars().count()))
                .finish(),
        }
    }
}

impl SubagentAction {
    pub(crate) fn kind(&self) -> SubagentActionKind {
        match self {
            Self::Message(_) => SubagentActionKind::Message,
            Self::Cancel => SubagentActionKind::Cancel,
            Self::FollowUp(_) => SubagentActionKind::FollowUp,
        }
    }
}

/// A UI-directed command from the bridge (the driver / mock engine).
#[derive(Debug, Clone, PartialEq)]
pub enum UiCommand {
    /// Submit a prompt. `dispatch` records whether the driver already sent the
    /// prompt to the agent runner (mock engines pre-submit, then forward the
    /// command) or whether the UI's effect executor owns submission. The
    /// executor always acts through the `AgentRunner`, never a store.
    Prompt {
        text: String,
        dispatch: PromptDispatch,
    },
    Cancel,
    Quit,
    /// Sent by the effect executor once the flow finishes.
    ProviderSetupFinished(Result<String, String>),
    /// The runtime reported the stored sessions that should populate the
    /// `/resume` picker. Routed as a command rather than mutating the screen
    /// from the effect executor, for the same reason `ProviderSetupFinished`
    /// is: effects take `&Screen` and may not write to the model.
    ResumePicker(Vec<SessionChoice>),
    /// The runtime reported this workspace's persisted grants, to populate the
    /// `/permissions` picker. Same handoff as `ResumePicker`.
    PermissionsPicker(Vec<GrantChoice>),
    /// Runtime snapshot of background jobs, tagged with the session it came from.
    BackgroundJobsSnapshot {
        session_id: String,
        snapshot: pluto_engine::tools::BackgroundUiSnapshot,
        open: bool,
    },
    /// A grant was revoked in the store; the overlay may now drop its row.
    /// Carries the id so a selection that moved while the delete was in flight
    /// cannot remove the wrong one.
    GrantRevoked(String),
    /// The runtime rendered this session's cumulative workspace changes (or an
    /// ask for a single path came back with no diffable history). Cemented as
    /// mutation blocks per changed path, or a muted notice when there is
    /// nothing to show.
    DiffScanned(Vec<pluto_engine::tools::DiffOutcome>),
    /// The exact child transcript requested by Ctrl+o. Loaded through the
    /// opaque runtime handle rather than through a UI-owned history store.
    SubagentTranscriptLoaded {
        id: pluto_engine::identity::SubagentId,
        request: TranscriptRequestId,
        entries: Result<Vec<pluto_engine::history::IdentifiedHistoryEntry>, String>,
    },
    /// Result of a direct action from the subagent list. The request id lets a
    /// still-open picker reject a result from an older action.
    SubagentActionFinished {
        id: pluto_engine::identity::SubagentId,
        ordinal: u16,
        request: SubagentActionRequestId,
        kind: SubagentActionKind,
        result: Result<(), String>,
    },
    /// The MCP servers of the session, as they are now.
    McpServers {
        servers: Vec<pluto_engine::mcp::McpServerStatus>,
        tool_loading: pluto_engine::mcp::McpToolLoadingDecision,
    },
    /// A background model refresh completed. The event loop validates and
    /// publishes the resulting catalog at its safe turn boundary.
    ModelCatalogRefreshed(pluto_engine::models::RefreshReport),
}

/// Whether the bridge already dispatched a `Prompt` to the agent runner and
/// recorded it. The provenance is explicit and typed (not a controller
/// boolean) so the effect executor can avoid double-submitting when the driver
/// pre-submits — the runner persists an accepted prompt exactly once, whether
/// the actor loop records it or the driver records it via the runner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptDispatch {
    /// The UI owns calling `runner.prompt` (direct user submit). The runner's
    /// actor loop accepts the prompt and records it as the turn begins.
    SubmitToRunner,
    /// The driver already called `runner.prompt` and recorded the prompt; the
    /// effect executor must not submit again. (The mock drivers replace the
    /// actor loop, so the executor still completes the record step through
    /// `AgentRunner::record_prompt`.)
    AlreadySubmitted,
}

/// Pluto-specific payload carried by the framework's generic event boundary.
#[derive(Debug, Clone, PartialEq)]
pub enum PlutoEvent {
    Agent(AgentEvent),
    Command(UiCommand),
}

pub type UiEvent = pluto_tui::contract::UiEvent<PlutoEvent>;

/// A side effect the UI wants the controller (or application) to perform.
/// These are strictly separate from UI dictionary mutations; the reducer
/// returns them, the controller executes them.
#[derive(Debug, Clone, PartialEq)]
pub enum UiEffect {
    /// Submit the composer text as a user prompt. The executor hands it to the
    /// agent runner — never to a store — and `PromptDispatch` decides which of
    /// submission/record the runner is responsible for.
    SubmitPrompt(String),
    SubmitSteer(pluto_engine::agent::SteerRequest),
    CancelAgent,
    ResolveApproval {
        issuing_message_id: pluto_engine::history::MessageId,
        request_id: String,
        decision: pluto_engine::agent::ApprovalDecision,
    },
    /// Resolve every call of one request with an answer of its own.
    ResolveApprovalCalls {
        issuing_message_id: pluto_engine::history::MessageId,
        request_id: String,
        decisions: Vec<(
            pluto_engine::providers::ToolCallId,
            pluto_engine::agent::ApprovalDecision,
        )>,
    },
    /// Resolve the exact displayed tool calls for one child approval request.
    ResolveSubagentApproval {
        id: pluto_engine::identity::SubagentId,
        request_id: pluto_engine::providers::ToolCallId,
        decisions: Vec<(
            pluto_engine::providers::ToolCallId,
            pluto_engine::agent::ApprovalDecision,
        )>,
    },
    /// Report the MCP servers of the session. The answer arrives as
    /// [`UiCommand::McpServers`].
    ShowMcpServers,
    /// Cancel only the visibly selected child or children. The engine keeps
    /// ownership of their actors and terminal persistence.
    CancelSubagents {
        ids: Vec<pluto_engine::identity::SubagentId>,
    },
    /// Load the exact child transcript for the selected attachment row.
    LoadSubagentTranscript {
        id: pluto_engine::identity::SubagentId,
        request: TranscriptRequestId,
    },
    /// Execute a message, interrupt, or idle follow-up selected from the
    /// subagent list. The runtime returns the outcome as a command.
    ExecuteSubagentAction {
        id: pluto_engine::identity::SubagentId,
        ordinal: u16,
        request: SubagentActionRequestId,
        action: SubagentAction,
    },
    /// Apply a bundled theme slug; the application layer resolves it.
    SetTheme {
        slug: String,
    },
    SetLayout(UiLayout),
    /// Request a live model switch. The engine announces acceptance or
    /// rejection asynchronously; the reducer commits the accepted model and
    /// emits `PersistPreferences` only after that acknowledgement.
    RequestModelSwitch {
        id: String,
        reasoning_effort: Option<pluto_engine::config::ReasoningEffort>,
        persist: bool,
    },
    /// Force provider discovery. The refresh service performs the network
    /// work; the reducer only carries the typed scope and reason.
    RefreshModels {
        scope: pluto_engine::models::RefreshScope,
        reason: pluto_engine::models::RefreshReason,
    },
    /// Keep the picker open when a disabled catalog row is activated, while
    /// showing the precise config override needed to make it eligible.
    ModelSelectionRejected {
        id: String,
        reason: String,
    },
    /// Request a live agent switch. Like the model switch, the reducer commits
    /// nothing until the engine acknowledges — and the engine may answer
    /// "queued" rather than "accepted" when a turn is in flight.
    RequestAgentSwitch {
        name: String,
        persist: bool,
    },
    /// Enable automatic host-tool approval for the rest of this run.
    SetAutoApprove(bool),
    SetCompaction(pluto_engine::config::CompactionMode),
    /// `/clear`: the reducer has already dropped the visible transcript from
    /// the model, keeping only the durable session header (the session's id,
    /// model, and tip stay anchored). The executor re-renders the whole screen
    /// from the cleared model through the purge path — the only mechanism that
    /// removes rows already written to terminal scrollback.
    ClearTranscript,
    /// `/resume`: ask the runtime to read the stored sessions and report them
    /// back as a `UiCommand::ResumePicker`, which then opens the picker. The
    /// reducer cannot read the store itself, so opening is split into "ask"
    /// and "populate" across the effect/manage-loop boundary.
    OpenResumePicker,
    /// The `/resume` picker chose a session. The executor requests the
    /// application re-initialize on that session (the same path as
    /// `--resume <id>`); the current session is wound down first.
    ResumeSession {
        id: String,
    },
    /// `/permissions` asked for this workspace's persisted grants. Answered
    /// with a `UiCommand::PermissionsPicker`, split across the effect boundary
    /// for the same reason `OpenResumePicker` is: the reducer cannot read the
    /// store.
    OpenPermissionsPicker,
    /// `/bg`: read a fresh background job snapshot and open the overlay.
    OpenBackgroundJobs,
    /// Poll background jobs, optionally including one job's detail tail.
    RefreshBackgroundJobs {
        detail_task_id: Option<String>,
    },
    /// Request worker-owned termination of a background job and refresh the view.
    StopBackgroundJob {
        task_id: String,
        force: bool,
        detail_task_id: Option<String>,
    },
    /// Revoke one persisted grant. The overlay stays open and drops the row
    /// only once the store confirms, so a failed revocation cannot be mistaken
    /// for a successful one.
    RevokeGrant {
        id: String,
    },
    /// `/diff`: ask the runtime to render this session's workspace changes.
    /// The blocks come back as `UiCommand::DiffScanned`, split across the
    /// effect boundary for the same reason `/resume` is: the reducer never
    /// reads the filesystem or store itself.
    Diff {
        path: Option<String>,
    },
    /// Complete a built-in plan handoff. The screen consumes the choice and
    /// only the resulting switch or launch effect reaches the runtime.
    PlanHandoff {
        choice: PlanHandoffChoice,
        artifact: PlanArtifact,
    },
    LaunchSession(SessionLaunch),
    PersistPreferences,
    /// Add a provider: check the credential, store it in `credentials.toml`,
    /// append a `[providers.*]` section, and sync the catalog.
    ///
    /// The key travels in this effect and nowhere else — never through
    /// `Screen::input`, which is cemented to the transcript and persisted.
    /// `SecretString` keeps it out of the derived `Debug` this enum carries.
    AddProvider {
        name: String,
        api_key: Option<pluto_engine::credentials::SecretString>,
    },
    Quit,
}

/// Output of `reduce`: the effects the controller must perform. The default
/// empty vector means "mutated state only, nothing to do externally".
pub type Effects = Vec<UiEffect>;

/// A rate-limit small: how long to debounce a timer-driven intent.
pub const TICK_INTERVAL: Duration = Duration::from_millis(80);

/// A budget duration in whole units, shared by the terminal-event wording on
/// both sides of the `terminal-blocks` gate.
///
/// It lives beside [`LLM_LIVE_COMPACT_WIDTH`] for the same reason that constant
/// does: the off-path notice and the on-path block must read a limit the same
/// way, and two private copies would drift. Whole units only — a budget is
/// configured in round numbers and read at a glance; "4h" is what the user set,
/// and "4h 0m 0s" just costs them a second.
pub(crate) fn format_whole_seconds(seconds: u64) -> String {
    match (seconds / 3_600, (seconds % 3_600) / 60, seconds % 60) {
        (0, 0, secs) => format!("{secs}s"),
        (0, mins, 0) => format!("{mins}m"),
        (0, mins, secs) => format!("{mins}m {secs}s"),
        (hours, 0, 0) => format!("{hours}h"),
        (hours, mins, _) => format!("{hours}h {mins}m"),
    }
}

/// Format elapsed UI clocks without subsecond precision.
///
/// A clock is easy to scan when it changes once a second; the existing
/// `M:SS` shape also stays compact on the transcript and state band.
pub(crate) fn format_elapsed(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    if seconds >= 60 {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    } else {
        format!("{seconds}s")
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::format_elapsed;

    #[test]
    fn elapsed_clocks_use_whole_seconds_and_keep_minute_shape() {
        assert_eq!(format_elapsed(Duration::from_millis(999)), "0s");
        assert_eq!(format_elapsed(Duration::from_millis(1_999)), "1s");
        assert_eq!(format_elapsed(Duration::from_millis(59_999)), "59s");
        assert_eq!(format_elapsed(Duration::from_secs(60)), "1:00");
        assert_eq!(format_elapsed(Duration::from_secs(61)), "1:01");
    }
}
