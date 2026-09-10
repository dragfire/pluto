//! What this run has to talk to, and what the transcript says about it.
//!
//! A fresh install has a config file and no account behind it. That state used
//! to reach the agent runner as a provider lookup and open the session with
//! `invalid agent configuration: unknown provider: openrouter` — an error
//! about a name the user never typed. A config whose provider could not be
//! built was worse: it aborted before the terminal was set up, so the form
//! that fixes the problem could not be reached from the failure that required
//! it.
//!
//! Neither is a reason to refuse to start. This module classifies the state
//! once, so bootstrap (which must not start an agent loop it knows will fail)
//! and the UI (which must not accept a prompt it cannot answer) agree.

use std::collections::BTreeMap;

use pluto_engine::config::{EngineConfig, ModelDescriptor};
use pluto_engine::providers::ProviderFailure;
use pluto_engine::runtime::{ProviderReadiness, RuntimeParts};

/// What this run has to talk to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProviderState {
    /// At least one provider is registered and the active selection resolves
    /// to one. `warnings` names any *other* declared provider that could not
    /// be built — the session is usable, and the broken one is still worth
    /// saying out loud.
    Ready { warnings: Vec<ProviderFailure> },
    /// Providers are registered and the active selection names none of them.
    /// The state `/provider add` leaves behind: it writes the section and no
    /// `default_model`, so the next launch has models and no chosen one.
    NoModel { warnings: Vec<ProviderFailure> },
    /// No `[providers.*]` section at all: the first run.
    Missing,
    /// Providers are declared and none could be built.
    Unusable(Vec<ProviderFailure>),
}

impl ProviderState {
    /// Turn what the engine found into what the session shows.
    ///
    /// The engine reports readiness; only the "nothing registered" case needs
    /// the config, and only to say *why* — a first run and a config whose
    /// every provider failed both leave an empty registry and need opposite
    /// sentences. Readiness is asked first because a `[models.*]` entry naming
    /// a built-in provider is dialable with no `[providers.*]` section at all
    /// (the kind supplies the base URL, lmstudio supplies its own anonymous
    /// credential), so "declares no section" does not mean "cannot talk to
    /// anything", and asking the config first would send a working session
    /// into onboarding.
    pub(super) fn classify(config: &EngineConfig, parts: &RuntimeParts) -> Self {
        let warnings = parts.provider_failures.clone();
        match parts.readiness {
            ProviderReadiness::Ready => Self::Ready { warnings },
            ProviderReadiness::NoActiveModel => Self::NoModel { warnings },
            ProviderReadiness::NoProviders if config.providers.is_empty() => Self::Missing,
            ProviderReadiness::NoProviders => Self::Unusable(warnings),
        }
    }

    /// Whether a prompt can be answered at all this session.
    pub(crate) fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }

    /// Whether the missing half is a model rather than a provider — the
    /// picker, not the form.
    pub(crate) fn needs_model(&self) -> bool {
        matches!(self, Self::NoModel { .. })
    }

    /// Lines to cement under the session header, in order. A `Ready` state
    /// with nothing broken has nothing to say.
    /// `config_path` is the resolved file rather than a hardcoded literal —
    /// this notice's whole job is to send the user somewhere to fix something,
    /// and `HOME` decides where that is. It is shown home-relative, so the
    /// common case still reads as the short `~/.pluto/config.toml` the user
    /// recognises instead of an absolute path that crowds a narrow terminal.
    pub(crate) fn notices(&self, config_path: &std::path::Path) -> Vec<String> {
        match self {
            Self::Ready { warnings } => warnings.iter().map(describe_failure).collect(),
            Self::NoModel { warnings } => warnings
                .iter()
                .map(describe_failure)
                .chain(std::iter::once(MODEL_SELECTION_WELCOME.to_string()))
                .collect(),
            Self::Missing => vec![ONBOARDING_WELCOME.to_string()],
            // The header first, then one line per failure: the reasons name
            // the section and what it is missing, which is the whole remedy,
            // and collapsing several into one sentence loses exactly that.
            Self::Unusable(failures) => std::iter::once(format!(
                "No usable model provider. Add one below, or press Esc and fix {}:",
                super::home_relative(config_path)
            ))
            .chain(failures.iter().map(describe_failure))
            .collect(),
        }
    }
}

/// Shown under the session header when nothing is configured at all.
///
/// The notices live beside the state that decides to show them, and the
/// refusal copy lives beside `PromptBlock`, which is what refuses. Neither
/// module reaches into the other for words: `runtime/` used to import these
/// from `ui::screen`, which pointed the dependency at the layer that only
/// renders what it is handed.
const ONBOARDING_WELCOME: &str =
    "No model provider yet — add one below, or press Esc and run /provider add later.";

/// Shown when providers are configured and none of their models is selected.
const MODEL_SELECTION_WELCOME: &str =
    "No model selected — pick one below, or press Esc and run /model later.";

/// Drop the models that cannot be reached.
///
/// The picker is built from the config's descriptors, and the registry is what
/// can actually be dialed; a model whose provider failed to build belongs to
/// the first and not the second. Offering it produces a switch the engine
/// rejects — a dead entry in the one list the user is being asked to choose
/// from. Failures are keyed by section name *or* catalog id, because a
/// `[models.*]` entry can fail on its own, so both are matched here.
pub(super) fn selectable(
    models: BTreeMap<String, ModelDescriptor>,
    failures: &[ProviderFailure],
) -> BTreeMap<String, ModelDescriptor> {
    models
        .into_iter()
        .filter(|(id, descriptor)| {
            !failures
                .iter()
                .any(|failure| failure.name == *id || failure.name == descriptor.provider)
        })
        .collect()
}

/// One failure, as a transcript line. The reason already names the provider,
/// so the name is not repeated in front of it.
pub(super) fn describe_failure(failure: &ProviderFailure) -> String {
    format!("Unavailable: {}", failure.reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure(name: &str, reason: &str) -> ProviderFailure {
        ProviderFailure {
            name: name.to_string(),
            reason: reason.to_string(),
        }
    }

    #[test]
    fn a_working_session_says_nothing_and_a_partly_broken_one_warns() {
        assert!(
            ProviderState::Ready {
                warnings: Vec::new()
            }
            .notices(
                &std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                    .join(".pluto/config.toml")
            )
            .is_empty()
        );

        let partial = ProviderState::Ready {
            warnings: vec![failure(
                "broken",
                "provider configuration for \"broken\" is invalid: missing base_url",
            )],
        };
        // Usable despite the warning: one bad section must not take the
        // session with it.
        assert!(partial.is_ready());
        let notices = partial.notices(
            &std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                .join(".pluto/config.toml"),
        );
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("broken"), "{notices:?}");
        assert!(notices[0].contains("missing base_url"), "{notices:?}");
    }

    /// A failure reason must survive into the transcript intact — the section
    /// name and the missing key are what the user acts on.
    #[test]
    fn an_unusable_config_leads_with_the_remedy_and_keeps_every_reason() {
        let state = ProviderState::Unusable(vec![
            failure("a", "provider \"a\" needs credential A_API_KEY"),
            failure(
                "b",
                "provider configuration for \"b\" is invalid: missing base_url",
            ),
        ]);
        assert!(!state.is_ready());
        let notices = state.notices(
            &std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                .join(".pluto/config.toml"),
        );
        assert_eq!(notices.len(), 3, "{notices:?}");
        assert!(notices[0].contains("/.pluto/config.toml"), "{notices:?}");
        assert!(notices[1].contains("A_API_KEY"), "{notices:?}");
        assert!(notices[2].contains("missing base_url"), "{notices:?}");
    }

    fn descriptor(id: &str, provider: &str) -> (String, ModelDescriptor) {
        (
            id.to_string(),
            ModelDescriptor {
                id: id.to_string(),
                provider: provider.to_string(),
                wire_model: id.to_string(),
                ..Default::default()
            },
        )
    }

    /// The picker must offer only what can be dialed.
    ///
    /// Its entries come from the config's descriptors and the registry is what
    /// actually built, so a model whose provider failed is a choice every
    /// switch would reject — a dead row in the one list the user is being
    /// asked to choose from. Failures are keyed by section name *or* catalog
    /// id, because a `[models.*]` entry can fail on its own.
    #[test]
    fn a_model_whose_provider_failed_is_not_offered() {
        let models = BTreeMap::from([
            descriptor("working/model", "working"),
            descriptor("broken/model", "broken"),
            descriptor("lone/entry", "working"),
        ]);
        let failures = vec![
            failure(
                "broken",
                "provider \"broken\" needs credential BROKEN_API_KEY",
            ),
            failure(
                "lone/entry",
                "model \"lone/entry\" names an unknown provider",
            ),
        ];

        let offered = selectable(models, &failures);

        assert_eq!(
            offered.keys().collect::<Vec<_>>(),
            vec!["working/model"],
            "only the dialable model survives"
        );
    }

    /// Nothing failed, so nothing is hidden — the filter must not quietly
    /// shrink a healthy catalog.
    #[test]
    fn a_healthy_catalog_is_offered_whole() {
        let models = BTreeMap::from([descriptor("a/one", "a"), descriptor("b/two", "b")]);
        assert_eq!(selectable(models.clone(), &[]).len(), models.len());
    }

    #[test]
    fn the_first_run_is_a_welcome_rather_than_a_failure() {
        let notices = ProviderState::Missing.notices(
            &std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                .join(".pluto/config.toml"),
        );
        assert_eq!(notices, vec![ONBOARDING_WELCOME.to_string()]);
        assert!(!ProviderState::Missing.is_ready());
    }
}
