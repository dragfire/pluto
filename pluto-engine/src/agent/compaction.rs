//! Summarizing context compaction.
//!
//! The summary contract, validation, retry policy, and model adapter. The
//! runner selects the provider and owns budget accounting and persistence;
//! tests replace the provider at the existing `LlmProvider` seam.

use std::{sync::Arc, time::Duration};

use futures::StreamExt;

use crate::history::{Message, Role};
use crate::providers::{
    LlmProvider, LlmRequestOptions, ProviderError, ProviderTimeoutPhase, StopReason, StreamEvent,
    TokenUsage,
};

/// Entries at the newest end that no summary may describe.
///
/// The working set is what the model is reaching for right now, and prose about
/// a file it is mid-edit on is worse than the transcript it replaces. It also
/// keeps a boundary from chasing the tail: without it, every compaction would
/// summarize the turn that triggered it.
pub const KEEP_RECENT_ENTRIES: usize = 12;

/// Share of the history budget at which summarization starts, as a percentage.
///
/// Below 100 on purpose. At the point the request no longer fits there is no
/// headroom left to spend on a model call, and the only thing that can run is
/// the trim this exists to avoid.
pub const COMPACTION_THRESHOLD_PERCENT: usize = 70;

/// Share of the budget a compaction must reclaim to count as effective.
pub const MIN_RECLAIM_PERCENT: usize = 25;

/// Consecutive failures after which a session stops attempting summarization.
pub const MAX_CONSECUTIVE_FAILURES: u32 = 3;

/// Ceiling on the summary itself.
///
/// Bounded because the summary is replayed on every subsequent request: a
/// summary that grows without limit becomes the context pressure it was
/// published to relieve.
pub const SUMMARY_MAX_OUTPUT_TOKENS: u32 = 2_048;

/// Smallest history budget summarization is attempted against.
///
/// A checkpoint bounded at [`SUMMARY_MAX_OUTPUT_TOKENS`] is roughly
/// `SUMMARY_MAX_OUTPUT_TOKENS * BYTES_PER_TOKEN` bytes of prose that every
/// later request replays. Against a budget only a little larger, the summary
/// *is* the request: it leaves no room for the live tail and the next assembly
/// is over the threshold again immediately. Four times the maximum summary
/// keeps a checkpoint to at most a quarter of the budget, which is the same
/// share `RETAINED_TOOL_RESULT_BUDGET_SHARE` allows the retained working set.
///
/// Below this, trimming is not a worse option — it is the only one that can
/// actually reclaim anything.
pub const MIN_BUDGET_FOR_SUMMARY_BYTES: usize =
    SUMMARY_MAX_OUTPUT_TOKENS as usize * crate::context::BYTES_PER_TOKEN * 4;

/// Shortest summary worth committing, in bytes.
///
/// A model that answers "Done." has produced a syntactically fine response and
/// a useless checkpoint. The floor is low because the real guard is
/// [`StopReason`]; this one catches the empty-ish answer that still terminates
/// cleanly.
pub const SUMMARY_MIN_BYTES: usize = 200;

const SUMMARY_OVERALL_TIMEOUT_FACTOR: u32 = 3;

/// What the summarizer is asked to preserve.
///
/// Ordered by what a resumed turn needs first. "Omit what can be re-derived" is
/// the load-bearing instruction: file contents are re-readable and the
/// reasoning about them is not, so a summary that spends its budget quoting
/// code has thrown away the only part that was irreplaceable.
pub const SUMMARY_SYSTEM_PROMPT: &str = "\
You are compacting a software-engineering session so it can continue in a \
smaller context window. Rewrite the conversation below as a dense briefing for \
the assistant that will carry the work on. Write plain prose under short \
headings, in the third person, addressed to whoever resumes the task.

Preserve, in this order:
1. THE TASK — what the user asked for, in their terms.
2. CONSTRAINTS — every instruction, preference, prohibition and correction the \
   user gave, quoted where the wording matters.
3. DECISIONS — what was chosen, and the reason, including approaches tried and \
   rejected.
4. COMPLETED WORK — what was actually changed, with exact file paths.
5. VERIFICATION — what was run, and its result. Say if something was never run.
6. UNRESOLVED — known failures, open questions, and anything left half-done.
7. RELEVANT PATHS — files and directories the work touched or depends on.
8. NEXT STEPS — the immediate next actions.

Omit anything re-derivable: file contents, command output, directory listings. \
Those can be read again. The reasoning about them cannot, so that is what this \
briefing is for. Never invent a fact that is not in the conversation; if \
something is unknown, write that it is unknown. Do not address the user and do \
not offer to continue.";

/// One conversation span handed to a compactor.
#[derive(Debug, Clone)]
pub struct CompactionRequest {
    /// Stable identity shared with regular model requests from this session.
    pub session_id: String,
    /// The messages being summarized, oldest first.
    pub covered: Vec<Message>,
}

/// What a compactor produced.
#[derive(Debug, Clone)]
pub struct CompactionOutcome {
    pub summary: String,
    /// Why the model stopped, which is what tells a truncated summary from a
    /// complete one. `StopReason::MaxTokens` is a terminal result and not an
    /// error, so without this a cut-off summary arrives looking finished.
    pub stop_reason: StopReason,
    pub usage: Option<TokenUsage>,
    pub requested_tools: bool,
}

/// Why a summary cannot become a checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SummaryRejection {
    Empty,
    Truncated,
    DidNotFinish,
    RequestedTools,
    TooShort { bytes: usize, minimum: usize },
}

impl SummaryRejection {
    pub fn detail(&self) -> String {
        match self {
            Self::Empty => "the model returned no text".to_string(),
            Self::Truncated => "the model hit its output limit before finishing".to_string(),
            Self::DidNotFinish => "the model did not finish a normal summary response".to_string(),
            Self::RequestedTools => {
                "the model returned tool calls instead of a summary".to_string()
            }
            Self::TooShort { bytes, minimum } => {
                format!("{bytes} bytes is below the {minimum}-byte minimum")
            }
        }
    }
}

impl CompactionOutcome {
    /// The summary, if it is fit to persist.
    ///
    /// Runs before anything is written and before any byte count is taken.
    /// Reclaimed bytes cannot stand in for this: a truncated summary reclaims
    /// the most of all, by saying the least.
    pub fn validate(&self) -> std::result::Result<&str, SummaryRejection> {
        let summary = self.summary.trim();
        if summary.is_empty() {
            return Err(SummaryRejection::Empty);
        }
        if self.requested_tools || self.stop_reason == StopReason::ToolCalls {
            return Err(SummaryRejection::RequestedTools);
        }
        match self.stop_reason {
            StopReason::EndTurn => {}
            StopReason::MaxTokens => return Err(SummaryRejection::Truncated),
            StopReason::ToolCalls => return Err(SummaryRejection::RequestedTools),
            StopReason::Error => return Err(SummaryRejection::DidNotFinish),
        }
        if summary.len() < SUMMARY_MIN_BYTES {
            return Err(SummaryRejection::TooShort {
                bytes: summary.len(),
                minimum: SUMMARY_MIN_BYTES,
            });
        }
        Ok(summary)
    }
}

/// The one implementation: ask the session's own model.
///
/// Substitution for tests happens at the provider, not here — `LlmProvider` is
/// already the seam the mock-model harness replaces, and a second seam over the
/// top of it would be an extension point with nothing selecting it.
#[derive(Debug)]
pub struct ModelCompactor {
    provider: Arc<dyn LlmProvider>,
    reasoning_effort: Option<crate::config::ReasoningEffort>,
    model_silence_timeout: Duration,
}

impl ModelCompactor {
    /// Uses the provider's lowest supported reasoning effort and bounds output
    /// to the available summary contract.
    pub fn new(provider: Arc<dyn LlmProvider>, model_silence_timeout: Duration) -> Self {
        let reasoning_effort = provider.summary_reasoning_effort();
        Self {
            provider,
            reasoning_effort,
            model_silence_timeout,
        }
    }
}

impl ModelCompactor {
    pub(crate) async fn compact(
        &self,
        request: CompactionRequest,
    ) -> crate::agent::Result<CompactionOutcome> {
        let overall_timeout = self
            .model_silence_timeout
            .saturating_mul(SUMMARY_OVERALL_TIMEOUT_FACTOR);
        tokio::time::timeout(overall_timeout, self.compact_until_deadline(request))
            .await
            .map_err(|_| ProviderError::TimedOut {
                provider: self.provider.name().to_string(),
                phase: ProviderTimeoutPhase::OverallResponse,
                timeout: overall_timeout,
            })?
    }

    async fn compact_until_deadline(
        &self,
        request: CompactionRequest,
    ) -> crate::agent::Result<CompactionOutcome> {
        let mut messages = Vec::with_capacity(request.covered.len() + 1);
        messages.push(Message {
            role: Role::System,
            content: SUMMARY_SYSTEM_PROMPT.to_string(),
            tool_call_id: None,
            tool_calls: Vec::new(),
            reasoning: None,
            tool_status: None,
        });
        messages.extend(request.covered);

        // No tool schemas: the summarizer must produce prose, and offering it
        // tools invites a tool call this code path has nowhere to dispatch.
        let mut stream = tokio::time::timeout(
            self.model_silence_timeout,
            self.provider.stream(
                &messages,
                &[],
                LlmRequestOptions {
                    reasoning_effort: self.reasoning_effort,
                    max_output_tokens: Some(SUMMARY_MAX_OUTPUT_TOKENS),
                    conversation_id: Some(request.session_id.clone()),
                },
            ),
        )
        .await
        .map_err(|_| ProviderError::TimedOut {
            provider: self.provider.name().to_string(),
            phase: ProviderTimeoutPhase::InitialResponse,
            timeout: self.model_silence_timeout,
        })??;

        let mut summary = String::new();
        // `EndTurn` is not assumed. A provider that closes without a `Done`
        // leaves this at `Error`, which the validity gate rejects — the same
        // treatment a truncated summary gets, because neither is a summary
        // anyone should build a checkpoint on.
        let mut stop_reason = StopReason::Error;
        let mut usage = None;
        let mut requested_tools = false;
        loop {
            let next = tokio::time::timeout(self.model_silence_timeout, stream.next())
                .await
                .map_err(|_| ProviderError::TimedOut {
                    provider: self.provider.name().to_string(),
                    phase: ProviderTimeoutPhase::StreamInactivity,
                    timeout: self.model_silence_timeout,
                })?;
            let Some(event) = next else {
                break;
            };
            match event? {
                StreamEvent::TextChunk(chunk) => summary.push_str(&chunk),
                // Reasoning is not the summary. A thinking model's chain of
                // thought about how to summarize is exactly the kind of bulk
                // this checkpoint exists to remove.
                StreamEvent::ReasoningChunk(_) | StreamEvent::ToolCallDraft(_) => {}
                StreamEvent::ToolCalls(_) => requested_tools = true,
                StreamEvent::Done {
                    stop_reason: reason,
                    usage: reported,
                } => {
                    stop_reason = reason;
                    usage = reported;
                    break;
                }
                StreamEvent::Error(error) => return Err(error.into()),
            }
        }

        Ok(CompactionOutcome {
            summary,
            stop_reason,
            usage,
            requested_tools,
        })
    }
}

/// Retry state for one session.
///
/// Exists because the obvious implementation retries on every request: a
/// failure at the threshold falls back to trimming, trimming does nothing below
/// 100% of the budget, and the next assembly is still above the threshold. The
/// gap is measured in durable history bytes rather than attempts so that a
/// session which has stopped growing stops trying, and one that is still
/// growing eventually tries again.
#[derive(Debug, Clone, Default)]
pub struct CompactionRetry {
    consecutive_failures: u32,
    /// History size at the last failed attempt, and the growth required before
    /// another is made.
    suppressed_until_bytes: Option<usize>,
    abandoned_notice_reported: bool,
}

impl CompactionRetry {
    /// Whether an attempt may be made at the current history size.
    pub fn may_attempt(&self, history_bytes: usize) -> bool {
        if self.consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
            return false;
        }
        self.suppressed_until_bytes
            .is_none_or(|threshold| history_bytes >= threshold)
    }

    /// Whether summarization has been given up on for this session.
    pub fn abandoned(&self) -> bool {
        self.consecutive_failures >= MAX_CONSECUTIVE_FAILURES
    }

    /// Claim the one user-facing notice that summarization was abandoned.
    pub fn take_abandoned_notice(&mut self) -> bool {
        if !self.abandoned() || self.abandoned_notice_reported {
            return false;
        }
        self.abandoned_notice_reported = true;
        true
    }

    /// Record a failure and widen the gap before the next attempt.
    ///
    /// The gap doubles per consecutive failure and is capped at half the
    /// budget, which is also the chunk the trim path reclaims in — past that,
    /// suppression outlives the pressure it was suppressing.
    pub fn record_failure(&mut self, history_bytes: usize, budget: usize) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.suppress_until_growth(history_bytes, budget, self.consecutive_failures);
    }

    /// Defer without spending a failure attempt when no model request ran.
    pub fn record_deferred(&mut self, history_bytes: usize, budget: usize) {
        self.suppress_until_growth(history_bytes, budget, self.consecutive_failures);
    }

    /// Record a valid checkpoint that fell short of the relief target.
    ///
    /// A valid result breaks a run of provider or validation failures, while
    /// the ordinary first-failure growth gap prevents marginal checkpoints
    /// from being requested again on the next turn.
    pub fn record_ineffective(&mut self, history_bytes: usize, budget: usize) {
        self.consecutive_failures = 0;
        self.suppress_until_growth(history_bytes, budget, 0);
    }

    /// Apply a terminal abandonment without counting it as another failure.
    pub fn record_abandoned(&mut self) {
        self.consecutive_failures = MAX_CONSECUTIVE_FAILURES;
        self.suppressed_until_bytes = None;
    }

    fn suppress_until_growth(&mut self, history_bytes: usize, budget: usize, failures: u32) {
        let gap = (budget / 8)
            .saturating_mul(1usize << failures.saturating_sub(1).min(3))
            .min(budget / 2)
            .max(1);
        self.suppressed_until_bytes = Some(history_bytes.saturating_add(gap));
    }

    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.suppressed_until_bytes = None;
    }
}

/// The byte ceiling at which summarization starts for a given budget.
pub fn compaction_threshold_bytes(budget: usize) -> usize {
    budget / 100 * COMPACTION_THRESHOLD_PERCENT
}

/// The bytes a compaction must reclaim to count as effective.
pub fn min_reclaim_bytes(budget: usize) -> usize {
    budget / 100 * MIN_RECLAIM_PERCENT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct DropProbe(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[derive(Debug, Clone, Copy)]
    enum StreamBehavior {
        Periodic,
        SlowComplete,
        Silent,
    }

    #[derive(Debug)]
    struct DeadlineProvider {
        behavior: StreamBehavior,
        dropped_streams: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl crate::registry::Named for DeadlineProvider {
        fn name(&self) -> &'static str {
            "deadline-provider"
        }
    }

    #[async_trait::async_trait]
    impl LlmProvider for DeadlineProvider {
        async fn stream(
            &self,
            _history: &[Message],
            _tools: &[serde_json::Value],
            _options: LlmRequestOptions,
        ) -> std::result::Result<crate::providers::TokenStream, ProviderError> {
            let behavior = self.behavior;
            let dropped_streams = self.dropped_streams.clone();
            Ok(Box::pin(async_stream::stream! {
                let _drop_probe = DropProbe(dropped_streams);
                match behavior {
                    StreamBehavior::Periodic => loop {
                        tokio::time::sleep(Duration::from_millis(900)).await;
                        yield Ok(StreamEvent::TextChunk("x".repeat(100)));
                    },
                    StreamBehavior::SlowComplete => {
                        tokio::time::sleep(Duration::from_millis(900)).await;
                        yield Ok(StreamEvent::TextChunk("x".repeat(100)));
                        tokio::time::sleep(Duration::from_millis(900)).await;
                        yield Ok(StreamEvent::TextChunk("y".repeat(100)));
                        tokio::time::sleep(Duration::from_millis(900)).await;
                        yield Ok(StreamEvent::Done {
                            stop_reason: StopReason::EndTurn,
                            usage: None,
                        });
                    }
                    StreamBehavior::Silent => std::future::pending::<()>().await,
                }
            }))
        }
    }

    fn deadline_compactor(
        behavior: StreamBehavior,
    ) -> (
        ModelCompactor,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let dropped_streams = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider = std::sync::Arc::new(DeadlineProvider {
            behavior,
            dropped_streams: dropped_streams.clone(),
        });
        (
            ModelCompactor::new(provider, Duration::from_secs(1)),
            dropped_streams,
        )
    }

    fn request() -> CompactionRequest {
        CompactionRequest {
            session_id: "deadline-test".to_string(),
            covered: Vec::new(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_overall_deadline_drops_a_periodic_stream_at_three_silence_intervals() {
        let (compactor, dropped_streams) = deadline_compactor(StreamBehavior::Periodic);
        let started = tokio::time::Instant::now();
        let error = tokio::time::timeout(Duration::from_secs(5), compactor.compact(request()))
            .await
            .expect("the compaction deadline should finish before the test guard")
            .unwrap_err();

        assert_eq!(started.elapsed(), Duration::from_secs(3));
        assert_eq!(
            dropped_streams.load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        assert!(error.to_string().contains("finish the whole response"));
        let crate::agent::AgentError::Provider(ProviderError::TimedOut { phase, timeout, .. }) =
            error
        else {
            panic!("expected provider timeout, got {error:?}");
        };
        assert_eq!(phase, ProviderTimeoutPhase::OverallResponse);
        assert_eq!(timeout, Duration::from_secs(3));
        assert!(
            !ProviderError::TimedOut {
                provider: "deadline-provider".to_string(),
                phase,
                timeout,
            }
            .is_retryable()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_summary_finishing_before_the_overall_deadline_succeeds() {
        let (compactor, dropped_streams) = deadline_compactor(StreamBehavior::SlowComplete);
        let started = tokio::time::Instant::now();
        let outcome = compactor.compact(request()).await.unwrap();

        assert_eq!(started.elapsed(), Duration::from_millis(2_700));
        assert_eq!(outcome.summary.len(), SUMMARY_MIN_BYTES);
        assert_eq!(outcome.stop_reason, StopReason::EndTurn);
        assert_eq!(
            dropped_streams.load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stream_silence_keeps_its_existing_timeout_phase() {
        let (compactor, dropped_streams) = deadline_compactor(StreamBehavior::Silent);
        let started = tokio::time::Instant::now();
        let error = compactor.compact(request()).await.unwrap_err();

        assert_eq!(started.elapsed(), Duration::from_secs(1));
        assert_eq!(
            dropped_streams.load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        assert!(matches!(
            error,
            crate::agent::AgentError::Provider(ProviderError::TimedOut {
                phase: ProviderTimeoutPhase::StreamInactivity,
                timeout,
                ..
            }) if timeout == Duration::from_secs(1)
        ));
        assert!(error.to_string().contains("continue responding"));
    }

    fn outcome(summary: &str, stop_reason: StopReason) -> CompactionOutcome {
        CompactionOutcome {
            summary: summary.to_string(),
            stop_reason,
            usage: None,
            requested_tools: false,
        }
    }

    fn long_summary() -> String {
        format!("## THE TASK\n{}", "the user asked for a fix. ".repeat(20))
    }

    #[test]
    fn an_empty_summary_is_rejected() {
        assert_eq!(
            outcome("   \n ", StopReason::EndTurn).validate(),
            Err(SummaryRejection::Empty)
        );
    }

    /// A truncated summary stops with `MaxTokens`, which sits beside `EndTurn`
    /// as a terminal result rather than an error. Length alone cannot catch it:
    /// this one is long enough to pass every byte check and to reclaim the most
    /// of any summary, because it was cut off before it finished.
    #[test]
    fn a_truncated_summary_is_rejected_however_long_it_is() {
        let long = long_summary();
        assert!(long.len() > SUMMARY_MIN_BYTES);
        assert_eq!(
            outcome(&long, StopReason::MaxTokens).validate(),
            Err(SummaryRejection::Truncated)
        );
        assert_eq!(
            outcome(&long, StopReason::EndTurn).validate(),
            Ok(long.trim())
        );
    }

    #[test]
    fn only_a_normal_end_turn_without_tool_calls_is_accepted() {
        let long = long_summary();
        assert_eq!(
            outcome(&long, StopReason::Error).validate(),
            Err(SummaryRejection::DidNotFinish)
        );
        assert_eq!(
            outcome(&long, StopReason::ToolCalls).validate(),
            Err(SummaryRejection::RequestedTools)
        );
        let mut with_tool_calls = outcome(&long, StopReason::EndTurn);
        with_tool_calls.requested_tools = true;
        assert_eq!(
            with_tool_calls.validate(),
            Err(SummaryRejection::RequestedTools)
        );
    }

    #[test]
    fn a_summary_shorter_than_the_floor_is_rejected() {
        assert_eq!(
            outcome("Done.", StopReason::EndTurn).validate(),
            Err(SummaryRejection::TooShort {
                bytes: 5,
                minimum: SUMMARY_MIN_BYTES,
            })
        );
    }

    /// The defect this guards is a retry on every assembled request: a failure
    /// leaves history above the threshold, so without a growth gap the next
    /// request attempts summarization again immediately.
    #[test]
    fn a_failure_suppresses_attempts_until_history_grows() {
        let budget = 800_000;
        let mut retry = CompactionRetry::default();
        assert!(retry.may_attempt(600_000));

        retry.record_failure(600_000, budget);
        assert!(
            !retry.may_attempt(600_000),
            "an attempt repeated at the size it just failed at"
        );
        assert!(!retry.may_attempt(650_000));
        assert!(retry.may_attempt(700_000), "{retry:?}");
    }

    #[test]
    fn the_suppression_gap_widens_with_each_failure() {
        let budget = 800_000;
        let mut retry = CompactionRetry::default();
        retry.record_failure(0, budget);
        let first = retry.suppressed_until_bytes.expect("suppressed");
        retry.record_failure(0, budget);
        let second = retry.suppressed_until_bytes.expect("suppressed");
        assert!(second > first, "{first} then {second}");
    }

    #[test]
    fn repeated_failures_abandon_summarization_for_the_session() {
        let mut retry = CompactionRetry::default();
        for _ in 0..MAX_CONSECUTIVE_FAILURES {
            retry.record_failure(0, 800_000);
        }
        assert!(retry.abandoned());
        assert!(
            !retry.may_attempt(usize::MAX),
            "an abandoned session must not attempt again at any history size"
        );
        assert!(retry.take_abandoned_notice());
        assert!(!retry.take_abandoned_notice());
    }

    #[test]
    fn terminal_abandonment_sets_state_without_an_extra_failure() {
        let mut retry = CompactionRetry::default();
        retry.record_failure(10, 100_000);
        retry.record_abandoned();

        assert!(retry.abandoned());
        assert!(!retry.may_attempt(usize::MAX));
        assert!(retry.take_abandoned_notice());
        assert!(!retry.take_abandoned_notice());
    }

    #[test]
    fn deferred_boundary_checks_do_not_spend_failure_attempts() {
        let mut retry = CompactionRetry::default();
        for _ in 0..MAX_CONSECUTIVE_FAILURES {
            retry.record_deferred(100, 800_000);
            assert!(!retry.abandoned());
        }
        assert!(!retry.may_attempt(100));
        assert!(!retry.may_attempt(100_099));
        assert!(retry.may_attempt(100_100));
    }

    #[test]
    fn a_success_clears_both_the_gap_and_the_failure_count() {
        let mut retry = CompactionRetry::default();
        retry.record_failure(100, 800_000);
        retry.record_success();
        assert!(retry.may_attempt(0));
        assert!(!retry.abandoned());
    }

    #[test]
    fn an_ineffective_checkpoint_breaks_failure_streak_but_keeps_a_growth_gap() {
        let budget = 800_000;
        let mut retry = CompactionRetry::default();
        retry.record_failure(100_000, budget);
        retry.record_ineffective(200_000, budget);
        retry.record_failure(300_000, budget);

        assert!(!retry.abandoned());
        assert!(!retry.may_attempt(300_000));
        assert!(!retry.may_attempt(399_999));
        assert!(retry.may_attempt(400_000));

        retry.record_ineffective(400_000, budget);
        assert!(!retry.abandoned());
        assert!(!retry.may_attempt(499_999));
        assert!(retry.may_attempt(500_000));

        retry.record_ineffective(500_000, budget);
        assert!(!retry.abandoned());
        assert!(!retry.may_attempt(599_999));
        assert!(retry.may_attempt(600_000));
    }

    #[test]
    fn the_growth_gap_is_satisfied_at_its_exact_byte_boundary() {
        let mut retry = CompactionRetry::default();
        retry.record_ineffective(100_000, 800_000);
        assert_eq!(retry.suppressed_until_bytes, Some(200_000));
        assert!(retry.may_attempt(200_000));
    }

    #[test]
    fn the_threshold_leaves_headroom_below_the_budget() {
        let budget = 1_000_000;
        assert!(compaction_threshold_bytes(budget) < budget);
        assert!(min_reclaim_bytes(budget) > 0);
    }
}
