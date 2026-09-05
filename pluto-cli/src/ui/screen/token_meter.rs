//! `TokenMeter` — the session's token accounting: how full the model's
//! context window is, the cumulative spend, and the configured ceiling the
//! status line divides by.

/// Default context window (tokens) used when no configured limit is supplied.
pub const DEFAULT_CONTEXT_LIMIT: u32 = 200_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TokenMeter {
    /// Prompt tokens of the most recent call — how full the model's context
    /// window currently is. Distinct from `input_tokens`, which totals the
    /// session's spend.
    context_tokens: u64,
    input_tokens: u64,
    output_tokens: u64,
    context_limit: u32,
}

impl TokenMeter {
    pub(crate) fn new() -> Self {
        Self {
            context_tokens: 0,
            input_tokens: 0,
            output_tokens: 0,
            context_limit: DEFAULT_CONTEXT_LIMIT,
        }
    }

    pub(crate) fn context_tokens(&self) -> u64 {
        self.context_tokens
    }

    pub(crate) fn input_tokens(&self) -> u64 {
        self.input_tokens
    }

    pub(crate) fn output_tokens(&self) -> u64 {
        self.output_tokens
    }

    pub(crate) fn context_limit(&self) -> u32 {
        self.context_limit
    }

    /// Fold one call's usage into the meter: the context window reflects the
    /// latest prompt size, while the spend totals accumulate.
    pub(crate) fn record_usage(&mut self, input_tokens: u64, output_tokens: u64) {
        self.context_tokens = input_tokens;
        self.input_tokens = self.input_tokens.saturating_add(input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(output_tokens);
    }

    pub(crate) fn set_input_tokens(&mut self, tokens: u64) {
        self.input_tokens = tokens;
    }

    /// Set the meter's denominator, resolved at bootstrap from config or from
    /// what the provider reports. A bootstrap-time write like `apply_config`,
    /// never a reducer transition. Zero is ignored: a meter divided by nothing
    /// reports every session as full.
    pub(crate) fn set_context_limit(&mut self, tokens: u32) {
        if tokens > 0 {
            self.context_limit = tokens;
        }
    }

    #[cfg(test)]
    pub(crate) fn set_output_tokens(&mut self, tokens: u64) {
        self.output_tokens = tokens;
    }

    #[cfg(test)]
    pub(crate) fn set_context_tokens(&mut self, tokens: u64) {
        self.context_tokens = tokens;
    }
}
