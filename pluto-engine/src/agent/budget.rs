//! Per-prompt-turn resource budget.
//!
//! An *prompt turn* is one accepted prompt and everything it causes: every
//! provider model request, every tool batch, and the assistant text in between,
//! up to the point the FSM returns to `Idle`. The budget bounds that unit of
//! work — not the session, and not a single request.
//!
//! This replaces the old `max_turns` fuse, which conflated three different
//! questions ("how many provider calls", "how long", "how much spend") into
//! one integer and answered all of them badly: a run that batched its tool
//! calls well and one that serialized them hit the same limit after wildly
//! different amounts of real work.
//!
//! Exhaustion is deliberately *not* a fault. The prompt turn stops, its partial
//! work is persisted coherently, and the session returns to `Idle` ready for a
//! follow-up prompt — which starts a completely fresh budget.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
// Tokio's clock rather than `std`'s, so the deadline this produces is the same
// clock `tokio::time::sleep_until` waits on in the actor loop.
use tokio::time::Instant;

use crate::providers::TokenUsage;
use crate::providers::{ToolCall, ToolCallId};

/// Synchronous token accounting shared by all actors in an owned operation.
///
/// Each actor charges a completed response before it can request more work.
/// The counter is deliberately separate from per-actor reporting: child usage
/// is folded into the root's final report by the operation authority, while
/// this object only decides whether another request may be sent.
#[derive(Debug, Clone)]
pub(crate) struct SharedTokenCeiling {
    limit: NonZeroU64,
    spent: Arc<AtomicU64>,
    #[cfg(test)]
    charged: Arc<tokio::sync::Notify>,
}

impl SharedTokenCeiling {
    pub(crate) fn new(limit: NonZeroU64) -> Self {
        Self {
            limit,
            spent: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            charged: Arc::default(),
        }
    }

    /// Resolves once the cap is spent. Supports one waiter at a time.
    #[cfg(test)]
    pub(crate) async fn exhausted(&self) {
        while !self.is_exhausted() {
            self.charged.notified().await;
        }
    }

    /// Charge one provider response and return whether the shared cap is now
    /// exhausted. `None` usage is intentionally not charged; the owning
    /// per-turn tracker emits the existing unenforceable-usage warning.
    #[allow(
        deprecated,
        reason = "AtomicU64::try_update is unstable at Pluto's Rust 1.94 minimum"
    )]
    pub(crate) fn charge(&self, usage: Option<&TokenUsage>) -> bool {
        if let Some(usage) = usage {
            let amount = usage.input_tokens.saturating_add(usage.output_tokens);
            if let Err(current) =
                self.spent
                    .fetch_update(Ordering::AcqRel, Ordering::Acquire, |spent| {
                        Some(spent.saturating_add(amount))
                    })
            {
                tracing::error!(current, "shared token counter update unexpectedly declined");
            }
        }
        #[cfg(test)]
        self.charged.notify_one();
        self.is_exhausted()
    }

    pub(crate) fn is_exhausted(&self) -> bool {
        self.spent.load(Ordering::Acquire) >= self.limit.get()
    }

    #[cfg(test)]
    fn spent(&self) -> u64 {
        self.spent.load(Ordering::Acquire)
    }
}

/// Default provider model requests per prompt turn.
///
/// Sized for long autonomous runs rather than for a human watching a single
/// answer appear: the active-time limit is the control that stops a runaway
/// session in practice, and a low model-request cap mostly punishes agents that
/// legitimately need many small steps.
///
/// `unwrap` in a const item is evaluated at compile time — a zero here would
/// fail the build rather than panic a session — so the `NonZero` constants
/// stay inside the no-unwrap rule for production paths.
pub const DEFAULT_MAX_MODEL_REQUESTS: NonZeroUsize = NonZeroUsize::new(800).unwrap();

/// Default active wall-clock seconds per prompt turn (4 hours).
pub const DEFAULT_MAX_ACTIVE_SECS: NonZeroU64 = NonZeroU64::new(14_400).unwrap();

/// Longest acceptable quiet period for one provider request (2 minutes).
///
/// This is deliberately independent of the four-hour prompt-turn budget. A
/// model can legitimately need a long turn with many tool round trips, but an
/// accepted request that emits no provider event for minutes gives the person
/// at the terminal no way to distinguish a slow model from a dead transport.
/// The runner applies this limit before the first event and between every two
/// events, so a healthy stream can run longer than this value.
pub const DEFAULT_MAX_MODEL_SILENCE_SECS: NonZeroU64 = NonZeroU64::new(120).unwrap();

/// Default consecutive model requests allowed without observable progress.
///
/// Sized against what a legitimate run looks like, not against the worst run
/// seen. Novelty is per *call*, so exploration stays free: every `read_file` of
/// a path not yet read this prompt turn counts, as does every distinct `bash`.
/// Reaching twelve consecutive model requests where nothing new succeeded means
/// the run is re-issuing calls it has already made, which is not a shape
/// correct work takes for long.
///
/// Deliberately generous. A false stop in the middle of correct work is a real
/// cost too, and the failure this guards against is measured in hours, so
/// trading a later stop for a safer one is the right side to err on.
pub const DEFAULT_MAX_NO_PROGRESS_MODEL_REQUESTS: NonZeroUsize = NonZeroUsize::new(12).unwrap();

/// Which budget dimension ran out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetKind {
    #[serde(rename = "round_trips")]
    ModelRequests,
    ActiveTime,
    TotalTokens,
    /// Model requests kept arriving without the run doing anything new.
    ///
    /// The other three dimensions bound *spend*. This one bounds *futility*,
    /// and it is the only one that catches a run spending tens of millions of
    /// tokens while exceeding no spend limit and accomplishing nothing. A flat
    /// token ceiling fires identically on a run that is converging perfectly,
    /// which is why it is not a substitute.
    NoProgress,
}

impl BudgetKind {
    /// Stable identifier for persistence and machine-readable event streams.
    /// These strings are a compatibility surface: they are written to the
    /// history database and to headless JSONL, so they must not be renamed
    /// alongside a display-text change.
    pub fn as_str(self) -> &'static str {
        match self {
            // Stable v2 event/persistence spelling. The Rust and configuration
            // APIs use the precise term without invalidating existing streams.
            Self::ModelRequests => "round_trips",
            Self::ActiveTime => "active_time",
            Self::TotalTokens => "total_tokens",
            Self::NoProgress => "no_progress",
        }
    }

    /// Human-readable dimension name for notices.
    pub fn label(self) -> &'static str {
        match self {
            Self::ModelRequests => "model requests",
            Self::ActiveTime => "active time",
            Self::TotalTokens => "reported tokens",
            Self::NoProgress => "model requests without progress",
        }
    }
}

/// What a prompt turn actually consumed when it stopped.
///
/// Reported alongside every exhaustion so the notice can say more than "you hit
/// the limit". `model_requests` against `tool_calls` in particular is the
/// actionable pair: a prompt turn that spent one model request per tool call
/// serialized work that could have been batched, and raising the limit would
/// only buy more of the same.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetUsage {
    #[serde(rename = "round_trips")]
    pub model_requests: usize,
    pub active_millis: u64,
    pub tool_calls: usize,
    pub reported_input_tokens: u64,
    pub reported_output_tokens: u64,
    /// The share of `reported_input_tokens` served from cache.
    ///
    /// Diagnostic, not enforced: `max_total_tokens` deliberately keeps counting
    /// cached input at full weight, because the budget measures how much work
    /// the turn is causing, not what it costs. Splitting them out is what makes
    /// the difference visible — a run at 53.8M input tokens against a 386.8k
    /// context is either a caching failure or an expensive convergence failure,
    /// and one number cannot tell you which.
    pub cached_input_tokens: u64,
    pub cache_write_tokens: u64,
}

impl BudgetUsage {
    /// Tool calls dispatched per provider model request. Zero model requests reads as
    /// zero rather than a division by zero.
    pub fn calls_per_model_request(&self) -> f64 {
        if self.model_requests == 0 {
            0.0
        } else {
            self.tool_calls as f64 / self.model_requests as f64
        }
    }

    /// Total reported tokens, saturating. Providers report these
    /// independently and nothing bounds their sum.
    pub fn reported_total_tokens(&self) -> u64 {
        self.reported_input_tokens
            .saturating_add(self.reported_output_tokens)
    }
}

/// A nonterminal budget-related condition worth telling the user about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetWarning {
    /// Halfway to the no-progress limit. Emitted once per prompt turn, and
    /// deliberately *before* the stop: the whole complaint behind this feature
    /// is that nothing noticed, and a notice that arrives only with the
    /// termination has still not given anyone a chance to steer.
    NoProgressSuspected,
    /// A token cap is configured but the provider returned a response without
    /// usage. The cap cannot be enforced against that request. Emitted once per
    /// prompt turn — a provider that omits usage once omits it every time, and
    /// repeating the warning per model request would bury the transcript.
    TokenUsageUnavailable,
}

impl BudgetWarning {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TokenUsageUnavailable => "token_usage_unavailable",
            Self::NoProgressSuspected => "no_progress_suspected",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::TokenUsageUnavailable => {
                "the provider did not report token usage, so the token budget cannot be enforced \
                 for this prompt turn; model-request and active-time limits still apply"
            }
            Self::NoProgressSuspected => {
                "several model requests in a row have produced no new successful tool call; \
                 the run may be repeating itself. Steer it, or let it stop on its own."
            }
        }
    }
}

/// Resource limits applied to a single prompt turn.
///
/// Every field is `NonZero` so a zero limit — which would mean "a prompt turn
/// may not do anything" — is rejected at deserialization rather than at the
/// first provider call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptTurnBudget {
    #[serde(default = "default_max_model_requests")]
    #[serde(alias = "max_round_trips")]
    pub max_model_requests: NonZeroUsize,
    #[serde(default = "default_max_active_secs")]
    pub max_active_secs: NonZeroU64,
    /// Maximum silence before the first model event and between later events.
    ///
    /// It is a liveness watchdog, not a cap on the total duration of a model
    /// response: every provider event starts a fresh interval. Keeping it on
    /// the per-agent budget lets a deliberately slow model opt into a longer
    /// wait without making every provider request in the process unbounded.
    #[serde(default = "default_max_model_silence_secs")]
    pub max_model_silence_secs: NonZeroU64,
    /// Opt-in. Provider usage reporting is not universal, so a defaulted token
    /// cap would silently be unenforceable against some providers while looking
    /// like a guarantee.
    #[serde(default)]
    pub max_total_tokens: Option<NonZeroU64>,
    /// Consecutive model requests permitted without observable progress.
    ///
    /// Defaulted on, unlike `max_total_tokens`, because this one is enforceable
    /// against every provider: it is derived from tool dispatch and outcomes,
    /// which Pluto observes directly, never from anything a provider chooses to
    /// report.
    ///
    /// Written in TOML as a positive integer, or `false` to switch the
    /// dimension off:
    ///
    /// ```toml
    /// max_no_progress_model_requests = 20     # stop after 20 futile requests
    /// max_no_progress_model_requests = false  # never stop for this reason
    /// ```
    ///
    /// TOML has no null and omission selects the default, so `false` explicitly
    /// disables this limit. Zero remains invalid rather than overloading a
    /// numeric limit with the opposite meaning.
    #[serde(default = "default_max_no_progress")]
    #[serde(
        deserialize_with = "deserialize_no_progress",
        serialize_with = "serialize_no_progress"
    )]
    pub max_no_progress_model_requests: Option<NonZeroUsize>,
}

fn default_max_no_progress() -> Option<NonZeroUsize> {
    Some(DEFAULT_MAX_NO_PROGRESS_MODEL_REQUESTS)
}

/// A configured no-progress limit: a count, or an explicit refusal to have one.
#[derive(Deserialize)]
#[serde(untagged)]
enum NoProgressSetting {
    /// Only `false` is meaningful. `true` is rejected below rather than
    /// silently meaning "the default", which would make a typo look like a
    /// deliberate setting.
    Switch(bool),
    Limit(NonZeroUsize),
}

fn deserialize_no_progress<'de, D>(deserializer: D) -> Result<Option<NonZeroUsize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match NoProgressSetting::deserialize(deserializer)? {
        NoProgressSetting::Switch(false) => Ok(None),
        NoProgressSetting::Switch(true) => Err(serde::de::Error::custom(
            "max_no_progress_model_requests = true has no meaning; write a positive integer to \
             set the limit, or false to disable it",
        )),
        NoProgressSetting::Limit(limit) => Ok(Some(limit)),
    }
}

/// Round-trips the `false` spelling, so a serialized budget deserializes back
/// to the same value rather than silently regaining the default.
fn serialize_no_progress<S>(
    value: &Option<NonZeroUsize>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match value {
        Some(limit) => serializer.serialize_u64(limit.get() as u64),
        None => serializer.serialize_bool(false),
    }
}

fn default_max_model_requests() -> NonZeroUsize {
    DEFAULT_MAX_MODEL_REQUESTS
}

fn default_max_active_secs() -> NonZeroU64 {
    DEFAULT_MAX_ACTIVE_SECS
}

fn default_max_model_silence_secs() -> NonZeroU64 {
    DEFAULT_MAX_MODEL_SILENCE_SECS
}

impl Default for PromptTurnBudget {
    fn default() -> Self {
        Self {
            max_model_requests: default_max_model_requests(),
            max_active_secs: default_max_active_secs(),
            max_model_silence_secs: default_max_model_silence_secs(),
            max_total_tokens: None,
            max_no_progress_model_requests: default_max_no_progress(),
        }
    }
}

impl PromptTurnBudget {
    pub fn max_active_duration(&self) -> Duration {
        Duration::from_secs(self.max_active_secs.get())
    }

    /// The per-request interval after which a provider is considered silent.
    pub fn max_model_silence_duration(&self) -> Duration {
        Duration::from_secs(self.max_model_silence_secs.get())
    }

    /// The configured limit for `kind`, as the number reported in the
    /// exhaustion event. `TotalTokens` is only ever reported when a cap is
    /// configured, so an absent cap reads as zero rather than being an error
    /// path the caller must handle.
    pub fn limit_for(&self, kind: BudgetKind) -> u64 {
        match kind {
            BudgetKind::ModelRequests => self.max_model_requests.get() as u64,
            BudgetKind::ActiveTime => self.max_active_secs.get(),
            BudgetKind::TotalTokens => self.max_total_tokens.map_or(0, NonZeroU64::get),
            BudgetKind::NoProgress => self
                .max_no_progress_model_requests
                .map_or(0, |limit| limit.get() as u64),
        }
    }
}

/// Live accounting for one prompt turn.
///
/// Owned by `run_loop` as a plain local rather than stored on `AgentState`,
/// because the counters are prompt turn-local and explicitly *not* resumable: a
/// restart reconciles interrupted work and requires a new prompt, and that new
/// prompt correctly starts a new budget. Persisting them would restore a
/// half-spent budget onto a fresh prompt turn.
///
/// The tracker only reports; `run_loop` decides. Keeping the terminal decision
/// out of here is what lets one exhaustion path handle every dimension.
#[derive(Debug)]
pub(super) struct PromptTurnBudgetTracker {
    /// Snapshotted for the whole prompt turn. An agent switch requested mid-turn
    /// is queued until a terminal boundary, so the budget a prompt turn starts
    /// under is the budget it finishes under — a limit that changed underneath
    /// a running prompt turn could retroactively make already-spent work illegal.
    budget: PromptTurnBudget,
    model_requests: usize,
    tool_calls: usize,
    reported_input_tokens: u64,
    reported_output_tokens: u64,
    reserved_tokens: u64,
    cached_input_tokens: u64,
    cache_write_tokens: u64,
    /// Active time already banked from completed active intervals.
    accumulated_active: Duration,
    /// When the current active interval began, or `None` while the FSM sits in
    /// a state that does not consume budget (`Idle`, `Faulted`,
    /// `AwaitingApproval`).
    active_since: Option<Instant>,
    token_usage_warned: bool,
    /// Consecutive model requests since the last observed progress.
    model_requests_without_progress: usize,
    no_progress_warned: bool,
    /// Fingerprints of calls dispatched but not yet resolved, so an outcome —
    /// which arrives carrying only an id — can be matched back to what was
    /// asked for.
    in_flight: HashMap<ToolCallId, u64>,
    /// Fingerprints of calls that have already succeeded this prompt turn.
    ///
    /// Hashes, never the arguments themselves. Tool arguments routinely carry
    /// file contents and can carry secrets, and this set exists only to answer
    /// "have I seen this exact call before" — a question a 64-bit digest
    /// answers without holding anything worth leaking. Nothing here is logged,
    /// persisted, or put in an event.
    succeeded: HashSet<u64>,
}

/// A tool call's identity, for deciding whether issuing it again is progress.
///
/// Name plus arguments, with the arguments canonicalized through `serde_json`
/// so that formatting differences — key order and whitespace — do not disguise
/// a repeat as something new. Arguments that do not parse as JSON are hashed
/// raw, which is the conservative answer: an unparseable argument string is
/// compared literally rather than being treated as novel.
///
/// It does not see through *numeric spelling*: `1` and `1.0` parse to different
/// `serde_json` number types and hash differently, so a caller alternating
/// between them would look novel each time. Left that way deliberately — a
/// model re-emitting a call reproduces its formatting, key order is the
/// variance that actually occurs, and normalizing floats invites its own
/// rounding bugs. The failure mode is a missed detection, never a false one,
/// which is the right direction for a limit that stops work.
///
/// The *outcome* is deliberately not part of this. It is tempting, and wrong:
/// re-reading a file between two edits returns different bytes each time, so an
/// outcome-sensitive fingerprint would call a read/edit/read cycle novel
/// forever — and that cycle is exactly what this limit exists to stop.
fn fingerprint(name: &str, args: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    name.hash(&mut hasher);
    match serde_json::from_str::<serde_json::Value>(args) {
        Ok(value) => hash_canonical(&value, &mut hasher),
        Err(_) => args.hash(&mut hasher),
    }
    hasher.finish()
}

/// Hash a JSON value with object keys sorted at every depth.
///
/// The keys are sorted *here* rather than relying on `serde_json::Map` being a
/// `BTreeMap`, because in this workspace it is not: `agent-client-protocol`,
/// `serde_with`, and `tree-sitter` each enable `serde_json/preserve_order`, and
/// Cargo unifies features across the build. The map is an `IndexMap` in the
/// shipped binary and preserves insertion order.
///
/// This is worth stating because the first version did rely on it, and
/// `cargo test -p pluto-engine` agreed: built alone, the engine gets a
/// `BTreeMap` and re-serializing really does sort. Only `--workspace` — and the
/// real binary — sees the other map. A per-crate test run cannot be trusted to
/// settle a question about a dependency's features.
///
/// Each variant is tagged with a discriminant byte so `1` and `"1"` cannot
/// collide, and lengths are hashed so `["a","b"]` cannot collide with
/// `["ab"]`.
fn hash_canonical(value: &serde_json::Value, hasher: &mut DefaultHasher) {
    match value {
        serde_json::Value::Null => 0u8.hash(hasher),
        serde_json::Value::Bool(flag) => {
            1u8.hash(hasher);
            flag.hash(hasher);
        }
        serde_json::Value::Number(number) => {
            2u8.hash(hasher);
            // Through its string form: `serde_json::Number` is not `Hash`, and
            // its display is stable for a given parse.
            number.to_string().hash(hasher);
        }
        serde_json::Value::String(text) => {
            3u8.hash(hasher);
            text.hash(hasher);
        }
        serde_json::Value::Array(items) => {
            4u8.hash(hasher);
            items.len().hash(hasher);
            for item in items {
                hash_canonical(item, hasher);
            }
        }
        serde_json::Value::Object(map) => {
            5u8.hash(hasher);
            map.len().hash(hasher);
            let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
            keys.sort_unstable();
            for key in keys {
                key.hash(hasher);
                if let Some(value) = map.get(key) {
                    hash_canonical(value, hasher);
                }
            }
        }
    }
}

impl PromptTurnBudgetTracker {
    pub(super) fn new(budget: PromptTurnBudget) -> Self {
        Self {
            budget,
            model_requests: 0,
            tool_calls: 0,
            reported_input_tokens: 0,
            reported_output_tokens: 0,
            reserved_tokens: 0,
            cached_input_tokens: 0,
            cache_write_tokens: 0,
            accumulated_active: Duration::ZERO,
            active_since: None,
            token_usage_warned: false,
            model_requests_without_progress: 0,
            no_progress_warned: false,
            in_flight: HashMap::new(),
            succeeded: HashSet::new(),
        }
    }

    pub(super) fn budget(&self) -> PromptTurnBudget {
        self.budget
    }

    /// Whether another provider request fits in the model-request budget.
    ///
    /// Asked *before* spawning a request, so the limit is a promise about
    /// requests actually sent: exactly `max_model_requests` are permitted, and the
    /// one that would exceed it is never dispatched.
    pub(super) fn has_model_request_available(&self) -> bool {
        self.model_requests < self.budget.max_model_requests.get()
    }

    pub(super) fn record_model_request(&mut self) {
        self.model_requests = self.model_requests.saturating_add(1);
        self.model_requests_without_progress =
            self.model_requests_without_progress.saturating_add(1);
    }

    /// Undo the primary request reservation when an auxiliary request exhausts
    /// the token cap before that primary request reaches the provider.
    pub(super) fn cancel_pending_model_request(&mut self) {
        self.model_requests = self.model_requests.saturating_sub(1);
        self.model_requests_without_progress =
            self.model_requests_without_progress.saturating_sub(1);
    }

    /// Reserve a bounded auxiliary request before dispatch.
    ///
    /// Counted against `max_model_requests` because it is a real request the
    /// user pays for, and deliberately **not** against
    /// [`BudgetKind::NoProgress`]: that dimension measures a model asking for
    /// the same work over and over, and a summarization is neither the model's
    /// idea nor a repeat. Folding it in would let the mechanism that keeps a
    /// long run alive trip the limit that exists to kill a stuck one.
    pub(super) fn reserve_auxiliary_request(&mut self, tokens: u64) -> Option<BudgetKind> {
        if !self.has_model_request_available() {
            return Some(BudgetKind::ModelRequests);
        }
        if self.budget.max_total_tokens.is_some_and(|cap| {
            self.reported_input_tokens
                .saturating_add(self.reported_output_tokens)
                .saturating_add(self.reserved_tokens)
                .saturating_add(tokens)
                >= cap.get()
        }) {
            return Some(BudgetKind::TotalTokens);
        }
        self.model_requests = self.model_requests.saturating_add(1);
        self.reserved_tokens = self.reserved_tokens.saturating_add(tokens);
        None
    }

    /// Release a reservation and account actual provider usage separately.
    pub(super) fn record_auxiliary_usage(
        &mut self,
        reservation: u64,
        usage: Option<&TokenUsage>,
        external_token_cap: bool,
    ) -> Option<BudgetWarning> {
        self.reserved_tokens = self.reserved_tokens.saturating_sub(reservation);
        self.record_usage_with_external_cap(usage, external_token_cap)
    }

    /// Note a dispatched batch, remembering what each call asked for so its
    /// outcome can be judged when it comes back.
    ///
    /// Takes the calls rather than a count because the count alone cannot
    /// answer the only question that matters here — whether this call has been
    /// made before.
    pub(super) fn record_dispatched_calls(&mut self, calls: &[ToolCall]) {
        self.tool_calls = self.tool_calls.saturating_add(calls.len());
        for call in calls {
            self.in_flight
                .insert(call.id.clone(), fingerprint(&call.name, call.args.raw()));
        }
    }

    /// Fold one tool outcome in, and report whether it counted as progress.
    ///
    /// Progress is a *successful* call whose fingerprint has not already
    /// succeeded this prompt turn. A failure is not progress — a run retrying a
    /// call that keeps failing is the case this exists to catch — and neither
    /// is a repeat of something that already worked.
    pub(super) fn record_tool_outcome(&mut self, id: &ToolCallId, succeeded: bool) -> bool {
        let Some(print) = self.in_flight.remove(id) else {
            return false;
        };
        if !succeeded {
            return false;
        }
        // `insert` returns false when the fingerprint was already present, so
        // novelty and recording are one operation and cannot disagree.
        let novel = self.succeeded.insert(print);
        if novel {
            self.note_progress();
        }
        novel
    }

    /// Reset the no-progress counter.
    ///
    /// Also called for a user steer: a person who just told the run what to do
    /// has supplied exactly the correction the limit exists to prompt, and
    /// stopping immediately afterwards would discard it. It does *not* reset
    /// the spend dimensions — a steer is direction, not a fresh allowance.
    pub(super) fn note_progress(&mut self) {
        self.model_requests_without_progress = 0;
    }

    /// Whether the run has gone too long without progress.
    pub(super) fn no_progress_exhausted(&self) -> bool {
        self.budget
            .max_no_progress_model_requests
            .is_some_and(|limit| self.model_requests_without_progress >= limit.get())
    }

    /// A one-shot warning at half the limit, so there is time to intervene.
    pub(super) fn no_progress_warning(&mut self) -> Option<BudgetWarning> {
        if self.no_progress_warned {
            return None;
        }
        let limit = self.budget.max_no_progress_model_requests?.get();
        // Integer halving, so a limit of 1 warns at 0 — that is, never, because
        // the stop arrives on the same model request. A limit that small has no
        // room for a warning and should not pretend otherwise.
        if self.model_requests_without_progress >= limit / 2 && limit / 2 > 0 {
            self.no_progress_warned = true;
            return Some(BudgetWarning::NoProgressSuspected);
        }
        None
    }

    /// Fold one response's reported usage into the prompt turn total.
    ///
    /// Returns a warning the first time usage is missing while a token cap is
    /// configured — once per prompt turn, because a provider that omits usage
    /// omits it on every request and a per-model-request warning would bury the
    /// transcript.
    #[cfg(test)]
    pub(super) fn record_usage(&mut self, usage: Option<&TokenUsage>) -> Option<BudgetWarning> {
        self.record_usage_with_external_cap(usage, false)
    }

    pub(super) fn record_usage_with_external_cap(
        &mut self,
        usage: Option<&TokenUsage>,
        external_token_cap: bool,
    ) -> Option<BudgetWarning> {
        match usage {
            Some(usage) => {
                self.reported_input_tokens = self
                    .reported_input_tokens
                    .saturating_add(usage.input_tokens);
                self.reported_output_tokens = self
                    .reported_output_tokens
                    .saturating_add(usage.output_tokens);
                self.cached_input_tokens = self
                    .cached_input_tokens
                    .saturating_add(usage.cached_input_tokens.unwrap_or(0));
                self.cache_write_tokens = self
                    .cache_write_tokens
                    .saturating_add(usage.cache_write_tokens);
                None
            }
            None if (self.budget.max_total_tokens.is_some() || external_token_cap)
                && !self.token_usage_warned =>
            {
                self.token_usage_warned = true;
                Some(BudgetWarning::TokenUsageUnavailable)
            }
            None => None,
        }
    }

    /// Whether the reported token total has reached a configured cap.
    ///
    /// Reaching the cap — not exceeding it — is the stop condition: tokens are
    /// only observable after the spend, so the first response at or past the
    /// cap is the last one that may cause further work.
    pub(super) fn tokens_exhausted(&self) -> bool {
        self.budget.max_total_tokens.is_some_and(|cap| {
            self.reported_input_tokens
                .saturating_add(self.reported_output_tokens)
                >= cap.get()
        })
    }

    pub(super) fn max_active_duration(&self) -> Duration {
        self.budget.max_active_duration()
    }

    pub(super) fn active_time_exhausted_at(&self, elapsed: Duration) -> bool {
        elapsed >= self.max_active_duration()
    }

    pub(super) fn usage_with_active_elapsed(&self, elapsed: Duration) -> BudgetUsage {
        let mut usage = self.usage(Instant::now());
        usage.active_millis = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        usage
    }

    /// Start or stop charging wall time, depending on whether the FSM state
    /// consumes budget. Idempotent, so `run_loop` can call it on every
    /// iteration without tracking edges itself.
    pub(super) fn set_active(&mut self, active: bool, now: Instant) {
        match (active, self.active_since) {
            (true, None) => self.active_since = Some(now),
            (false, Some(started)) => {
                self.accumulated_active = self
                    .accumulated_active
                    .saturating_add(now.saturating_duration_since(started));
                self.active_since = None;
            }
            (true, Some(_)) | (false, None) => {}
        }
    }

    pub(super) fn active_elapsed(&self, now: Instant) -> Duration {
        match self.active_since {
            Some(started) => self
                .accumulated_active
                .saturating_add(now.saturating_duration_since(started)),
            None => self.accumulated_active,
        }
    }

    /// The instant at which active time runs out.
    ///
    /// `None` means "no deadline to arm", which covers two cases the caller
    /// treats identically: the prompt turn is not currently consuming active
    /// time, or the limit is so large it cannot be represented on this clock.
    /// The second is why this returns `Option` rather than clamping — a
    /// `max_active_secs` near `u64::MAX` overflows `Instant::checked_add`, and
    /// substituting *now* would turn the largest expressible budget into
    /// immediate exhaustion, which is precisely backwards.
    ///
    /// Recomputed by the caller on every state change rather than pinned once:
    /// a sleep held across an approval pause would fire against time the user
    /// spent deciding, which is exactly the time this budget excludes.
    pub(super) fn active_deadline(&self) -> Option<Instant> {
        let started = self.active_since?;
        let limit = self.budget.max_active_duration();
        let remaining = limit.saturating_sub(self.accumulated_active);
        started.checked_add(remaining)
    }

    pub(super) fn usage(&self, now: Instant) -> BudgetUsage {
        BudgetUsage {
            model_requests: self.model_requests,
            active_millis: u64::try_from(self.active_elapsed(now).as_millis()).unwrap_or(u64::MAX),
            tool_calls: self.tool_calls,
            reported_input_tokens: self.reported_input_tokens,
            reported_output_tokens: self.reported_output_tokens,
            cached_input_tokens: self.cached_input_tokens,
            cache_write_tokens: self.cache_write_tokens,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shared_ceiling_charges_all_actor_clones_before_admitting_more_work() {
        let ceiling = SharedTokenCeiling::new(NonZeroU64::new(10).expect("positive cap"));
        let child = ceiling.clone();
        let input = TokenUsage {
            input_tokens: 4,
            output_tokens: 0,
            cached_input_tokens: None,
            cache_write_tokens: 0,
        };
        let output = TokenUsage {
            input_tokens: 0,
            output_tokens: 6,
            cached_input_tokens: None,
            cache_write_tokens: 0,
        };

        assert!(!ceiling.charge(Some(&input)));
        assert!(child.charge(Some(&output)));
        assert_eq!(ceiling.spent(), 10);
        assert!(ceiling.is_exhausted());
    }

    #[derive(Debug, Deserialize)]
    struct Wrapper {
        #[serde(default)]
        budget: PromptTurnBudget,
    }

    #[test]
    fn defaults_apply_when_the_table_is_absent() {
        let parsed: Wrapper = toml::from_str("").expect("empty table is valid");
        assert_eq!(parsed.budget, PromptTurnBudget::default());
        assert_eq!(parsed.budget.max_model_requests, DEFAULT_MAX_MODEL_REQUESTS);
        assert_eq!(parsed.budget.max_active_secs, DEFAULT_MAX_ACTIVE_SECS);
        assert_eq!(
            parsed.budget.max_model_silence_secs,
            DEFAULT_MAX_MODEL_SILENCE_SECS
        );
        assert!(parsed.budget.max_total_tokens.is_none());
    }

    /// A partial table must override only what it names. Without per-field
    /// serde defaults this fails with "missing field", which would force every
    /// user overriding one dimension to restate all three.
    #[test]
    fn a_partial_table_overrides_only_the_named_field() {
        let parsed: Wrapper =
            toml::from_str("[budget]\nmax_model_requests = 12\n").expect("partial table is valid");
        assert_eq!(parsed.budget.max_model_requests.get(), 12);
        assert_eq!(parsed.budget.max_active_secs, DEFAULT_MAX_ACTIVE_SECS);
        assert_eq!(
            parsed.budget.max_model_silence_secs,
            DEFAULT_MAX_MODEL_SILENCE_SECS
        );
        assert!(parsed.budget.max_total_tokens.is_none());
    }

    #[test]
    fn legacy_max_round_trips_remains_a_configuration_alias() {
        let parsed: Wrapper = toml::from_str("[budget]\nmax_round_trips = 12\n")
            .expect("legacy budget key remains compatible");
        assert_eq!(parsed.budget.max_model_requests.get(), 12);
    }

    #[test]
    fn the_token_cap_is_optional_and_parses_when_present() {
        let parsed: Wrapper =
            toml::from_str("[budget]\nmax_total_tokens = 1000000\n").expect("token cap is valid");
        assert_eq!(
            parsed.budget.max_total_tokens.map(NonZeroU64::get),
            Some(1_000_000)
        );
    }

    #[test]
    fn auxiliary_reservation_cannot_reach_the_token_cap() {
        let mut tracker = PromptTurnBudgetTracker::new(PromptTurnBudget {
            max_total_tokens: NonZeroU64::new(100),
            ..PromptTurnBudget::default()
        });
        tracker.record_usage(Some(&TokenUsage {
            input_tokens: 60,
            ..TokenUsage::default()
        }));
        tracker.record_model_request();

        assert_eq!(
            tracker.reserve_auxiliary_request(40),
            Some(BudgetKind::TotalTokens),
            "an auxiliary request that reserves the last token must be declined"
        );
        assert_eq!(tracker.usage(Instant::now()).model_requests, 1);
    }

    #[test]
    fn auxiliary_usage_counts_spend_and_cache_without_counting_as_no_progress() {
        let mut tracker = PromptTurnBudgetTracker::new(PromptTurnBudget {
            max_total_tokens: NonZeroU64::new(40),
            max_no_progress_model_requests: NonZeroUsize::new(2),
            ..PromptTurnBudget::default()
        });
        tracker.record_model_request();
        assert_eq!(tracker.reserve_auxiliary_request(39), None);
        assert_eq!(tracker.model_requests_without_progress, 1);
        assert_eq!(tracker.model_requests, 2);

        let usage = TokenUsage {
            input_tokens: 25,
            output_tokens: 15,
            cached_input_tokens: Some(7),
            cache_write_tokens: 3,
        };
        tracker.record_auxiliary_usage(39, Some(&usage), false);

        assert!(tracker.tokens_exhausted());
        assert_eq!(tracker.reserved_tokens, 0);
        assert_eq!(tracker.model_requests_without_progress, 1);
        assert_eq!(
            tracker.usage(Instant::now()),
            BudgetUsage {
                model_requests: 2,
                reported_input_tokens: 25,
                reported_output_tokens: 15,
                cached_input_tokens: 7,
                cache_write_tokens: 3,
                ..BudgetUsage::default()
            }
        );
    }

    #[test]
    fn missing_auxiliary_usage_remains_missing_and_releases_reservation() {
        let mut tracker = PromptTurnBudgetTracker::new(PromptTurnBudget {
            max_total_tokens: NonZeroU64::new(100),
            ..PromptTurnBudget::default()
        });
        assert_eq!(tracker.reserve_auxiliary_request(30), None);
        assert_eq!(
            tracker.record_auxiliary_usage(30, None, false),
            Some(BudgetWarning::TokenUsageUnavailable)
        );
        assert_eq!(tracker.reserved_tokens, 0);
        assert_eq!(tracker.reported_input_tokens, 0);
        assert_eq!(tracker.reported_output_tokens, 0);
    }

    #[test]
    fn the_model_silence_watchdog_is_configurable_per_agent() {
        let parsed: Wrapper =
            toml::from_str("[budget]\nmax_model_silence_secs = 45\n").expect("limit is valid");
        assert_eq!(parsed.budget.max_model_silence_secs.get(), 45);
        assert_eq!(
            parsed.budget.max_model_silence_duration(),
            Duration::from_secs(45)
        );
    }

    #[test]
    fn every_zero_limit_is_rejected() {
        for field in [
            "max_model_requests",
            "max_active_secs",
            "max_model_silence_secs",
            "max_total_tokens",
        ] {
            let toml = format!("[budget]\n{field} = 0\n");
            let error = toml::from_str::<Wrapper>(&toml)
                .expect_err("zero must not deserialize into a NonZero limit");
            assert!(
                error.to_string().contains("zero"),
                "{field}: expected a nonzero complaint, got: {error}"
            );
        }
    }

    /// The dimension is on by default and must be switchable off *in the
    /// format users actually write*.
    ///
    /// This was a documentation-only promise once: `Option<NonZeroUsize>` gives
    /// TOML no way to say `None`, so a default-on limit could not be disabled
    /// while its doc comment said it could. Asserting through `toml::from_str`
    /// rather than through a constructed struct is the point — a Rust-level
    /// test would have passed the whole time.
    #[test]
    fn the_no_progress_limit_is_configurable_and_disableable_from_toml() {
        let parse = |src: &str| toml::from_str::<PromptTurnBudget>(src);

        assert_eq!(
            parse("")
                .expect("an empty table is valid")
                .max_no_progress_model_requests,
            Some(DEFAULT_MAX_NO_PROGRESS_MODEL_REQUESTS),
            "omission means the default"
        );
        assert_eq!(
            parse("max_no_progress_model_requests = 20")
                .expect("a positive integer is a limit")
                .max_no_progress_model_requests,
            NonZeroUsize::new(20)
        );
        assert_eq!(
            parse("max_no_progress_model_requests = false")
                .expect("false disables the dimension")
                .max_no_progress_model_requests,
            None,
            "there must be a spelling that turns this off"
        );

        // Zero is refused rather than overloaded into "off": it is a coherent
        // request and an absurd intent, and reading it as its own opposite
        // would hide a typo.
        assert!(parse("max_no_progress_model_requests = 0").is_err());
        // `true` is not "the default" — it is a mistake, and says so.
        let error = parse("max_no_progress_model_requests = true")
            .expect_err("true has no meaning here")
            .to_string();
        assert!(error.contains("no meaning"), "unhelpful error: {error}");
    }

    /// A disabled limit stays disabled across a serialize/deserialize round
    /// trip. Without a matching `serialize_with`, `None` would serialize in a
    /// way that reads back as the default and quietly re-enable itself.
    #[test]
    fn a_disabled_no_progress_limit_survives_a_round_trip() {
        let disabled = PromptTurnBudget {
            max_no_progress_model_requests: None,
            ..PromptTurnBudget::default()
        };
        let encoded = toml::to_string(&disabled).expect("serialize");
        assert_eq!(
            toml::from_str::<PromptTurnBudget>(&encoded)
                .expect("round trip")
                .max_no_progress_model_requests,
            None,
            "re-reading a disabled budget re-enabled it: {encoded}"
        );

        let limited = PromptTurnBudget {
            max_no_progress_model_requests: NonZeroUsize::new(7),
            ..PromptTurnBudget::default()
        };
        let encoded = toml::to_string(&limited).expect("serialize");
        assert_eq!(
            toml::from_str::<PromptTurnBudget>(&encoded)
                .expect("round trip")
                .max_no_progress_model_requests,
            NonZeroUsize::new(7),
            "{encoded}"
        );
    }

    #[test]
    fn limit_for_reports_the_configured_number() {
        let budget = PromptTurnBudget {
            max_model_requests: NonZeroUsize::new(7).unwrap(),
            max_active_secs: NonZeroU64::new(60).unwrap(),
            max_model_silence_secs: NonZeroU64::new(20).unwrap(),
            max_total_tokens: NonZeroU64::new(500),
            max_no_progress_model_requests: NonZeroUsize::new(9),
        };
        assert_eq!(budget.limit_for(BudgetKind::ModelRequests), 7);
        assert_eq!(budget.limit_for(BudgetKind::ActiveTime), 60);
        assert_eq!(budget.limit_for(BudgetKind::TotalTokens), 500);
        assert_eq!(budget.limit_for(BudgetKind::NoProgress), 9);
        assert_eq!(budget.max_active_duration(), Duration::from_secs(60));
        assert_eq!(budget.max_model_silence_duration(), Duration::from_secs(20));
    }

    /// A budget large enough to overflow the monotonic clock is unreachable,
    /// not imminent. Clamping the overflow to *now* used to turn the largest
    /// expressible `max_active_secs` into immediate exhaustion — the exact
    /// opposite of what the number asks for.
    #[tokio::test]
    async fn an_unrepresentable_active_limit_arms_no_deadline() {
        let mut tracker = PromptTurnBudgetTracker::new(PromptTurnBudget {
            max_active_secs: NonZeroU64::MAX,
            ..PromptTurnBudget::default()
        });
        let now = Instant::now();
        tracker.set_active(true, now);

        assert!(
            tracker.active_deadline().is_none(),
            "an unreachable deadline must arm no timer rather than fire at once"
        );
        // The prompt turn is still charged for the time it spends, so the usage
        // report stays truthful even with no deadline to hit.
        assert!(tracker.active_elapsed(now) < Duration::from_secs(1));
    }

    fn call(id: &str, name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: ToolCallId::from(id),
            name: name.to_string(),
            args: args.into(),
        }
    }

    fn convergence_tracker(limit: usize) -> PromptTurnBudgetTracker {
        PromptTurnBudgetTracker::new(PromptTurnBudget {
            max_no_progress_model_requests: NonZeroUsize::new(limit),
            ..PromptTurnBudget::default()
        })
    }

    /// Novel successful work resets the counter, so a long legitimate sequence
    /// never trips the limit however many model requests it takes.
    #[tokio::test]
    async fn distinct_successful_calls_never_exhaust_the_no_progress_budget() {
        let mut tracker = convergence_tracker(3);
        for index in 0..20 {
            tracker.record_model_request();
            let call = call(
                &format!("c{index}"),
                "read_file",
                &format!(r#"{{"absolute_path":"file{index}.rs"}}"#),
            );
            tracker.record_dispatched_calls(std::slice::from_ref(&call));
            assert!(
                tracker.record_tool_outcome(&call.id, true),
                "a path never read before is new work"
            );
            assert!(!tracker.no_progress_exhausted(), "at request {index}");
        }
    }

    /// The same call, made over and over, succeeding every time and
    /// accomplishing nothing.
    #[tokio::test]
    async fn repeating_one_successful_call_exhausts_the_no_progress_budget() {
        let mut tracker = convergence_tracker(3);
        // Four, not three: the first read is genuine progress and resets the
        // counter, so the limit is reached by the three useless requests after
        // it. The counter measures requests *since* progress, not in total.
        for index in 0..4 {
            tracker.record_model_request();
            let call = call(
                &format!("c{index}"),
                "read_file",
                r#"{"absolute_path":"a.rs"}"#,
            );
            tracker.record_dispatched_calls(std::slice::from_ref(&call));
            let novel = tracker.record_tool_outcome(&call.id, true);
            assert_eq!(novel, index == 0, "only the first read is new");
        }
        assert!(tracker.no_progress_exhausted());
    }

    /// A call that keeps failing is not progress. This is the other half of the
    /// incident: a read-guard rejection retried against the same path.
    #[tokio::test]
    async fn repeated_failures_exhaust_the_no_progress_budget() {
        let mut tracker = convergence_tracker(3);
        for index in 0..3 {
            tracker.record_model_request();
            let call = call(
                &format!("c{index}"),
                "edit_file",
                r#"{"absolute_path":"a.rs"}"#,
            );
            tracker.record_dispatched_calls(std::slice::from_ref(&call));
            assert!(!tracker.record_tool_outcome(&call.id, false));
        }
        assert!(tracker.no_progress_exhausted());
    }

    /// Argument formatting must not disguise a repeat: key order and
    /// whitespace differ, the call does not.
    #[tokio::test]
    async fn canonicalization_sees_through_key_order_and_whitespace() {
        let mut tracker = convergence_tracker(9);
        let first = call(
            "a",
            "read_file",
            r#"{"absolute_path":"a.rs","start_line":1}"#,
        );
        let second = call(
            "b",
            "read_file",
            r#"{ "start_line": 1, "absolute_path" : "a.rs" }"#,
        );
        tracker.record_dispatched_calls(&[first.clone(), second.clone()]);
        assert!(tracker.record_tool_outcome(&first.id, true));
        assert!(
            !tracker.record_tool_outcome(&second.id, true),
            "the same call spelled differently is not new work"
        );
    }

    /// ...but a genuinely different argument is genuinely different work.
    #[tokio::test]
    async fn a_changed_argument_is_new_work() {
        let mut tracker = convergence_tracker(9);
        let first = call("a", "read_file", r#"{"absolute_path":"a.rs"}"#);
        let second = call("b", "read_file", r#"{"absolute_path":"b.rs"}"#);
        tracker.record_dispatched_calls(&[first.clone(), second.clone()]);
        assert!(tracker.record_tool_outcome(&first.id, true));
        assert!(tracker.record_tool_outcome(&second.id, true));
    }

    /// The same arguments to a different tool are a different call.
    #[tokio::test]
    async fn the_tool_name_is_part_of_the_fingerprint() {
        let mut tracker = convergence_tracker(9);
        let read = call("a", "read_file", r#"{"absolute_path":"a.rs"}"#);
        let list = call("b", "list_directory", r#"{"absolute_path":"a.rs"}"#);
        tracker.record_dispatched_calls(&[read.clone(), list.clone()]);
        assert!(tracker.record_tool_outcome(&read.id, true));
        assert!(tracker.record_tool_outcome(&list.id, true));
    }

    /// A steer is the correction the limit exists to prompt, so it resets the
    /// counter — and only that counter.
    #[tokio::test]
    async fn a_steer_resets_convergence_but_not_spend() {
        let mut tracker = convergence_tracker(3);
        for index in 0..2 {
            tracker.record_model_request();
            let call = call(
                &format!("c{index}"),
                "read_file",
                r#"{"absolute_path":"a.rs"}"#,
            );
            tracker.record_dispatched_calls(std::slice::from_ref(&call));
            tracker.record_tool_outcome(&call.id, true);
        }
        tracker.note_progress();
        assert!(!tracker.no_progress_exhausted());
        // Spend is untouched: three model requests were made and are still
        // counted. A steer is direction, not a fresh allowance.
        assert_eq!(tracker.usage(Instant::now()).model_requests, 2);
    }

    /// The warning has to arrive with room to act on it, and only once.
    #[tokio::test]
    async fn the_convergence_warning_precedes_the_stop_and_fires_once() {
        let mut tracker = convergence_tracker(4);
        tracker.record_model_request();
        assert!(tracker.no_progress_warning().is_none(), "too early");
        tracker.record_model_request();
        assert_eq!(
            tracker.no_progress_warning(),
            Some(BudgetWarning::NoProgressSuspected),
            "half of four is where the warning belongs"
        );
        assert!(!tracker.no_progress_exhausted(), "warning is not the stop");
        assert!(tracker.no_progress_warning().is_none(), "once per turn");
        tracker.record_model_request();
        tracker.record_model_request();
        assert!(tracker.no_progress_exhausted());
    }

    /// Disabling the dimension must actually disable it, rather than falling
    /// back to a default the user thought they had removed.
    #[tokio::test]
    async fn an_absent_limit_disables_the_dimension() {
        let mut tracker = convergence_tracker(0); // NonZeroUsize::new(0) is None
        for _ in 0..100 {
            tracker.record_model_request();
        }
        assert!(!tracker.no_progress_exhausted());
        assert!(tracker.no_progress_warning().is_none());
    }

    /// An outcome for a call that was never dispatched must not count. Ids are
    /// provider-supplied, and a duplicate delivery would otherwise let one
    /// success reset the counter twice.
    #[tokio::test]
    async fn an_unknown_or_duplicate_outcome_is_not_progress() {
        let mut tracker = convergence_tracker(3);
        let call = call("a", "read_file", r#"{"absolute_path":"a.rs"}"#);
        tracker.record_dispatched_calls(std::slice::from_ref(&call));
        assert!(tracker.record_tool_outcome(&call.id, true));
        assert!(
            !tracker.record_tool_outcome(&call.id, true),
            "the same id must not be counted twice"
        );
        assert!(!tracker.record_tool_outcome(&ToolCallId::from("never-sent"), true));
    }

    /// The ordinary case, for contrast: a representable limit does arm a
    /// deadline, and only while the prompt turn is active.
    #[tokio::test]
    async fn a_representable_active_limit_arms_a_deadline_only_while_active() {
        let mut tracker = PromptTurnBudgetTracker::new(PromptTurnBudget {
            max_active_secs: NonZeroU64::new(60).unwrap(),
            ..PromptTurnBudget::default()
        });
        assert!(
            tracker.active_deadline().is_none(),
            "an idle prompt turn must not be on a clock"
        );

        let start = Instant::now();
        tracker.set_active(true, start);
        let deadline = tracker
            .active_deadline()
            .expect("an active prompt turn is timed");
        assert!(deadline >= start + Duration::from_secs(59));

        // Leaving the active states banks the elapsed time and disarms the
        // timer — this is what excludes approval latency from the budget.
        tracker.set_active(false, start + Duration::from_secs(10));
        assert!(tracker.active_deadline().is_none());
        assert_eq!(tracker.active_elapsed(start), Duration::from_secs(10));

        // Resuming charges only the remaining budget.
        let resumed = start + Duration::from_secs(600);
        tracker.set_active(true, resumed);
        let deadline = tracker
            .active_deadline()
            .expect("resumed prompt turns are timed");
        assert_eq!(deadline, resumed + Duration::from_secs(50));
    }

    #[test]
    fn usage_ratios_survive_the_degenerate_cases() {
        let empty = BudgetUsage::default();
        assert_eq!(empty.calls_per_model_request(), 0.0);
        assert_eq!(empty.reported_total_tokens(), 0);

        let saturating = BudgetUsage {
            reported_input_tokens: u64::MAX,
            reported_output_tokens: 1,
            ..BudgetUsage::default()
        };
        assert_eq!(saturating.reported_total_tokens(), u64::MAX);
    }
}
