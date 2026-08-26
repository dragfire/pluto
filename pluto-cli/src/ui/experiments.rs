//! Classification of the `[ui] experiments` configuration key.
//!
//! No experiment is currently gated: every flag this gate carried graduated
//! (see `docs/plans/done/UI_EXPERIMENT_GATE_PLAN.md` §7). What remains is the
//! retirement graveyard, so a config that opted into one of them is told the
//! behavior is now unconditional rather than being scolded for a typo, and
//! unrecognised names are still reported. A future experiment re-adds the
//! typed registry here; nothing else in the UI reads configuration.

use std::fmt;

/// What became of a label that used to name an active experiment.
///
/// Retirement is a third classification outcome, not the absence of one. A
/// user who opted into an experiment early must not be told their config
/// contains a typo on the day the behavior becomes how Pluto works.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetiredAs {
    /// The behavior is now unconditional.
    Default,
    /// The behavior moved to a durable setting, named here.
    Setting(&'static str),
    /// The experiment was removed; the old behavior is what remains.
    Withdrawn,
}

/// Labels that are accepted and ignored. Each entry carries the date it may be
/// deleted: a graveyard with no exit is the same bug one level up, so an entry
/// past its date is removed and the label goes back to being unknown.
const RETIRED: &[(&str, RetiredAs)] = &[
    // retired 2026-08-26; remove after 2027-08-26
    ("unified-pickers", RetiredAs::Default),
    // retired 2026-08-26; remove after 2027-08-26
    ("palette-groups", RetiredAs::Default),
    // retired 2026-08-26; remove after 2027-08-26
    ("terminal-blocks", RetiredAs::Default),
    // retired 2026-08-26; remove after 2027-08-26
    ("phased-llm-live", RetiredAs::Default),
    // retired 2026-08-26; remove after 2027-08-26
    ("state-band", RetiredAs::Default),
];

/// A configured label that named a shipped experiment. Turns nothing on, and
/// is not an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetiredExperiment {
    pub name: String,
    pub source: ExperimentSource,
    pub outcome: RetiredAs,
}

impl RetiredExperiment {
    /// Says what happened and what to do about it. The `Setting` arm names the
    /// replacement, because "it moved" without a destination is worse than the
    /// unknown-name error it replaced.
    pub fn notice(&self) -> String {
        let outcome = match self.outcome {
            RetiredAs::Default => {
                format!("\"{}\" is the default now", self.name)
            }
            RetiredAs::Setting(setting) => {
                format!("\"{}\" moved to the `{setting}` setting", self.name)
            }
            RetiredAs::Withdrawn => {
                format!("\"{}\" was withdrawn", self.name)
            }
        };
        format!(
            "! {outcome} \u{2014} you can remove it from {}",
            match self.source {
                ExperimentSource::Config => "`[ui] experiments` in config.toml",
                ExperimentSource::Environment => "PLUTO_UI_EXPERIMENTS",
            }
        )
    }
}

/// A configured label that did not turn an experiment on, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExperimentNotice {
    Unknown(UnknownExperiment),
    Retired(RetiredExperiment),
}

impl ExperimentNotice {
    /// The session-visible line for this label.
    pub fn notice(&self) -> String {
        match self {
            Self::Unknown(unknown) => unknown.notice(),
            Self::Retired(retired) => retired.notice(),
        }
    }

    /// Only an unrecognised label is a problem worth a log line; a retired one
    /// is an expected config that has outlived its flag.
    pub fn as_unknown(&self) -> Option<&UnknownExperiment> {
        match self {
            Self::Unknown(unknown) => Some(unknown),
            Self::Retired(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownExperiment {
    pub name: String,
    pub source: ExperimentSource,
}

impl fmt::Display for UnknownExperiment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "unknown UI experiment `{}` (from {})",
            self.name, self.source
        )
    }
}

impl std::error::Error for UnknownExperiment {}

impl UnknownExperiment {
    fn new(name: &str, source: ExperimentSource) -> Self {
        Self {
            name: name.to_string(),
            source,
        }
    }

    /// A session-visible explanation for a configured name that was ignored.
    /// There is nothing to suggest while no experiment is gated: a retired
    /// label answers for itself, and anything else is a name Pluto has never
    /// known.
    pub fn notice(&self) -> String {
        format!(
            "! ignoring unknown UI experiment \"{}\" from {}\n  no UI experiments are available in this build",
            self.name, self.source
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExperimentSource {
    Config,
    Environment,
}

impl fmt::Display for ExperimentSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config => formatter.write_str("config.toml"),
            Self::Environment => formatter.write_str("environment"),
        }
    }
}

/// Classify the configured `[ui] experiments` labels. An environment value
/// replaces configuration entirely, including an explicitly empty value, so the
/// shell can always clear the key for one launch.
///
/// Every label falls into exactly one of three outcomes — active, retired,
/// unrecognised — and there are no active ones today, so this reports what was
/// ignored and why.
pub fn classify(configured: Option<&[String]>, env: Option<&str>) -> Vec<ExperimentNotice> {
    let mut notices = Vec::new();
    match env {
        Some(value) => {
            for label in split_labels(value) {
                notices.push(classify_label(label, ExperimentSource::Environment));
            }
        }
        None => {
            for value in configured.into_iter().flatten() {
                for label in split_labels(value) {
                    notices.push(classify_label(label, ExperimentSource::Config));
                }
            }
        }
    }
    notices
}

fn classify_label(label: &str, source: ExperimentSource) -> ExperimentNotice {
    match retired_outcome(label) {
        Some(outcome) => ExperimentNotice::Retired(RetiredExperiment {
            name: label.to_string(),
            source,
            outcome,
        }),
        None => ExperimentNotice::Unknown(UnknownExperiment::new(label, source)),
    }
}

/// A retired label is matched exactly. Normalizing here would let a typo
/// inherit a retired label's silence instead of the error it deserves.
fn retired_outcome(label: &str) -> Option<RetiredAs> {
    RETIRED
        .iter()
        .find(|(retired, _)| *retired == label)
        .map(|(_, outcome)| *outcome)
}

fn split_labels(value: &str) -> impl Iterator<Item = &str> {
    value
        .split(|character: char| character == ',' || character.is_whitespace())
        .map(str::trim)
        .filter(|label| !label.is_empty())
}

#[cfg(test)]
mod tests {
    use super::{ExperimentNotice, ExperimentSource, RETIRED, RetiredAs, classify};

    #[test]
    fn nothing_configured_reports_nothing() {
        assert!(classify(None, None).is_empty());
        assert!(classify(Some(&[]), None).is_empty());
    }

    #[test]
    fn an_unrecognised_name_is_reported_and_a_retired_one_is_not() {
        let configured = ["nope".to_string(), "state-band".to_string()];
        let notices = classify(Some(&configured), None);
        assert_eq!(notices.len(), 2);
        let problem = notices[0].as_unknown().expect("an unrecognised label");
        assert_eq!(problem.name, "nope");
        assert!(notices[1].as_unknown().is_none());
    }

    #[test]
    fn environment_replaces_config_rather_than_merging() {
        let configured = ["nope".to_string()];
        assert!(classify(Some(&configured), Some("")).is_empty());
        assert_eq!(classify(Some(&configured), None).len(), 1);
    }

    #[test]
    fn whitespace_and_separators_are_tolerated() {
        let configured = [" state-band , state-band ,, nope ".to_string()];
        let notices = classify(Some(&configured), None);
        assert_eq!(notices.len(), 3);
        assert_eq!(
            notices.iter().filter(|n| n.as_unknown().is_some()).count(),
            1
        );
    }

    #[test]
    fn an_unknown_name_reports_where_it_came_from() {
        let configured = ["nope".to_string()];
        assert_eq!(
            classify(Some(&configured), None)[0]
                .as_unknown()
                .map(|problem| problem.source),
            Some(ExperimentSource::Config)
        );
        assert_eq!(
            classify(None, Some("nope"))[0]
                .as_unknown()
                .map(|problem| problem.source),
            Some(ExperimentSource::Environment)
        );
    }

    /// Loops the table rather than asserting per entry: a per-entry assert is
    /// the one the next graduation forgets to add.
    #[test]
    fn a_retired_label_is_not_an_error() {
        for (label, _) in RETIRED {
            let configured = [label.to_string()];
            let notices = classify(Some(&configured), None);
            assert_eq!(notices.len(), 1, "{label} produced no notice");
            assert!(
                notices[0].as_unknown().is_none(),
                "{label} was reported as unknown"
            );
        }
    }

    #[test]
    fn a_retired_label_explains_its_outcome() {
        for (label, outcome) in RETIRED {
            let configured = [label.to_string()];
            let notice = classify(Some(&configured), None)[0].notice();
            assert!(notice.contains(label), "{label}: {notice}");
            match outcome {
                RetiredAs::Default => assert!(notice.contains("default now"), "{label}: {notice}"),
                RetiredAs::Setting(setting) => {
                    assert!(notice.contains(setting), "{label}: {notice}")
                }
                RetiredAs::Withdrawn => assert!(notice.contains("withdrawn"), "{label}: {notice}"),
            }
        }
    }

    /// The graveyard must not swallow typos, and must not answer for a label
    /// that merely resembles a retired one.
    #[test]
    fn an_unknown_label_is_still_an_error() {
        let configured = ["nope".to_string(), "state_band".to_string()];
        let notices = classify(Some(&configured), None);
        assert_eq!(notices.len(), 2);
        assert!(notices.iter().all(|notice| notice.as_unknown().is_some()));
    }

    #[test]
    fn a_retired_notice_names_where_to_remove_it() {
        let configured = ["state-band".to_string()];
        assert!(
            classify(Some(&configured), None)[0]
                .notice()
                .contains("config.toml")
        );
        assert!(
            classify(None, Some("state-band"))[0]
                .notice()
                .contains("PLUTO_UI_EXPERIMENTS")
        );
    }

    fn _notice_is_object_safe(notice: &ExperimentNotice) -> String {
        notice.notice()
    }
}
