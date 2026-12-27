//! Provider onboarding state for the `/provider add` overlay.
//!
//! The key entry here exists because the composer cannot be used for it.
//! `Screen::submit_input` cements the composer contents as `LiveContent::Echo`
//! and the prompt is persisted to `pluto.db`, so a key typed there would be
//! written to the transcript and to disk, permanently, and shown to anyone
//! reading over the user's shoulder. Everything below follows from that: the
//! key never enters `Screen::input`, and [`ProviderSetupState::masked_key`] is
//! the only rendering of it.

use pluto_engine::credentials::SecretString;

/// A provider the overlay can offer.
///
/// Mirrors `runtime::providers::ProviderChoice` as an owned, UI-local type,
/// the way `AgentChoice` mirrors the engine's agent definition: `ui/` renders
/// and reduces, and a golden test should not need the runtime's table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderOption {
    pub name: String,
    pub description: String,
    pub needs_key: bool,
    /// Already in `config.toml`. Shown but not selectable — hiding it would
    /// leave the user wondering where the provider they remember adding went.
    pub configured: bool,
}

impl ProviderOption {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        needs_key: bool,
        configured: bool,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            needs_key,
            configured,
        }
    }
}

/// Which question the overlay is asking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupStep {
    ChooseProvider,
    EnterKey,
    /// Working: the credential is being checked and the catalog fetched. Keys
    /// other than cancellation do nothing here, so a stray keystroke during a
    /// network call cannot be mistaken for an answer to the next question.
    Working,
}

/// What the overlay decided, handed to the runtime to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSubmission {
    pub name: String,
    pub api_key: Option<SecretString>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSetupState {
    providers: Vec<ProviderOption>,
    selected: usize,
    step: SetupStep,
    /// The key as typed. Never rendered — see [`Self::masked_key`] — and never
    /// copied into `Screen::input`.
    key: String,
    /// Set when the runtime reports a failure, so the user can correct the key
    /// without reopening the overlay.
    error: Option<String>,
}

impl ProviderSetupState {
    pub fn new(providers: Vec<ProviderOption>) -> Self {
        let selected = providers
            .iter()
            .position(|provider| !provider.configured)
            .unwrap_or(0);
        Self {
            providers,
            selected,
            step: SetupStep::ChooseProvider,
            key: String::new(),
            error: None,
        }
    }

    pub fn providers(&self) -> &[ProviderOption] {
        &self.providers
    }

    pub fn step(&self) -> SetupStep {
        self.step
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn is_selected(&self, index: usize) -> bool {
        self.selected == index
    }

    pub fn selected_provider(&self) -> Option<&ProviderOption> {
        self.providers.get(self.selected)
    }

    /// The key as it may be shown: one bullet per character, never the
    /// characters. A length is enough to see that typing registered, and is
    /// the most that can be displayed without defeating the point.
    pub fn masked_key(&self) -> String {
        "•".repeat(self.key.chars().count())
    }

    pub fn move_selection(&mut self, delta: isize) {
        if self.providers.is_empty() {
            return;
        }
        let last = self.providers.len() - 1;
        self.selected = if delta.is_negative() {
            self.selected.saturating_sub(delta.unsigned_abs())
        } else {
            self.selected.saturating_add(delta as usize).min(last)
        };
    }

    pub fn key_push(&mut self, character: char) {
        if self.step == SetupStep::EnterKey && !character.is_control() {
            self.key.push(character);
            self.error = None;
        }
    }

    pub fn key_pop(&mut self) {
        if self.step == SetupStep::EnterKey {
            self.key.pop();
            self.error = None;
        }
    }

    /// Advance, returning a submission when there is nothing left to ask.
    ///
    /// A provider that needs no key skips the key step entirely rather than
    /// presenting an empty prompt the user has to guess is optional.
    pub fn advance(&mut self) -> Option<ProviderSubmission> {
        match self.step {
            SetupStep::ChooseProvider => {
                let provider = self.selected_provider()?;
                if provider.configured {
                    self.error = Some(format!(
                        "{} is already configured; edit ~/.pluto/config.toml to change it",
                        provider.name
                    ));
                    return None;
                }
                if provider.needs_key {
                    self.step = SetupStep::EnterKey;
                    return None;
                }
                let name = provider.name.clone();
                self.step = SetupStep::Working;
                Some(ProviderSubmission {
                    name,
                    api_key: None,
                })
            }
            SetupStep::EnterKey => {
                if self.key.is_empty() {
                    self.error = Some("enter the API key, or press Esc to cancel".to_string());
                    return None;
                }
                let name = self.selected_provider()?.name.clone();
                let api_key = SecretString::from(std::mem::take(&mut self.key));
                self.step = SetupStep::Working;
                Some(ProviderSubmission {
                    name,
                    api_key: Some(api_key),
                })
            }
            // A second Enter while the request is in flight must not send a
            // second one.
            SetupStep::Working => None,
        }
    }

    /// Step back, or report that the overlay should close.
    ///
    /// Escape from the key step returns to the provider list rather than
    /// closing, so a mis-selected provider costs one keystroke instead of
    /// reopening and re-navigating.
    pub fn back(&mut self) -> bool {
        match self.step {
            SetupStep::ChooseProvider => true,
            SetupStep::EnterKey => {
                // Cleared on the way out: a key left in state would be
                // rendered as a stale mask if the user returned to the step.
                self.key.clear();
                self.error = None;
                self.step = SetupStep::ChooseProvider;
                false
            }
            SetupStep::Working => true,
        }
    }

    /// Report a failure from the runtime and return to the step that can fix
    /// it.
    pub fn fail(&mut self, reason: impl Into<String>) {
        self.error = Some(reason.into());
        self.step = self
            .selected_provider()
            .filter(|provider| provider.needs_key)
            .map_or(SetupStep::ChooseProvider, |_| SetupStep::EnterKey);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> Vec<ProviderOption> {
        vec![
            ProviderOption::new("openrouter", "Hundreds of models", true, false),
            ProviderOption::new("opencode", "OpenCode Zen", true, true),
            ProviderOption::new("opencode-go", "OpenCode Go", true, true),
            ProviderOption::new("lmstudio", "A local server", false, false),
        ]
    }

    fn at_key_step() -> ProviderSetupState {
        let mut state = ProviderSetupState::new(options());
        assert!(state.advance().is_none());
        assert_eq!(state.step(), SetupStep::EnterKey);
        state
    }

    #[test]
    fn the_first_unconfigured_provider_is_preselected() {
        let mut providers = options();
        providers[0].configured = true;
        let state = ProviderSetupState::new(providers);

        assert_eq!(
            state
                .selected_provider()
                .map(|provider| provider.name.as_str()),
            Some("lmstudio")
        );
    }

    /// A local server authenticates with anything, so a key prompt for it is a
    /// question with no right answer.
    #[test]
    fn a_provider_needing_no_key_submits_immediately() {
        let mut state = ProviderSetupState::new(options());
        state.move_selection(3);

        let submission = state.advance().expect("submits without a key step");

        assert_eq!(submission.name, "lmstudio");
        assert_eq!(submission.api_key, None);
        assert_eq!(state.step(), SetupStep::Working);
    }

    #[test]
    fn an_already_configured_provider_is_refused_with_a_reason() {
        let mut state = ProviderSetupState::new(options());
        state.move_selection(1);

        assert!(state.advance().is_none());
        assert_eq!(state.step(), SetupStep::ChooseProvider);
        assert!(
            state
                .error()
                .expect("a reason")
                .contains("already configured")
        );
    }

    /// The property this module exists for: the key is never rendered, only
    /// its length.
    #[test]
    fn the_key_is_only_ever_shown_as_a_mask() {
        let mut state = at_key_step();
        for character in "sk-or-v1".chars() {
            state.key_push(character);
        }

        let masked = state.masked_key();

        assert_eq!(masked, "••••••••");
        assert!(!masked.contains("sk"), "{masked}");
    }

    #[test]
    fn the_typed_key_reaches_the_submission_once() {
        let mut state = at_key_step();
        for character in "secret".chars() {
            state.key_push(character);
        }

        let submission = state.advance().expect("submits");

        assert_eq!(submission.api_key.expect("a key").expose(), "secret");
        // Taken out of state on submit: nothing left to render or leak.
        assert_eq!(state.masked_key(), "");
    }

    #[test]
    fn backspace_corrects_the_key() {
        let mut state = at_key_step();
        state.key_push('s');
        state.key_push('x');
        state.key_pop();
        state.key_push('k');

        assert_eq!(
            state
                .advance()
                .expect("submits")
                .api_key
                .map(|key| key.expose().to_string()),
            Some("sk".to_string())
        );
    }

    #[test]
    fn an_empty_key_is_refused_rather_than_submitted() {
        let mut state = at_key_step();

        assert!(state.advance().is_none());
        assert_eq!(state.step(), SetupStep::EnterKey);
        assert!(state.error().is_some());
    }

    /// Escape from the key step is a correction, not a cancellation — a
    /// mis-selected provider should cost one keystroke.
    #[test]
    fn escape_from_the_key_step_returns_to_the_list() {
        let mut state = at_key_step();
        state.key_push('s');

        let should_close = state.back();

        assert!(!should_close);
        assert_eq!(state.step(), SetupStep::ChooseProvider);
        assert_eq!(state.masked_key(), "", "the key survived a step back");
    }

    #[test]
    fn escape_from_the_list_closes_the_overlay() {
        let mut state = ProviderSetupState::new(options());

        assert!(state.back());
    }

    /// A second Enter while the request is in flight must not send another.
    #[test]
    fn advancing_while_working_does_nothing() {
        let mut state = at_key_step();
        state.key_push('s');
        state.advance().expect("first submission");

        assert!(state.advance().is_none());
    }

    #[test]
    fn a_failure_returns_to_the_step_that_can_fix_it() {
        let mut state = at_key_step();
        state.key_push('s');
        state.advance().expect("submits");

        state.fail("openrouter rejected that key");

        assert_eq!(state.step(), SetupStep::EnterKey);
        assert!(state.error().expect("a reason").contains("rejected"));
    }

    #[test]
    fn typing_is_ignored_outside_the_key_step() {
        let mut state = ProviderSetupState::new(options());
        state.key_push('s');

        assert_eq!(state.masked_key(), "");
    }
}
