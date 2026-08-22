//! Runtime-gated UI experiments.
//!
//! Every flag defaults to off, so [`Experiments::default`] renders exactly
//! what shipped. The bootstrap resolves labels once and the rest of the UI
//! consumes this typed policy without reading configuration or the environment.

use std::fmt;

/// One gated behavior. This is the only place a configured name is classified;
/// call sites consume the typed variant rather than comparing strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Experiment {
    /// Distinct live renderings for connecting, reasoning, and streaming.
    PhasedLlmLive,
    /// Budget-exhausted and faulted render as blocks, not transcript prose.
    TerminalBlocks,
    /// The five list surfaces share one component and one hint vocabulary.
    UnifiedPickers,
    /// Grouped palette root, affordance glyphs, fuzzy match, availability.
    PaletteGroups,
    /// Pinned state rows above the composer.
    StateBand,
}

impl Experiment {
    /// Every registered experiment, in the order used for exhaustive tests and
    /// the human-readable known-name list.
    pub const ALL: [Self; 5] = [
        Self::PhasedLlmLive,
        Self::TerminalBlocks,
        Self::UnifiedPickers,
        Self::PaletteGroups,
        Self::StateBand,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::PhasedLlmLive => "phased-llm-live",
            Self::TerminalBlocks => "terminal-blocks",
            Self::UnifiedPickers => "unified-pickers",
            Self::PaletteGroups => "palette-groups",
            Self::StateBand => "state-band",
        }
    }

    /// Classify one exact label. Source-specific errors are assigned by
    /// [`Experiments::resolve`], which is the boundary that knows where the
    /// label came from.
    pub fn from_label(label: &str) -> Option<Self> {
        match label {
            "phased-llm-live" => Some(Self::PhasedLlmLive),
            "terminal-blocks" => Some(Self::TerminalBlocks),
            "unified-pickers" => Some(Self::UnifiedPickers),
            "palette-groups" => Some(Self::PaletteGroups),
            "state-band" => Some(Self::StateBand),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownExperiment {
    pub name: String,
    pub source: ExperimentSource,
    pub known: String,
}

impl fmt::Display for UnknownExperiment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "unknown UI experiment `{}` (from {}); known: {}",
            self.name, self.source, self.known
        )
    }
}

impl std::error::Error for UnknownExperiment {}

impl UnknownExperiment {
    fn new(name: &str, source: ExperimentSource) -> Self {
        Self {
            name: name.to_string(),
            source,
            known: known_labels(),
        }
    }

    /// A session-visible explanation for a configured name that was ignored.
    /// Suggestions are deliberately limited to spelling/casing normalization;
    /// guessing by edit distance would make a typo look like an endorsed flag.
    pub fn notice(&self) -> String {
        let suggestion = Experiment::ALL
            .into_iter()
            .find(|experiment| {
                experiment.label().eq_ignore_ascii_case(self.name.as_str())
                    || normalized_label(experiment.label()) == normalized_label(&self.name)
            })
            .map(Experiment::label);

        match suggestion {
            Some(suggestion) => format!(
                "! ignoring unknown UI experiment \"{}\" from {}\n  did you mean \"{}\"? known: {}",
                self.name, self.source, suggestion, self.known
            ),
            None => format!(
                "! ignoring unknown UI experiment \"{}\" from {}\n  known: {}",
                self.name, self.source, self.known
            ),
        }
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Experiments {
    phased_llm_live: bool,
    terminal_blocks: bool,
    unified_pickers: bool,
    palette_groups: bool,
    state_band: bool,
}

impl Experiments {
    /// Resolve the active set. An environment value replaces configuration
    /// entirely, including an explicitly empty value, so the shell can always
    /// turn experiments off for one launch.
    pub fn resolve(
        configured: Option<&[String]>,
        env: Option<&str>,
    ) -> (Self, Vec<UnknownExperiment>) {
        let mut experiments = Self::default();
        let mut unknown = Vec::new();

        match env {
            Some(value) => {
                for label in split_labels(value) {
                    Self::apply_label(
                        &mut experiments,
                        &mut unknown,
                        label,
                        ExperimentSource::Environment,
                    );
                }
            }
            None => {
                for value in configured.into_iter().flatten() {
                    for label in split_labels(value) {
                        Self::apply_label(
                            &mut experiments,
                            &mut unknown,
                            label,
                            ExperimentSource::Config,
                        );
                    }
                }
            }
        }

        (experiments, unknown)
    }

    fn apply_label(
        experiments: &mut Self,
        unknown: &mut Vec<UnknownExperiment>,
        label: &str,
        source: ExperimentSource,
    ) {
        match Experiment::from_label(label) {
            Some(experiment) => match experiment {
                Experiment::PhasedLlmLive => experiments.phased_llm_live = true,
                Experiment::TerminalBlocks => experiments.terminal_blocks = true,
                Experiment::UnifiedPickers => experiments.unified_pickers = true,
                Experiment::PaletteGroups => experiments.palette_groups = true,
                Experiment::StateBand => experiments.state_band = true,
            },
            None => unknown.push(UnknownExperiment::new(label, source)),
        }
    }

    pub fn enabled(self, experiment: Experiment) -> bool {
        match experiment {
            Experiment::PhasedLlmLive => self.phased_llm_live,
            Experiment::TerminalBlocks => self.terminal_blocks,
            Experiment::UnifiedPickers => self.unified_pickers,
            Experiment::PaletteGroups => self.palette_groups,
            Experiment::StateBand => self.state_band,
        }
    }

    pub fn phased_llm_live(self) -> bool {
        self.phased_llm_live
    }

    pub fn terminal_blocks(self) -> bool {
        self.terminal_blocks
    }

    pub fn unified_pickers(self) -> bool {
        self.unified_pickers
    }

    pub fn palette_groups(self) -> bool {
        self.palette_groups
    }

    pub fn state_band(self) -> bool {
        self.state_band
    }

    /// Internal fixture construction keeps user selection on the config/env
    /// boundary while allowing profilers, sweeps, and rendering tests to opt
    /// in directly to a resolved policy.
    pub(crate) fn with(experiments: &[Experiment]) -> Self {
        let mut resolved = Self::default();
        for experiment in experiments {
            match experiment {
                Experiment::PhasedLlmLive => resolved.phased_llm_live = true,
                Experiment::TerminalBlocks => resolved.terminal_blocks = true,
                Experiment::UnifiedPickers => resolved.unified_pickers = true,
                Experiment::PaletteGroups => resolved.palette_groups = true,
                Experiment::StateBand => resolved.state_band = true,
            }
        }
        resolved
    }
}

fn split_labels(value: &str) -> impl Iterator<Item = &str> {
    value
        .split(|character: char| character == ',' || character.is_whitespace())
        .map(str::trim)
        .filter(|label| !label.is_empty())
}

fn known_labels() -> String {
    Experiment::ALL
        .into_iter()
        .map(Experiment::label)
        .collect::<Vec<_>>()
        .join(", ")
}

fn normalized_label(label: &str) -> String {
    label
        .chars()
        .map(|character| {
            if character == '_' {
                '-'
            } else {
                character.to_ascii_lowercase()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{Experiment, ExperimentSource, Experiments};

    #[test]
    fn default_enables_nothing() {
        let experiments = Experiments::default();
        for experiment in Experiment::ALL {
            assert!(
                !experiments.enabled(experiment),
                "{} is unexpectedly on",
                experiment.label()
            );
        }
    }

    #[test]
    fn every_variant_round_trips_its_label() {
        let labels = Experiment::ALL
            .into_iter()
            .map(|experiment| experiment.label())
            .collect::<Vec<_>>();
        let unique = labels.iter().collect::<std::collections::HashSet<_>>();
        assert_eq!(labels.len(), unique.len());
        for experiment in Experiment::ALL {
            assert_eq!(Experiment::from_label(experiment.label()), Some(experiment));
        }
    }

    #[test]
    fn unknown_names_are_collected_and_the_rest_still_apply() {
        let configured = [
            "phased-llm-live".to_string(),
            "nope".to_string(),
            "state-band".to_string(),
        ];
        let (experiments, unknown) = Experiments::resolve(Some(&configured), None);
        assert!(experiments.phased_llm_live());
        assert!(experiments.state_band());
        assert_eq!(unknown.len(), 1);
        assert_eq!(unknown[0].name, "nope");
    }

    #[test]
    fn environment_replaces_config_rather_than_merging() {
        let configured = ["state-band".to_string()];
        let (experiments, unknown) =
            Experiments::resolve(Some(&configured), Some("phased-llm-live"));
        assert!(experiments.phased_llm_live());
        assert!(!experiments.state_band());
        assert!(unknown.is_empty());
    }

    #[test]
    fn empty_environment_disables_everything() {
        let configured = ["state-band".to_string()];
        let (from_empty, _) = Experiments::resolve(Some(&configured), Some(""));
        let (from_config, _) = Experiments::resolve(Some(&configured), None);
        assert!(
            Experiment::ALL
                .into_iter()
                .all(|experiment| !from_empty.enabled(experiment))
        );
        assert!(from_config.state_band());
    }

    #[test]
    fn whitespace_and_duplicates_are_tolerated() {
        let configured = [" phased-llm-live , phased-llm-live ,, state-band ".to_string()];
        let (experiments, unknown) = Experiments::resolve(Some(&configured), None);
        assert!(experiments.phased_llm_live());
        assert!(experiments.state_band());
        assert!(unknown.is_empty());
    }

    #[test]
    fn unknown_experiment_error_names_its_source() {
        let configured = ["nope".to_string()];
        let (_, config_unknown) = Experiments::resolve(Some(&configured), None);
        let (_, environment_unknown) = Experiments::resolve(None, Some("nope"));
        assert_eq!(config_unknown[0].source, ExperimentSource::Config);
        assert_eq!(environment_unknown[0].source, ExperimentSource::Environment);
    }

    #[test]
    fn unknown_notices_suggest_normalized_labels_only() {
        let configured = ["STATE_BAND".to_string(), "nope".to_string()];
        let (_, unknown) = Experiments::resolve(Some(&configured), None);
        assert!(unknown[0].notice().contains("did you mean \"state-band\"?"));
        assert!(!unknown[1].notice().contains("did you mean"));
    }
}
