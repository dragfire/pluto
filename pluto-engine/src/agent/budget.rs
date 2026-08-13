//! Per-operation resource budget.
//!
//! An *operation* is one accepted prompt and everything it causes: every
//! provider round trip, every tool batch, and the assistant text in between,
//! up to the point the FSM returns to `Idle`. The budget bounds that unit of
//! work — not the session, and not a single request.
//!
//! This replaces the old `max_turns` fuse, which conflated three different
//! questions ("how many provider calls", "how long", "how much spend") into
//! one integer and answered all of them badly: a run that batched its tool
//! calls well and one that serialized them hit the same limit after wildly
//! different amounts of real work.
//!
//! Exhaustion is deliberately *not* a fault. The operation stops, its partial
//! work is persisted coherently, and the session returns to `Idle` ready for a
//! follow-up prompt — which starts a completely fresh budget.

use std::num::{NonZeroU64, NonZeroUsize};
use std::time::Duration;

use serde::{Deserialize, Serialize};
// Tokio's clock rather than `std`'s, so the deadline this produces is the same
// clock `tokio::time::sleep_until` waits on in the actor loop.
use tokio::time::Instant;

use crate::providers::TokenUsage;

/// Default provider round trips per operation.
///
/// Sized for long autonomous runs rather than for a human watching a single
/// answer appear: the active-time limit is the control that stops a runaway
/// session in practice, and a low round-trip cap mostly punishes agents that
/// legitimately need many small steps.
///
/// `unwrap` in a const item is evaluated at compile time — a zero here would
/// fail the build rather than panic a session — so the `NonZero` constants
/// stay inside the no-unwrap rule for production paths.
pub const DEFAULT_MAX_ROUND_TRIPS: NonZeroUsize = NonZeroUsize::new(800).unwrap();

/// Default active wall-clock seconds per operation (4 hours).
pub const DEFAULT_MAX_ACTIVE_SECS: NonZeroU64 = NonZeroU64::new(14_400).unwrap();

/// Which budget dimension ran out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetKind {
    RoundTrips,
    ActiveTime,
    TotalTokens,
}

impl BudgetKind {
    /// Stable identifier for persistence and machine-readable event streams.
    /// These strings are a compatibility surface: they are written to the
    /// history database and to headless JSONL, so they must not be renamed
    /// alongside a display-text change.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RoundTrips => "round_trips",
            Self::ActiveTime => "active_time",
            Self::TotalTokens => "total_tokens",
        }
    }

    /// Human-readable dimension name for notices.
    pub fn label(self) -> &'static str {
        match self {
            Self::RoundTrips => "provider round trips",
            Self::ActiveTime => "active time",
            Self::TotalTokens => "reported tokens",
        }
    }
}

/// What an operation actually consumed when it stopped.
///
/// Reported alongside every exhaustion so the notice can say more than "you hit
/// the limit". `round_trips` against `tool_calls` in particular is the
/// actionable pair: an operation that spent one round trip per tool call
/// serialized work that could have been batched, and raising the limit would
/// only buy more of the same.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetUsage {
    pub round_trips: usize,
    pub active_millis: u64,
    pub tool_calls: usize,
    pub reported_input_tokens: u64,
    pub reported_output_tokens: u64,
}

impl BudgetUsage {
    /// Tool calls dispatched per provider round trip. Zero round trips reads as
    /// zero rather than a division by zero.
    pub fn calls_per_round_trip(&self) -> f64 {
        if self.round_trips == 0 {
            0.0
        } else {
            self.tool_calls as f64 / self.round_trips as f64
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
    /// A token cap is configured but the provider returned a response without
    /// usage. The cap cannot be enforced against that request. Emitted once per
    /// operation — a provider that omits usage once omits it every time, and
    /// repeating the warning per round trip would bury the transcript.
    TokenUsageUnavailable,
}

impl BudgetWarning {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TokenUsageUnavailable => "token_usage_unavailable",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::TokenUsageUnavailable => {
                "the provider did not report token usage, so the token budget cannot be enforced \
                 for this operation; round-trip and active-time limits still apply"
            }
        }
    }
}

/// Resource limits applied to a single operation.
///
/// Every field is `NonZero` so a zero limit — which would mean "an operation
/// may not do anything" — is rejected at deserialization rather than at the
/// first provider call. That is what retired the old runtime `max_turns == 0`
/// configuration check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationBudget {
    #[serde(default = "default_max_round_trips")]
    pub max_round_trips: NonZeroUsize,
    #[serde(default = "default_max_active_secs")]
    pub max_active_secs: NonZeroU64,
    /// Opt-in. Provider usage reporting is not universal, so a defaulted token
    /// cap would silently be unenforceable against some providers while looking
    /// like a guarantee.
    #[serde(default)]
    pub max_total_tokens: Option<NonZeroU64>,
}

fn default_max_round_trips() -> NonZeroUsize {
    DEFAULT_MAX_ROUND_TRIPS
}

fn default_max_active_secs() -> NonZeroU64 {
    DEFAULT_MAX_ACTIVE_SECS
}

impl Default for OperationBudget {
    fn default() -> Self {
        Self {
            max_round_trips: default_max_round_trips(),
            max_active_secs: default_max_active_secs(),
            max_total_tokens: None,
        }
    }
}

impl OperationBudget {
    pub fn max_active_duration(&self) -> Duration {
        Duration::from_secs(self.max_active_secs.get())
    }

    /// The configured limit for `kind`, as the number reported in the
    /// exhaustion event. `TotalTokens` is only ever reported when a cap is
    /// configured, so an absent cap reads as zero rather than being an error
    /// path the caller must handle.
    pub fn limit_for(&self, kind: BudgetKind) -> u64 {
        match kind {
            BudgetKind::RoundTrips => self.max_round_trips.get() as u64,
            BudgetKind::ActiveTime => self.max_active_secs.get(),
            BudgetKind::TotalTokens => self.max_total_tokens.map_or(0, NonZeroU64::get),
        }
    }
}

/// Live accounting for one operation.
///
/// Owned by `run_loop` as a plain local rather than stored on `AgentState`,
/// because the counters are operation-local and explicitly *not* resumable: a
/// restart reconciles interrupted work and requires a new prompt, and that new
/// prompt correctly starts a new budget. Persisting them would restore a
/// half-spent budget onto a fresh operation.
///
/// The tracker only reports; `run_loop` decides. Keeping the terminal decision
/// out of here is what lets one exhaustion path handle every dimension.
#[derive(Debug)]
pub(super) struct OperationBudgetTracker {
    /// Snapshotted for the whole operation. An agent switch requested mid-turn
    /// is queued until a terminal boundary, so the budget an operation starts
    /// under is the budget it finishes under — a limit that changed underneath
    /// a running operation could retroactively make already-spent work illegal.
    budget: OperationBudget,
    round_trips: usize,
    tool_calls: usize,
    reported_input_tokens: u64,
    reported_output_tokens: u64,
    /// Active time already banked from completed active intervals.
    accumulated_active: Duration,
    /// When the current active interval began, or `None` while the FSM sits in
    /// a state that does not consume budget (`Idle`, `Faulted`,
    /// `AwaitingApproval`).
    active_since: Option<Instant>,
    token_usage_warned: bool,
}

impl OperationBudgetTracker {
    pub(super) fn new(budget: OperationBudget) -> Self {
        Self {
            budget,
            round_trips: 0,
            tool_calls: 0,
            reported_input_tokens: 0,
            reported_output_tokens: 0,
            accumulated_active: Duration::ZERO,
            active_since: None,
            token_usage_warned: false,
        }
    }

    pub(super) fn budget(&self) -> OperationBudget {
        self.budget
    }

    /// Whether another provider request fits in the round-trip budget.
    ///
    /// Asked *before* spawning a request, so the limit is a promise about
    /// requests actually sent: exactly `max_round_trips` are permitted, and the
    /// one that would exceed it is never dispatched.
    pub(super) fn has_round_trip_available(&self) -> bool {
        self.round_trips < self.budget.max_round_trips.get()
    }

    pub(super) fn record_round_trip(&mut self) {
        self.round_trips = self.round_trips.saturating_add(1);
    }

    pub(super) fn record_dispatched_calls(&mut self, count: usize) {
        self.tool_calls = self.tool_calls.saturating_add(count);
    }

    /// Fold one response's reported usage into the operation total.
    ///
    /// Returns a warning the first time usage is missing while a token cap is
    /// configured — once per operation, because a provider that omits usage
    /// omits it on every request and a per-round-trip warning would bury the
    /// transcript.
    pub(super) fn record_usage(&mut self, usage: Option<&TokenUsage>) -> Option<BudgetWarning> {
        match usage {
            Some(usage) => {
                self.reported_input_tokens = self
                    .reported_input_tokens
                    .saturating_add(u64::from(usage.input_tokens));
                self.reported_output_tokens = self
                    .reported_output_tokens
                    .saturating_add(u64::from(usage.output_tokens));
                None
            }
            None if self.budget.max_total_tokens.is_some() && !self.token_usage_warned => {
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
    /// treats identically: the operation is not currently consuming active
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
            round_trips: self.round_trips,
            active_millis: self
                .active_elapsed(now)
                .as_millis()
                .min(u128::from(u64::MAX)) as u64,
            tool_calls: self.tool_calls,
            reported_input_tokens: self.reported_input_tokens,
            reported_output_tokens: self.reported_output_tokens,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Deserialize)]
    struct Wrapper {
        #[serde(default)]
        budget: OperationBudget,
    }

    #[test]
    fn defaults_apply_when_the_table_is_absent() {
        let parsed: Wrapper = toml::from_str("").expect("empty table is valid");
        assert_eq!(parsed.budget, OperationBudget::default());
        assert_eq!(parsed.budget.max_round_trips, DEFAULT_MAX_ROUND_TRIPS);
        assert_eq!(parsed.budget.max_active_secs, DEFAULT_MAX_ACTIVE_SECS);
        assert!(parsed.budget.max_total_tokens.is_none());
    }

    /// A partial table must override only what it names. Without per-field
    /// serde defaults this fails with "missing field", which would force every
    /// user overriding one dimension to restate all three.
    #[test]
    fn a_partial_table_overrides_only_the_named_field() {
        let parsed: Wrapper =
            toml::from_str("[budget]\nmax_round_trips = 12\n").expect("partial table is valid");
        assert_eq!(parsed.budget.max_round_trips.get(), 12);
        assert_eq!(parsed.budget.max_active_secs, DEFAULT_MAX_ACTIVE_SECS);
        assert!(parsed.budget.max_total_tokens.is_none());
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
    fn every_zero_limit_is_rejected() {
        for field in ["max_round_trips", "max_active_secs", "max_total_tokens"] {
            let toml = format!("[budget]\n{field} = 0\n");
            let error = toml::from_str::<Wrapper>(&toml)
                .expect_err("zero must not deserialize into a NonZero limit");
            assert!(
                error.to_string().contains("zero"),
                "{field}: expected a nonzero complaint, got: {error}"
            );
        }
    }

    #[test]
    fn limit_for_reports_the_configured_number() {
        let budget = OperationBudget {
            max_round_trips: NonZeroUsize::new(7).unwrap(),
            max_active_secs: NonZeroU64::new(60).unwrap(),
            max_total_tokens: NonZeroU64::new(500),
        };
        assert_eq!(budget.limit_for(BudgetKind::RoundTrips), 7);
        assert_eq!(budget.limit_for(BudgetKind::ActiveTime), 60);
        assert_eq!(budget.limit_for(BudgetKind::TotalTokens), 500);
        assert_eq!(budget.max_active_duration(), Duration::from_secs(60));
    }

    /// A budget large enough to overflow the monotonic clock is unreachable,
    /// not imminent. Clamping the overflow to *now* used to turn the largest
    /// expressible `max_active_secs` into immediate exhaustion — the exact
    /// opposite of what the number asks for.
    #[tokio::test]
    async fn an_unrepresentable_active_limit_arms_no_deadline() {
        let mut tracker = OperationBudgetTracker::new(OperationBudget {
            max_active_secs: NonZeroU64::MAX,
            ..OperationBudget::default()
        });
        let now = Instant::now();
        tracker.set_active(true, now);

        assert!(
            tracker.active_deadline().is_none(),
            "an unreachable deadline must arm no timer rather than fire at once"
        );
        // The operation is still charged for the time it spends, so the usage
        // report stays truthful even with no deadline to hit.
        assert!(tracker.active_elapsed(now) < Duration::from_secs(1));
    }

    /// The ordinary case, for contrast: a representable limit does arm a
    /// deadline, and only while the operation is active.
    #[tokio::test]
    async fn a_representable_active_limit_arms_a_deadline_only_while_active() {
        let mut tracker = OperationBudgetTracker::new(OperationBudget {
            max_active_secs: NonZeroU64::new(60).unwrap(),
            ..OperationBudget::default()
        });
        assert!(
            tracker.active_deadline().is_none(),
            "an idle operation must not be on a clock"
        );

        let start = Instant::now();
        tracker.set_active(true, start);
        let deadline = tracker
            .active_deadline()
            .expect("an active operation is timed");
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
            .expect("resumed operations are timed");
        assert_eq!(deadline, resumed + Duration::from_secs(50));
    }

    #[test]
    fn usage_ratios_survive_the_degenerate_cases() {
        let empty = BudgetUsage::default();
        assert_eq!(empty.calls_per_round_trip(), 0.0);
        assert_eq!(empty.reported_total_tokens(), 0);

        let saturating = BudgetUsage {
            reported_input_tokens: u64::MAX,
            reported_output_tokens: 1,
            ..BudgetUsage::default()
        };
        assert_eq!(saturating.reported_total_tokens(), u64::MAX);
    }
}
