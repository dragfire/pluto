//! Running prompt-cache figures over a session's main-agent model requests.
//! The caller decides which requests belong: subagent, summarization and other
//! auxiliary usage must not be recorded here.

/// Cached share of the input tokens of one or more requests that reported it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheHit {
    pub cached_tokens: u64,
    pub input_tokens: u64,
}

impl CacheHit {
    fn of(cached_tokens: u64, input_tokens: u64) -> Option<Self> {
        (input_tokens > 0).then_some(Self {
            cached_tokens,
            input_tokens,
        })
    }

    /// Rounded down, so 100 means every input token was cached.
    pub fn percent(self) -> u64 {
        let percent = u128::from(self.cached_tokens) * 100 / u128::from(self.input_tokens.max(1));
        u64::try_from(percent).unwrap_or(u64::MAX)
    }
}

/// Token sums cover only requests that reported a cached-token count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheUsageSummary {
    reported_requests: u64,
    unreported_requests: u64,
    input_tokens: u64,
    cached_tokens: u64,
    cache_write_tokens: u64,
    last: Option<CacheHit>,
}

impl CacheUsageSummary {
    /// Record one finished request. `cached_tokens` is `None` when the
    /// provider reported no count; a count above `input_tokens` is clamped.
    pub fn record(
        &mut self,
        input_tokens: u64,
        cached_tokens: Option<u64>,
        cache_write_tokens: u64,
    ) {
        let Some(cached_tokens) = cached_tokens else {
            self.record_unreported();
            return;
        };
        let cached_tokens = cached_tokens.min(input_tokens);
        self.reported_requests = self.reported_requests.saturating_add(1);
        self.input_tokens = self.input_tokens.saturating_add(input_tokens);
        self.cached_tokens = self.cached_tokens.saturating_add(cached_tokens);
        self.cache_write_tokens = self.cache_write_tokens.saturating_add(cache_write_tokens);
        self.last = CacheHit::of(cached_tokens, input_tokens);
    }

    /// Record one finished request that carried no cache figures at all.
    pub fn record_unreported(&mut self) {
        self.unreported_requests = self.unreported_requests.saturating_add(1);
        self.last = None;
    }

    pub fn requests(&self) -> u64 {
        self.reported_requests
            .saturating_add(self.unreported_requests)
    }

    pub fn reported_requests(&self) -> u64 {
        self.reported_requests
    }

    pub fn unreported_requests(&self) -> u64 {
        self.unreported_requests
    }

    pub fn input_tokens(&self) -> u64 {
        self.input_tokens
    }

    pub fn cached_tokens(&self) -> u64 {
        self.cached_tokens
    }

    pub fn cache_write_tokens(&self) -> u64 {
        self.cache_write_tokens
    }

    /// Token-weighted over every reported request. `None` without reported
    /// input.
    pub fn hit(&self) -> Option<CacheHit> {
        CacheHit::of(self.cached_tokens, self.input_tokens)
    }

    /// The latest request's own figures; `None` if it reported none.
    pub fn last_hit(&self) -> Option<CacheHit> {
        self.last
    }
}

#[cfg(test)]
mod tests {
    use super::{CacheHit, CacheUsageSummary};

    #[test]
    fn the_rate_is_weighted_by_tokens_over_reported_requests_only() {
        let mut summary = CacheUsageSummary::default();
        summary.record(100, Some(80), 7);
        summary.record(1_000, None, 500);
        summary.record(100, Some(0), 3);

        assert_eq!(summary.hit().map(CacheHit::percent), Some(40));
        assert_eq!(summary.input_tokens(), 200);
        assert_eq!(summary.cached_tokens(), 80);
        assert_eq!(summary.cache_write_tokens(), 10);
        assert_eq!(summary.reported_requests(), 2);
        assert_eq!(summary.unreported_requests(), 1);
        assert_eq!(summary.requests(), 3);
        assert_eq!(summary.last_hit().map(CacheHit::percent), Some(0));
    }

    #[test]
    fn missing_counts_give_no_rate() {
        let mut summary = CacheUsageSummary::default();
        summary.record(100, None, 0);
        summary.record_unreported();

        assert_eq!(summary.hit(), None);
        assert_eq!(summary.last_hit(), None);
        assert_eq!(summary.reported_requests(), 0);
        assert_eq!(summary.unreported_requests(), 2);
    }

    #[test]
    fn zero_input_is_reported_without_a_rate() {
        let mut summary = CacheUsageSummary::default();
        summary.record(0, Some(0), 0);

        assert_eq!(summary.reported_requests(), 1);
        assert_eq!(summary.hit(), None);
        assert_eq!(summary.last_hit(), None);
    }

    #[test]
    fn an_unreported_request_replaces_the_last_figures() {
        let mut summary = CacheUsageSummary::default();
        summary.record(100, Some(50), 0);
        summary.record_unreported();

        assert_eq!(summary.last_hit(), None);
        assert_eq!(summary.hit().map(CacheHit::percent), Some(50));
    }

    #[test]
    fn a_cached_count_above_the_input_is_clamped_per_request() {
        let mut summary = CacheUsageSummary::default();
        summary.record(100, Some(900), 0);
        assert_eq!(summary.last_hit().map(CacheHit::percent), Some(100));

        summary.record(900, Some(0), 0);
        assert_eq!(summary.cached_tokens(), 100);
        assert_eq!(summary.hit().map(CacheHit::percent), Some(10));
    }

    #[test]
    fn a_partial_hit_is_never_rounded_up_to_full() {
        let hit = CacheHit {
            cached_tokens: 999,
            input_tokens: 1_000,
        };
        assert_eq!(hit.percent(), 99);
    }

    #[test]
    fn sums_saturate() {
        let mut summary = CacheUsageSummary::default();
        summary.record(u64::MAX, Some(u64::MAX), u64::MAX);
        summary.record(u64::MAX, Some(u64::MAX), u64::MAX);

        assert_eq!(summary.input_tokens(), u64::MAX);
        assert_eq!(summary.cached_tokens(), u64::MAX);
        assert_eq!(summary.cache_write_tokens(), u64::MAX);
        assert_eq!(summary.hit().map(CacheHit::percent), Some(100));
    }
}
