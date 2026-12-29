//! The latest engine-owned context-sizing snapshot, its live compaction state,
//! and the session's prompt-cache figures. The UI displays the sizing decision;
//! it never re-derives it.

use pluto_engine::agent::{CacheHit, CacheUsageSummary, ContextBudgetSource, ContextSnapshot};
use pluto_engine::config::CompactionMode;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ContextState {
    snapshot: Option<ContextSnapshot>,
    /// A command changes the active mode before the next sizing snapshot
    /// arrives. Keep that current choice visible without rewriting the older
    /// snapshot that `/context` reports.
    mode_override: Option<CompactionMode>,
    compacting: bool,
    /// Outlives a model or agent switch; a session change builds a new screen.
    cache: CacheUsageSummary,
}

impl ContextState {
    pub(crate) fn cache_mut(&mut self) -> &mut CacheUsageSummary {
        &mut self.cache
    }

    pub(crate) fn snapshot(&self) -> Option<&ContextSnapshot> {
        self.snapshot.as_ref()
    }

    pub(crate) fn update(&mut self, snapshot: ContextSnapshot) {
        if self
            .mode_override
            .is_some_and(|mode| mode == snapshot.compaction_mode)
        {
            self.mode_override = None;
        }
        self.snapshot = Some(snapshot);
    }

    pub(crate) fn set_mode(&mut self, mode: CompactionMode) {
        self.mode_override = Some(mode);
    }

    pub(crate) fn mode(&self) -> Option<CompactionMode> {
        self.mode_override.or_else(|| {
            self.snapshot
                .as_ref()
                .map(|snapshot| snapshot.compaction_mode)
        })
    }

    pub(crate) fn is_compacting(&self) -> bool {
        self.compacting
    }

    pub(crate) fn summarization_abandoned(&self) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.summarization_abandoned)
    }

    pub(crate) fn begin_compaction(&mut self) {
        self.compacting = true;
    }

    pub(crate) fn finish_compaction(&mut self) {
        self.compacting = false;
    }

    /// Context occupancy belongs to one model and one prompt assembly. Clear
    /// it on an accepted model switch so old provider usage cannot be shown
    /// against the new model's window.
    pub(crate) fn invalidate_for_model_switch(&mut self) {
        if self.mode_override.is_none() {
            self.mode_override = self
                .snapshot
                .as_ref()
                .map(|snapshot| snapshot.compaction_mode);
        }
        self.snapshot = None;
        self.compacting = false;
    }

    pub(crate) fn report(&self) -> String {
        let mut lines = Vec::new();
        match &self.snapshot {
            Some(snapshot) => {
                lines.push(format!(
                    "Context window: {}",
                    optional_tokens(snapshot.context_window_tokens)
                ));
                lines.push(format!(
                    "Prompt occupancy limit: {}",
                    optional_tokens(snapshot.context_limit_tokens)
                ));
                let output = match (
                    snapshot.output_reserve_tokens,
                    snapshot.advertised_output_tokens,
                ) {
                    (Some(reserve), Some(advertised)) if reserve < advertised => format!(
                        "{} (advertised {}; clamped)",
                        tokens(reserve),
                        tokens(advertised)
                    ),
                    (Some(reserve), Some(advertised)) => {
                        format!("{} (advertised {})", tokens(reserve), tokens(advertised))
                    }
                    (Some(reserve), None) => tokens(reserve),
                    (None, Some(advertised)) => {
                        format!("not applied (advertised {})", tokens(advertised))
                    }
                    (None, None) => "not available".to_string(),
                };
                lines.push(format!("Output reserve: {output}"));
                lines.push(format!(
                    "Safety reserve: {}",
                    optional_tokens(snapshot.safety_tokens)
                ));
                lines.push(format!(
                    "Overhead: system {}, tool schemas {}, plan {}; total {} ({} tokens)",
                    optional_bytes(snapshot.system_prompt_bytes),
                    optional_bytes(snapshot.tool_schema_bytes),
                    optional_bytes(snapshot.plan_bytes),
                    optional_bytes(snapshot.overhead_bytes),
                    optional_token_count(snapshot.overhead_tokens)
                ));
                lines.push(format!(
                    "History budget: {} ({})",
                    optional_bytes(snapshot.history_budget_bytes),
                    budget_source(snapshot.budget_source)
                ));
                lines.push(format!(
                    "Active request demand before trimming: {}",
                    bytes(snapshot.active_pressure_bytes)
                ));
                lines.push(format!(
                    "Active request byte budget: {}",
                    optional_bytes(snapshot.active_pressure_budget_bytes)
                ));
                lines.push(format!(
                    "Active history demand used for compaction threshold: {}",
                    optional_bytes(active_history_bytes(snapshot))
                ));
                lines.push(format!(
                    "Compaction threshold (history only): {}",
                    optional_bytes(snapshot.compaction_threshold_bytes)
                ));
                lines.push(format!(
                    "Durable history retained (including active tail): {}",
                    bytes(snapshot.archived_history_bytes)
                ));
                let checkpoint = match (
                    snapshot.active_checkpoint_id,
                    snapshot.checkpoint_covers_through_id,
                    snapshot.active_summary_covered_entries,
                ) {
                    (Some(id), Some(through), Some(entries)) => format!(
                        "checkpoint #{} covers through #{} ({} entries)",
                        grouped(id.as_i64() as u64),
                        grouped(through.as_i64() as u64),
                        grouped(entries)
                    ),
                    (Some(id), Some(through), None) => format!(
                        "checkpoint #{} covers through #{}",
                        grouped(id.as_i64() as u64),
                        grouped(through.as_i64() as u64)
                    ),
                    (Some(id), _, _) => format!("checkpoint #{}", grouped(id.as_i64() as u64)),
                    (None, _, _) => "none".to_string(),
                };
                lines.push(format!("Active summary: {checkpoint}"));
                lines.push(format!(
                    "Sizing ratio prior: {} bytes/token; calibration deferred, no calibration observations",
                    grouped(u64::from(snapshot.bytes_per_token))
                ));
            }
            None => lines.push(
                "Context sizing has not been measured for the current model yet.".to_string(),
            ),
        }
        if let Some(mode) = self.mode() {
            lines.push(format!("Compaction mode: {}", mode.label()));
        } else {
            lines.push("Compaction mode: reported with the next sizing snapshot".to_string());
        }
        if self.summarization_abandoned() {
            lines.push(
                "Summarization: disabled for this session after repeated failures".to_string(),
            );
        }
        lines.extend(cache_lines(&self.cache));
        lines.join("\n")
    }
}

fn cache_lines(cache: &CacheUsageSummary) -> Vec<String> {
    let requests = cache.requests();
    if requests == 0 {
        return vec!["Prompt cache: no requests yet".to_string()];
    }
    let mut lines = Vec::new();
    if cache.reported_requests() == 0 {
        let noun = if requests == 1 { "request" } else { "requests" };
        lines.push(format!(
            "Prompt cache: not reported by the provider ({} {noun})",
            grouped(requests)
        ));
    } else {
        lines.push(match cache.hit() {
            Some(hit) => {
                let writes = match cache.cache_write_tokens() {
                    0 => String::new(),
                    written => format!(", {} written", grouped(written)),
                };
                format!(
                    "Prompt cache: {} of {} input tokens ({} cached{writes})",
                    hit_percent(hit),
                    grouped(hit.input_tokens),
                    grouped(hit.cached_tokens)
                )
            }
            None => "Prompt cache: no input tokens reported".to_string(),
        });
        if cache.unreported_requests() > 0 {
            lines.push(format!(
                "Prompt cache coverage: reported by {} of {} requests",
                grouped(cache.reported_requests()),
                grouped(requests)
            ));
        }
        if let Some(last) = cache.last_hit().filter(|_| requests > 1) {
            lines.push(format!("Prompt cache, last request: {}", hit_percent(last)));
        }
    }
    lines.push(
        "Prompt cache scope: main requests this run, across model and agent switches".to_string(),
    );
    lines
}

fn hit_percent(hit: CacheHit) -> String {
    match hit.percent() {
        0 if hit.cached_tokens > 0 => "<1%".to_string(),
        percent => format!("{percent}%"),
    }
}

fn budget_source(source: ContextBudgetSource) -> &'static str {
    match source {
        ContextBudgetSource::Automatic => "automatic model-window budget",
        ContextBudgetSource::Explicit => "explicit byte budget",
        ContextBudgetSource::Unbounded => "unbounded history",
    }
}

fn optional_tokens(value: Option<u32>) -> String {
    value.map_or_else(|| "unknown".to_string(), tokens)
}

fn optional_token_count(value: Option<u64>) -> String {
    value.map_or_else(|| "unknown".to_string(), grouped)
}

fn optional_bytes(value: Option<u64>) -> String {
    value.map_or_else(|| "unknown".to_string(), bytes)
}

fn active_history_bytes(snapshot: &ContextSnapshot) -> Option<u64> {
    snapshot
        .overhead_bytes
        .and_then(|overhead| snapshot.active_pressure_bytes.checked_sub(overhead))
}

fn tokens(value: u32) -> String {
    format!("{} tokens", grouped(u64::from(value)))
}

fn bytes(value: u64) -> String {
    format!("{} B", grouped(value))
}

fn grouped(value: u64) -> String {
    let value = value.to_string();
    let mut grouped = String::with_capacity(value.len() + value.len() / 3);
    for (index, character) in value.chars().enumerate() {
        if index > 0 && (value.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(character);
    }
    grouped
}
