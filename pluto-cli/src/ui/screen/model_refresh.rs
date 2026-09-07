//! `ModelRefresh` — what the last catalog refresh established, whether another
//! one may run, and the wall clock those facts are read against.
//!
//! Separate from [`super::selection::Selection`], which owns *which* model is
//! active and what the catalog offers. This owns the catalog's provenance: how
//! fresh each provider is, which models the last refresh produced, and whether
//! the active model survived it. The two answer different questions and change
//! on different events — a refresh lands without changing the selection, and a
//! selection changes without a refresh.

use std::collections::{BTreeMap, BTreeSet};

use pluto_engine::models::{ProviderRefreshStatus, RefreshReport};

/// How the last refresh changed one model that is still listed. A removal has
/// no row to annotate, so it is reported as a count in the picker's message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowChange {
    Added,
    Changed,
}

/// Provenance for one provider's visible model catalog.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderFreshness {
    checked_at: Option<u64>,
    failure: Option<String>,
    cached_models: usize,
}

impl ProviderFreshness {
    pub fn new(checked_at: Option<u64>) -> Self {
        Self {
            checked_at,
            failure: None,
            cached_models: 0,
        }
    }

    pub fn failed(mut self, reason: impl Into<String>, cached_models: usize) -> Self {
        self.failure = Some(reason.into());
        self.cached_models = cached_models;
        self
    }

    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    pub fn cached_models(&self) -> usize {
        self.cached_models
    }

    pub fn age_secs(&self, now_unix: u64) -> Option<u64> {
        self.checked_at
            .map(|checked| now_unix.saturating_sub(checked))
    }
}

/// Facts produced by the last model refresh. Timestamps stay as data so the
/// picker can render a fresh age whenever it is opened.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RefreshSnapshot {
    providers: BTreeMap<String, ProviderFreshness>,
    added: BTreeSet<String>,
    updated: BTreeSet<String>,
    removed: usize,
    rejected: usize,
}

impl RefreshSnapshot {
    pub fn new(
        providers: BTreeMap<String, ProviderFreshness>,
        added: BTreeSet<String>,
        updated: BTreeSet<String>,
        removed: usize,
        rejected: usize,
    ) -> Self {
        Self {
            providers,
            added,
            updated,
            removed,
            rejected,
        }
    }

    pub fn provider(&self, provider: &str) -> Option<&ProviderFreshness> {
        self.providers.get(provider)
    }

    pub fn failures(&self) -> impl Iterator<Item = (&str, &ProviderFreshness)> {
        self.providers
            .iter()
            .filter(|(_, freshness)| freshness.failure.is_some())
            .map(|(name, freshness)| (name.as_str(), freshness))
    }

    pub fn change(&self, model_id: &str) -> Option<RowChange> {
        if self.added.contains(model_id) {
            Some(RowChange::Added)
        } else if self.updated.contains(model_id) {
            Some(RowChange::Changed)
        } else {
            None
        }
    }

    pub fn removed(&self) -> usize {
        self.removed
    }

    pub fn rejected(&self) -> usize {
        self.rejected
    }
}

/// The wall clock, in Unix seconds, in the same domain the model cache stamps
/// its provider timestamps in. A clock before the epoch is not representable
/// as an age, so it reads as zero rather than panicking on the conversion.
pub(crate) fn wall_clock_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelRefresh {
    /// Whether live catalog discovery may run at all. A scripted `--mock`
    /// session constructs no providers, so every trigger is refused here
    /// rather than dialing a placeholder endpoint.
    enabled: bool,
    refreshing: bool,
    snapshot: RefreshSnapshot,
    /// Providers the config names, including ones that have never enumerated.
    /// The picker gives each a tab regardless, so a provider that only ever
    /// failed is still visible as the thing that failed.
    provider_names: Vec<String>,
    no_longer_listed: bool,
    /// Wall clock as of the last tick. Model freshness is a wall-clock fact —
    /// the cache records when a provider was enumerated, across launches — so
    /// it cannot come from `tick`, which counts animation frames and only
    /// advances while busy. Held rather than read in the view so one frame
    /// renders one instant and a golden renders a fixed one.
    now_unix: u64,
}

impl ModelRefresh {
    pub(crate) fn new() -> Self {
        Self {
            enabled: true,
            refreshing: false,
            snapshot: RefreshSnapshot::default(),
            provider_names: Vec::new(),
            no_longer_listed: false,
            now_unix: wall_clock_unix(),
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled
    }

    /// Disabling cancels any in-flight indicator with it: a session that may
    /// not refresh must not keep showing a refresh that can never land.
    pub(crate) fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.refreshing = false;
        }
    }

    pub(crate) fn refreshing(&self) -> bool {
        self.refreshing
    }

    /// Returns whether the refresh may proceed, so the caller can skip the
    /// work it would otherwise announce.
    pub(crate) fn begin(&mut self) -> bool {
        if !self.enabled {
            return false;
        }
        self.refreshing = true;
        true
    }

    pub(crate) fn snapshot(&self) -> &RefreshSnapshot {
        &self.snapshot
    }

    /// Record a completed refresh. The facts land whatever the reason was;
    /// whether the transcript says anything about them is decided by the
    /// caller, which owns the transcript.
    pub(crate) fn settle(&mut self, report: &RefreshReport) {
        self.refreshing = false;
        self.snapshot = snapshot_of(report);
    }

    pub(crate) fn provider_names(&self) -> &[String] {
        &self.provider_names
    }

    pub(crate) fn set_provider_names(&mut self, providers: Vec<String>) {
        self.provider_names = providers;
    }

    pub(crate) fn no_longer_listed(&self) -> bool {
        self.no_longer_listed
    }

    pub(crate) fn clear_no_longer_listed(&mut self) {
        self.no_longer_listed = false;
    }

    pub(crate) fn mark_listing(&mut self, listed: bool) {
        self.no_longer_listed = !listed;
    }

    pub(crate) fn now_unix(&self) -> u64 {
        self.now_unix
    }

    pub(crate) fn observe_now(&mut self, now_unix: u64) {
        self.now_unix = now_unix;
    }
}

/// Reduce one report to the facts the picker renders.
///
/// Every provider in the cache gets an entry, not only the ones this refresh
/// touched: a picker tab for a provider that was skipped as fresh, or that has
/// never been enumerated, still has to say something truthful about its age,
/// and it can only do that from a timestamp it was given.
fn snapshot_of(report: &RefreshReport) -> RefreshSnapshot {
    let mut providers = report
        .cache
        .providers
        .keys()
        .chain(report.cache.provider_checked_at.keys())
        .map(|provider| {
            (
                provider.clone(),
                ProviderFreshness::new(report.cache.provider_checked_at.get(provider).copied()),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let mut added = BTreeSet::new();
    let mut updated = BTreeSet::new();
    let mut removed = 0;
    let mut rejected = 0;
    for outcome in &report.outcomes {
        let freshness = providers
            .entry(outcome.provider.clone())
            .or_insert_with(|| {
                ProviderFreshness::new(
                    report
                        .cache
                        .provider_checked_at
                        .get(&outcome.provider)
                        .copied(),
                )
            })
            .clone();
        let freshness = match &outcome.status {
            ProviderRefreshStatus::Updated(summary) => {
                added.extend(summary.added.iter().cloned());
                updated.extend(summary.updated.iter().cloned());
                removed += summary.removed.len();
                rejected += summary.rejected;
                freshness
            }
            ProviderRefreshStatus::Failed {
                reason,
                cached_models,
                ..
            } => freshness.failed(reason.clone(), *cached_models),
            // A supersession is not a failure the user can act on: a newer
            // request for the same provider is already in flight, and its
            // outcome is what the picker will report.
            ProviderRefreshStatus::Superseded { .. }
            | ProviderRefreshStatus::SkippedFresh
            | ProviderRefreshStatus::SkippedDisabled
            | ProviderRefreshStatus::RetryCoolingDown => freshness,
        };
        providers.insert(outcome.provider.clone(), freshness);
    }
    RefreshSnapshot::new(providers, added, updated, removed, rejected)
}
