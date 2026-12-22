//! The UI reducer and its encapsulated state.
//!
//! `UiState` owns the mutable UI model and implements the `Reducer` contract:
//! it maps `UiEvent`s (keys, agent events, ticks, bridge commands) onto the
//! model and returns the `UiEffect`s the controller must perform. Reducer
//! branches may delegate a transition to a component or `Screen` intent method;
//! rendering reads the model and never mutates it.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use pluto_engine::agent::AgentEvent;
use pluto_engine::config::{ModelDescriptor, ReasoningEffort};

use crate::ui::command::CommandRegistry;
use crate::ui::components::Behavior;
use crate::ui::components::input::InputBehavior;
use crate::ui::components::palette::PaletteBehavior;
use crate::ui::components::transcript::TranscriptHistoryState;
use crate::ui::contract::{Effects, Key, PlutoEvent, Reducer, UiCommand, UiEffect, UiEvent};
use crate::ui::modal::Modal;
use crate::ui::modal::approval::ApprovalAction;
use crate::ui::screen::statusline::{StatusLineConfig, UiLayout};
use crate::ui::screen::{Screen, selection::ModelSwitchError};
use crate::ui::transcript::ActivityDetail;
use crate::ui::view;
use pluto_tui::frame::EmissionState;
use pluto_tui::geometry::inline_content_width;
use pluto_tui::render::ReplayScope;
use pluto_tui::theme::Theme;

const EXIT_CONFIRMATION_WINDOW: Duration = Duration::from_millis(1_500);

/// The owned UI state and reducer.
#[derive(Debug)]
pub struct UiState {
    registry: Arc<CommandRegistry>,
    // Encapsulated: rendering reads via `screen()`, tests via `screen_mut()`,
    // and reducer dispatch delegates mutations through intent methods.
    model: Screen,
    /// Last known terminal size (relayed from UI events for the renderer).
    size: (u16, u16),
}

impl UiState {
    /// A fresh state with the product defaults.
    pub fn new(registry: Arc<CommandRegistry>) -> Self {
        Self {
            registry,
            model: Screen::new(),
            size: (80, 24),
        }
    }

    /// Record the workspace tool-call rows are shown relative to.
    pub fn set_workspace_root(&mut self, root: impl Into<std::path::PathBuf>) {
        self.model.set_workspace_root(root);
    }

    /// Read access for the renderer / compositor.
    pub fn screen(&self) -> &Screen {
        &self.model
    }

    pub fn registry(&self) -> &CommandRegistry {
        &self.registry
    }

    /// Read-write access for tests. NOT for production: the render path
    /// normalizes through `render_frame` and config bootstrap routes through
    /// `apply_config`, so no production caller mutates the model directly.
    #[cfg(test)]
    pub fn screen_mut(&mut self) -> &mut Screen {
        &mut self.model
    }

    /// Bootstrap-only preferences are applied through one value object so
    /// adding another setting does not create another telescoping overload.
    pub fn apply_config(&mut self, defaults: ConfigDefaults<'_>) {
        if let Some(layout) = defaults.layout {
            self.model.set_layout(layout);
        }
        self.model
            .statusline_state_mut()
            .set_config(StatusLineConfig::from_labels_with_order(
                defaults.statusline,
                defaults.statusline_order,
            ));
        if let Some(detail) = defaults.activity_detail {
            self.model.set_activity_detail(detail);
        }
    }

    /// Apply the resolved context-window size to the meter. Bootstrap-time,
    /// like `apply_config`.
    pub fn set_context_limit(&mut self, tokens: u32) {
        self.model.tokens_mut().set_context_limit(tokens);
    }

    /// Record the active agent name. Bootstrap-time write; every later change
    /// goes through `AgentEvent::AgentSwitchAccepted`.
    pub fn set_agent(&mut self, name: String) {
        self.model.selection_mut().set_agent(name);
    }

    pub fn set_agent_catalog(&mut self, agents: Vec<crate::ui::agent_picker::AgentChoice>) {
        self.model.selection_mut().set_agent_catalog(agents);
    }

    pub fn set_provider_catalog(
        &mut self,
        providers: Vec<crate::ui::provider_setup::ProviderOption>,
    ) {
        self.model.selection_mut().set_provider_catalog(providers);
    }

    /// Record the active model id (status line + `default_model` persistence).
    /// Bootstrap-time write; `/model` dispatches go through the reducer instead.
    pub fn set_model(&mut self, id: String) {
        self.model.set_model(id);
    }

    pub fn set_reasoning_effort(&mut self, effort: Option<ReasoningEffort>) {
        self.model.selection_mut().set_reasoning_effort(effort);
    }

    pub fn set_auto_approve(&mut self, enabled: bool) {
        self.model.set_auto_approve(enabled);
    }

    pub fn set_model_catalog(&mut self, models: &BTreeMap<String, ModelDescriptor>) {
        self.model.set_model_catalog(models);
    }

    pub fn mark_model_listing(&mut self, models: &BTreeMap<String, ModelDescriptor>) {
        let listed = {
            let model = self.model.selection().model();
            model.is_empty() || models.contains_key(model)
        };
        self.model.model_refresh_mut().mark_listing(listed);
    }

    pub fn set_model_provider_names(&mut self, providers: Vec<String>) {
        self.model.set_model_provider_names(providers);
    }

    pub fn set_model_refresh_enabled(&mut self, enabled: bool) {
        self.model.model_refresh_mut().set_enabled(enabled);
    }

    pub fn begin_model_refresh(&mut self) {
        self.model.begin_model_refresh();
    }

    /// Cement session identity after bootstrap preferences and before resume.
    pub fn start_session(&mut self, session_id: &str) {
        self.model.start_session(session_id);
    }

    /// Use ASCII lettering in the session header. Must precede
    /// [`UiState::start_session`], which cements it.
    pub fn set_ascii_glyphs(&mut self, ascii: bool) {
        self.model.set_ascii_glyphs(ascii);
    }

    /// Cement a bootstrap-time line under the session header — what the
    /// provider registry found, and what it could not build.
    pub fn note_session(&mut self, message: &str) {
        self.model.cement_session_update(message.to_string());
    }

    /// Start the session unconfigured: refuse prompts and open the provider
    /// form. Bootstrap-time, and only after `start_session`.
    pub fn begin_provider_onboarding(&mut self) {
        self.model.begin_provider_onboarding();
    }

    /// Providers work but nothing is selected: refuse prompts and open the
    /// model picker. Bootstrap-time, like `begin_provider_onboarding`.
    pub fn begin_model_selection(&mut self) {
        self.model.begin_model_selection();
    }

    /// Adopt a provider registry rebuilt mid-session.
    ///
    /// The command registry is replaced along with the model catalog because
    /// `/model`'s completions are built from that catalog: keeping the old
    /// registry would leave the picker offering the models of a session that
    /// no longer exists, and every new model unreachable by name.
    pub fn reload_providers(
        &mut self,
        registry: Arc<CommandRegistry>,
        models: &BTreeMap<String, ModelDescriptor>,
    ) {
        self.registry = registry;
        self.model.set_model_catalog(models);
        let listed = {
            let model = self.model.selection().model();
            model.is_empty() || models.contains_key(model)
        };
        self.model.model_refresh_mut().mark_listing(listed);
        self.model.finish_provider_onboarding();
    }

    /// Publish a catalog refresh without changing onboarding state. Automatic
    /// discovery may complete while a provider form or model picker is open;
    /// refreshing must update its rows without opening another modal or
    /// clearing a prompt block chosen by the current session.
    pub fn publish_model_catalog(
        &mut self,
        registry: Arc<CommandRegistry>,
        models: &BTreeMap<String, ModelDescriptor>,
    ) {
        self.registry = registry;
        self.model.set_model_catalog(models);
        let listed = {
            let model = self.model.selection().model();
            model.is_empty() || models.contains_key(model)
        };
        self.model.model_refresh_mut().mark_listing(listed);
    }

    /// Seed a resumed session's transcript onto a fresh model. Like
    /// `apply_config`, a bootstrap-time write that happens before any reducer
    /// transition — not a reducer path, and never called once the loop runs.
    pub fn restore_transcript(
        &mut self,
        entries: &[pluto_engine::history::HistoryEntry],
        blocks_shown: usize,
    ) {
        self.model.restore_entries(entries, blocks_shown);
    }

    /// Normalize the model into a render-ready frame, applying the
    /// `cement_live` overflow transition ONCE. The single render-time mutation
    /// on the model: callers hand the result to the renderer for pure
    /// emission. Takes the renderer's style context (`theme`) so the
    /// model stays the owner of the mutation.
    pub fn render_frame(&mut self, theme: &Theme, width: u16, height: u16) -> view::Frame {
        let Some(content_width) = inline_content_width(width) else {
            return view::Frame::default();
        };
        view::normalize_with_registry(
            &mut self.model,
            theme,
            content_width,
            height,
            &self.registry,
        )
    }

    /// Read-only live-tail layout used for resize previews. Ordinary updates
    /// use `tracked_frame` so their transcript boundary follows cached layout
    /// metadata without formatting settled history. Unlike `render_frame`, this
    /// never triggers the overflow-to-cement transition.
    pub fn preview_frame(&self, theme: &Theme, width: u16, height: u16) -> view::Frame {
        let Some(content_width) = inline_content_width(width) else {
            return view::Frame::default();
        };
        view::layout_live_with_registry(&self.model, content_width, height, theme, &self.registry)
    }

    /// Normalize one update while formatting only newly settled transcript
    /// items. `None` establishes a canonical baseline after startup or replay.
    pub(crate) fn tracked_frame(
        &mut self,
        theme: &Theme,
        width: u16,
        height: u16,
        previous: Option<TranscriptHistoryState>,
    ) -> view::TrackedLayout {
        let Some(content_width) = inline_content_width(width) else {
            return view::TrackedLayout {
                frame: view::Frame::default(),
                history: previous.unwrap_or_default(),
                first_id_prefix: None,
            };
        };
        view::normalize_tracked_with_registry(
            &mut self.model,
            theme,
            content_width,
            height,
            &self.registry,
            previous,
        )
    }

    /// Render the normalized model with its complete cemented transcript and
    /// corresponding history metadata. Overlay repaints index canonical rows,
    /// so their frame and cache must come from this same layout pass.
    pub(crate) fn canonical_tracked_frame(
        &self,
        theme: &Theme,
        width: u16,
        height: u16,
    ) -> view::TrackedLayout {
        let Some(content_width) = inline_content_width(width) else {
            return view::TrackedLayout {
                frame: view::Frame::default(),
                history: TranscriptHistoryState::default(),
                first_id_prefix: None,
            };
        };
        view::layout_tracked_with_registry(
            &self.model,
            content_width,
            height,
            theme,
            &self.registry,
        )
    }

    /// Normalize live overflow once, then render only the capped canonical
    /// history suffix needed by a settled resize reconstruction.
    pub fn reflow_frame(
        &mut self,
        theme: &Theme,
        width: u16,
        height: u16,
        max_rows: Option<usize>,
    ) -> (view::Frame, EmissionState, usize, ReplayScope) {
        let Some(content_width) = inline_content_width(width) else {
            return (
                view::Frame::default(),
                Default::default(),
                0,
                ReplayScope::Complete,
            );
        };
        let mut live = view::normalize_live_with_registry(
            &mut self.model,
            theme,
            content_width,
            height,
            &self.registry,
        );
        let (mut history, emission, formatted_items, scope) =
            view::render_history_tail(&self.model, content_width, theme, max_rows);
        history.append(&mut live.lines);
        live.lines = history;
        (live, emission, formatted_items, scope)
    }

    /// The last-reported terminal size.
    pub fn size(&self) -> (u16, u16) {
        self.size
    }
}

/// Preferences resolved before the interactive loop starts. Borrowed slices
/// keep this value cheap to assemble from `CliConfig`; the copied experiment
/// policy is the only setting the model needs after bootstrap returns.
#[derive(Debug, Default, Clone)]
pub struct ConfigDefaults<'a> {
    pub layout: Option<UiLayout>,
    pub statusline: Option<&'a [String]>,
    pub statusline_order: Option<&'a [String]>,
    pub activity_detail: Option<ActivityDetail>,
}

impl Reducer for UiState {
    type Event = UiEvent;
    type Effect = UiEffect;

    fn reduce(&mut self, event: Self::Event) -> Vec<Self::Effect> {
        self.reduce_at(event, Instant::now())
    }
}

impl UiState {
    fn reduce_at(&mut self, event: UiEvent, now: Instant) -> Effects {
        let effects = match event {
            UiEvent::Key(key) => self.reduce_key(key, now),
            UiEvent::Paste(text) => {
                self.model.composer_mut().clear_exit_confirmation();
                self.reduce_paste(text)
            }
            UiEvent::Resize { width, height } => {
                self.size = (width, height);
                Vec::new()
            }
            UiEvent::Tick => {
                self.model.composer_mut().expire_exit_confirmation(now);
                // Two clocks, deliberately. `now` is monotonic and answers
                // "has this deadline passed"; catalog freshness is a
                // wall-clock age carried across launches in `models.toml`,
                // which a monotonic instant cannot express. Advancing it here
                // keeps every frame reading one instant instead of each row
                // sampling its own.
                self.model
                    .model_refresh_mut()
                    .observe_now(crate::ui::screen::model_refresh::wall_clock_unix());
                if self.model.turn().is_busy() {
                    self.model.tick();
                }
                Vec::new()
            }
            UiEvent::App(PlutoEvent::Agent(agent)) => reduce_agent(&mut self.model, agent),
            UiEvent::App(PlutoEvent::Command(command)) => self.reduce_command(command),
        };
        if effects
            .iter()
            .any(|effect| matches!(effect, UiEffect::Quit | UiEffect::LaunchSession(_)))
        {
            self.model.cement_task_list();
        }
        effects
    }

    /// Dispatch a key event. Controller-level shortcuts (ctrl+c/l/o/r) run
    /// directly; everything else falls through to the region behaviors, which
    /// perform their own pure transitions over the model. Each behavior returns
    /// the effects its transition implies; they are concatenated in dispatch
    /// order (input first, then palette).
    fn reduce_key(&mut self, key: Key, now: Instant) -> Effects {
        if key == Key::Ctrl('c') {
            if self.model.composer().exit_confirmation_active(now) {
                self.model.composer_mut().clear_exit_confirmation();
                return vec![UiEffect::Quit];
            }
            self.model
                .composer_mut()
                .arm_exit_confirmation(now + EXIT_CONFIRMATION_WINDOW);
            return Vec::new();
        }

        // A double press is a deliberate gesture. Any other user key cancels
        // the armed exit, while asynchronous agent/timer/resize traffic does
        // not make the gesture unreliable under a busy stream.
        self.model.composer_mut().clear_exit_confirmation();

        // One precedence, shared with the renderer: keys go to whatever
        // `ui::modal` says is in front. Asking `overlay()` and `approval()` in
        // sequence here is what let this routing disagree with `view::layout`,
        // delivering Enter to a picker the user could not see.
        match self.model.modals().top() {
            Some(Modal::Overlay(_)) => return self.model.handle_overlay_key(key),
            Some(Modal::Approval(_)) => {
                match key {
                    Key::Up => {
                        if let Some(approval) = self.model.modals_mut().approval_mut() {
                            approval.move_selection(-1);
                        }
                    }
                    Key::Down => {
                        if let Some(approval) = self.model.modals_mut().approval_mut() {
                            approval.move_selection(1);
                        }
                    }
                    Key::Enter | Key::Char('y') | Key::Char('Y') => {
                        if matches!(key, Key::Char('y') | Key::Char('Y'))
                            && let Some(approval) = self.model.modals_mut().approval_mut()
                        {
                            approval.select(ApprovalAction::AllowOnce.index());
                        }
                        return confirm_approval(&mut self.model);
                    }
                    Key::Esc | Key::Char('n') | Key::Char('N') => {
                        if let Some(approval) = self.model.modals_mut().approval_mut() {
                            approval.select(ApprovalAction::Reject.index());
                        }
                        return confirm_approval(&mut self.model);
                    }
                    Key::Char(character @ '1'..='4') => {
                        let index = character as usize - '1' as usize;
                        if let Some(approval) = self.model.modals_mut().approval_mut() {
                            approval.select(index);
                        }
                        return confirm_approval(&mut self.model);
                    }
                    Key::Char(_)
                    | Key::Backspace
                    | Key::Tab
                    | Key::BackTab
                    | Key::ShiftUp
                    | Key::ShiftDown
                    | Key::Left
                    | Key::Right
                    | Key::Ctrl(_)
                    | Key::Alt(_)
                    | Key::Home
                    | Key::End
                    | Key::PageUp
                    | Key::PageDown
                    | Key::Delete
                    | Key::Insert
                    | Key::Function(_)
                    | Key::ShiftLeft
                    | Key::ShiftRight => {}
                }
                return Vec::new();
            }
            None => {}
        }
        if self.model.composer().statusline_editor() {
            return PaletteBehavior.handle(key, &mut self.model, &self.registry);
        }
        if key == Key::Enter && self.model.composer().text() == "/statusline" {
            self.model.open_statusline_editor();
            return Vec::new();
        }
        match key {
            Key::Esc if !self.model.composer().palette_visible() => {
                if self.model.turn().is_cancelling() {
                    Vec::new()
                } else if self.model.turn().is_busy() {
                    self.model.begin_cancel();
                    vec![UiEffect::CancelAgent]
                } else {
                    Vec::new()
                }
            }
            // Global agent cycling. Sits alongside the other global chords,
            // below the overlay, approval, and statusline-editor guards above,
            // so BackTab inside the model picker still cycles providers and
            // BackTab at an approval prompt is still swallowed.
            Key::BackTab => self
                .model
                .selection()
                .next_agent()
                .and_then(|name| {
                    self.model
                        .prepare_overlay_effect(UiEffect::RequestAgentSwitch {
                            name,
                            persist: true,
                        })
                })
                .into_iter()
                .collect(),
            Key::Ctrl('l') => {
                let layout = self.model.statusline_state().layout().cycle();
                self.model.set_layout(layout);
                vec![UiEffect::PersistPreferences]
            }
            Key::Ctrl('r' | 'R') => {
                self.model.toggle_reasoning_fold();
                Vec::new()
            }
            Key::Ctrl('o') => {
                self.model.expand_latest();
                Vec::new()
            }
            key => {
                let mut effects = Vec::new();
                effects.extend(InputBehavior.handle(key, &mut self.model, &self.registry));
                // Selecting a non-argument palette command can open a nested
                // editor. Do not feed the opening key back into that editor;
                // otherwise Enter opens and immediately submits it.
                if self.model.composer().statusline_editor() {
                    return effects;
                }
                effects.extend(PaletteBehavior.handle(key, &mut self.model, &self.registry));
                effects
            }
        }
    }

    fn reduce_paste(&mut self, text: String) -> Effects {
        if matches!(self.model.modals().top(), Some(Modal::Overlay(_))) {
            // Bracketed paste arrives as one event rather than a stream of
            // `Key::Char`s. Route it through the active overlay or a pasted
            // credential would fall through to the composer and be cemented
            // into the transcript.
            return text
                .chars()
                .flat_map(|character| self.model.handle_overlay_key(Key::Char(character)))
                .collect();
        }
        let input = format!("{}{}", self.model.composer().text(), text);
        let facts = crate::ui::command::availability::AvailabilityFacts::new(
            self.model.turn().is_busy(),
            self.model.turn().is_cancelling(),
        );
        self.model
            .composer_mut()
            .set_input_with_registry(input, &self.registry, facts);
        Vec::new()
    }

    fn reduce_command(&mut self, command: UiCommand) -> Effects {
        match command {
            UiCommand::Prompt { text, .. } => {
                let facts = crate::ui::command::availability::AvailabilityFacts::new(
                    self.model.turn().is_busy(),
                    self.model.turn().is_cancelling(),
                );
                self.model.composer_mut().set_input_with_registry(
                    text.clone(),
                    &self.registry,
                    facts,
                );
                // Same effects as the direct submit path so the controller can
                // centralize `runner.prompt`; the executor consults
                // `PromptDispatch` to avoid double-submitting when the driver
                // (mock) already called `runner.prompt`.
                match self.model.submit_input() {
                    Some(_) => vec![UiEffect::SubmitPrompt(text)],
                    None => Vec::new(),
                }
            }
            UiCommand::Cancel => {
                // The driver already cancelled the runner (mock pre-cancels);
                // the UI only reconciles its model — no `CancelAgent` effect, or
                // the executor would double-cancel.
                self.model.on_prompt_turn_cancelled();
                Vec::new()
            }
            UiCommand::ProviderSetupFinished(result) => {
                match result {
                    Ok(summary) => self.model.finish_provider_setup(&summary),
                    Err(reason) => self.model.fail_provider_setup(reason),
                }
                Vec::new()
            }
            UiCommand::ResumePicker(sessions) => {
                // The list arrived asynchronously from the runtime; the screen
                // opens the `/resume` overlay now that it has rows to show.
                self.model.open_resume_picker(sessions);
                Vec::new()
            }
            UiCommand::PermissionsPicker(grants) => {
                self.model.open_permissions_picker(grants);
                Vec::new()
            }
            UiCommand::GrantRevoked(id) => {
                // Only now does the row go. Dropping it optimistically on the
                // keystroke would show a grant as revoked that the store still
                // holds, and the next session would honor it.
                self.model.modals_mut().revoke_grant(&id);
                Vec::new()
            }
            UiCommand::DiffScanned(outcomes) => {
                // The engine already rendered each path against the session
                // floor; the screen only turns the outcome list into blocks.
                self.model.cement_session_diff(outcomes);
                Vec::new()
            }
            UiCommand::ModelCatalogRefreshed(report) => {
                self.model.note_model_refresh(&report);
                Vec::new()
            }
            UiCommand::Quit => vec![UiEffect::Quit],
        }
    }
}

fn confirm_approval(screen: &mut Screen) -> Effects {
    let Some(resolution) = screen.confirm_approval() else {
        return Vec::new();
    };
    vec![UiEffect::ResolveApproval {
        request_id: resolution.request_id,
        decision: resolution.decision,
    }]
}

fn reduce_agent(model: &mut Screen, event: AgentEvent) -> Effects {
    match event {
        AgentEvent::ModelSwitchAccepted {
            id,
            reasoning_effort,
            context_tokens,
        } => {
            match model
                .selection_mut()
                .accept_model_switch(id.clone(), reasoning_effort)
            {
                Ok(commit) => {
                    model.invalidate_context_for_model_switch(context_tokens);
                    model.model_refresh_mut().clear_no_longer_listed();
                    // A session held open for want of a selection is now
                    // complete: the engine accepted a model resolved through
                    // the registry, which is the condition the block waited
                    // on.
                    if model.composer().block()
                        == Some(crate::ui::screen::composer::PromptBlock::NoModel)
                    {
                        model.composer_mut().set_block(None);
                    }
                    model.cement_session_metadata_update(commit.persist);
                    commit
                        .persist
                        .then_some(UiEffect::PersistPreferences)
                        .into_iter()
                        .collect()
                }
                Err(ModelSwitchError::MissingPending { id }) => {
                    tracing::warn!(model = %id, "ignored model switch acknowledgement without a pending request");
                    Vec::new()
                }
                Err(ModelSwitchError::Mismatched {
                    requested,
                    received,
                }) => {
                    tracing::warn!(%requested, accepted = %received, "ignored mismatched model switch acknowledgement");
                    Vec::new()
                }
            }
        }
        AgentEvent::ModelSwitchRejected { id, reason } => {
            match model.selection_mut().reject_model_switch(&id) {
                Ok(()) => model.cement_model_switch_rejection(&id, &reason),
                Err(ModelSwitchError::MissingPending { id }) => {
                    tracing::warn!(model = %id, "ignored model switch rejection without a pending request");
                }
                Err(ModelSwitchError::Mismatched {
                    requested,
                    received,
                }) => {
                    tracing::warn!(%requested, rejected = %received, "ignored mismatched model switch rejection");
                }
            }
            Vec::new()
        }
        AgentEvent::AgentSwitchAccepted { agent } => {
            model.accept_agent_switch(agent).into_iter().collect()
        }
        AgentEvent::AgentSwitchQueued { agent } => {
            model.queue_agent_switch(agent);
            Vec::new()
        }
        AgentEvent::AgentSwitchRejected { agent, reason } => {
            model.reject_agent_switch(&agent, reason);
            Vec::new()
        }
        // Everything else is presentation, which `Screen` owns. Enumerated
        // rather than caught by `event =>`: the catch-all here is what let the
        // switch acknowledgements above compile into silence when they were
        // first added.
        event @ (AgentEvent::TextChunk(_)
        | AgentEvent::ReasoningChunk(_)
        | AgentEvent::ToolCallPreparing { .. }
        | AgentEvent::ApprovalRequested { .. }
        | AgentEvent::ToolBatch { .. }
        | AgentEvent::ToolStarted { .. }
        | AgentEvent::ToolResult { .. }
        | AgentEvent::StreamUsage { .. }
        | AgentEvent::AuxiliaryUsage { .. }
        | AgentEvent::ContextSnapshot(_)
        | AgentEvent::BudgetExhausted { .. }
        | AgentEvent::BudgetWarning(_)
        | AgentEvent::PromptTurnComplete { .. }
        | AgentEvent::PromptTurnCancelled
        | AgentEvent::SteerQueued { .. }
        | AgentEvent::SteerApplied { .. }
        | AgentEvent::SteerRejected { .. }
        | AgentEvent::Error(_)
        | AgentEvent::Notice(_)
        | AgentEvent::Progress(_)
        | AgentEvent::ContextCompacting
        | AgentEvent::ContextCompacted { .. }
        | AgentEvent::ContextCompactionFailed { .. }) => {
            model.on_event(event);
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ConfigDefaults, UiState};
    use crate::ui::command::{
        AGENT_SELECT_COMMAND, CompletionItem, LAYOUT_COMMAND, THEME_SELECT_COMMAND, test_registry,
    };
    use crate::ui::contract::{
        Key, PlutoEvent, PromptDispatch, Reducer, SessionLaunch, UiCommand, UiEffect, UiEvent,
    };
    use crate::ui::modal::approval::ApprovalAction;
    use crate::ui::screen::statusline::{StatusLine, UiLayout};
    use crate::ui::screen::test_api::ScreenTestExt;
    use crate::ui::transcript::{ActivityDetail, CementedItem, LiveContent};
    use crate::ui::view;
    use pluto_engine::agent::{
        AgentEvent, ApprovalCall, ApprovalDecision, CompactionFailure, ContextBudgetSource,
        ContextSnapshot, SteerRejection, ToolStatus,
    };
    use pluto_engine::config::{
        CapabilityEvidence, CompactionMode, ModelCapability, ModelDescriptor, ReasoningEffort,
    };
    use pluto_engine::history::MessageId;
    use pluto_engine::tools::ApprovalReason;
    use pluto_tui::theme::Theme;
    const FINAL_PLAN: &str =
        "Notes first.\n\n## Implementation Plan\n\n1. **Edit** src/lib.rs.\n\n- Verify the change.";

    fn state_with_completed_plan() -> UiState {
        let mut state = UiState::new(test_registry());
        state.set_agent("plan".to_string());
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::PromptTurnComplete {
                response: FINAL_PLAN.to_string(),
            },
        )));
        state
    }

    fn sizing_snapshot() -> ContextSnapshot {
        ContextSnapshot {
            context_window_tokens: Some(1_048_576),
            advertised_output_tokens: Some(943_718),
            output_reserve_tokens: Some(65_536),
            safety_tokens: Some(8_192),
            context_limit_tokens: Some(974_848),
            system_prompt_bytes: Some(12_000),
            tool_schema_bytes: Some(6_000),
            plan_bytes: Some(0),
            overhead_bytes: Some(18_000),
            overhead_tokens: Some(6_000),
            history_budget_bytes: Some(2_906_544),
            compaction_threshold_bytes: Some(2_034_580),
            active_pressure_budget_bytes: Some(2_924_544),
            budget_source: ContextBudgetSource::Automatic,
            active_pressure_bytes: 1_200_000,
            archived_history_bytes: 700_000,
            compaction_mode: CompactionMode::Summarize,
            summarization_abandoned: false,
            active_checkpoint_id: Some(MessageId::from(44)),
            checkpoint_covers_through_id: Some(MessageId::from(39)),
            active_summary_covered_entries: Some(18),
            bytes_per_token: 3,
        }
    }

    fn start_turn_with_reasoning(state: &mut UiState, text: &str) {
        state
            .screen_mut()
            .set_model("anthropic/claude-opus-5".to_string());
        state.screen_mut().set_input("show reasoning");
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::SubmitPrompt("show reasoning".into())]
        );
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ReasoningChunk(
            text.to_string(),
        ))));
    }

    fn visible_text(state: &UiState, width: u16) -> Vec<String> {
        view::layout(state.screen(), width, 24, &Theme::dark())
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect()
    }

    #[test]
    fn approval_prompt_captures_keys_and_emits_a_scoped_decision() {
        let mut state = UiState::new(test_registry());
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ApprovalRequested {
                request_id: "call-7".to_string(),
                calls: vec![ApprovalCall {
                    id: "call-7".to_string(),
                    name: "bash".to_string(),
                    args: r#"{"command":"open browser","execution":"host"}"#.to_string(),
                    reason: ApprovalReason::ExplicitHostRequest,
                }],
            },
        )));

        assert!(state.screen().approval().is_some());
        assert_eq!(state.screen().transcript().live(), &LiveContent::Empty);
        assert!(state.reduce(UiEvent::Key(Key::Char('x'))).is_empty());
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Char('y'))),
            vec![UiEffect::ResolveApproval {
                request_id: "call-7".to_string(),
                decision: ApprovalDecision::AllowOnce,
            }]
        );
        assert_eq!(state.screen().pending_approval(), None);
    }

    #[test]
    fn implement_here_submits_only_after_the_switch_is_accepted() {
        let mut state = state_with_completed_plan();
        assert!(state.screen().plan_handoff().is_some());

        assert_eq!(
            state.reduce(UiEvent::Key(Key::Char('1'))),
            vec![UiEffect::RequestAgentSwitch {
                name: "build".to_string(),
                persist: false,
            }]
        );
        assert!(state.screen().plan_handoff().is_none());

        assert_eq!(
            state.reduce(UiEvent::App(PlutoEvent::Agent(
                AgentEvent::AgentSwitchAccepted {
                    agent: "build".to_string(),
                },
            ))),
            vec![UiEffect::SubmitPrompt(
                "Implement the approved plan from the preceding plan response. Use the available build tools, make the changes, and carry the work through verification.".to_string(),
            )]
        );
    }

    #[test]
    fn rejected_plan_handoff_does_not_submit_or_change_the_agent() {
        let mut state = state_with_completed_plan();
        state.reduce(UiEvent::Key(Key::Char('1')));

        assert!(
            state
                .reduce(UiEvent::App(PlutoEvent::Agent(
                    AgentEvent::AgentSwitchRejected {
                        agent: "build".to_string(),
                        reason: "unknown agent".to_string(),
                    },
                )))
                .is_empty()
        );
        assert_eq!(state.screen().selection().agent(), "plan");
        assert!(state.screen().plan_handoff().is_none());
    }

    #[test]
    fn new_session_handoff_returns_a_clean_typed_launch_request() {
        let mut state = state_with_completed_plan();
        state.reduce(UiEvent::Key(Key::Down));
        let effects = state.reduce(UiEvent::Key(Key::Enter));

        let [
            UiEffect::LaunchSession(SessionLaunch::Fresh {
                session_id,
                agent,
                initial_prompt,
            }),
        ] = effects.as_slice()
        else {
            panic!("expected a fresh-session launch request: {effects:?}");
        };
        assert!(!session_id.is_empty());
        assert_eq!(agent, "build");
        assert_eq!(
            initial_prompt.markdown(),
            "## Implementation Plan\n\n1. **Edit** src/lib.rs.\n\n- Verify the change."
        );
        assert_eq!(state.screen().selection().agent(), "plan");
        assert!(state.screen().plan_handoff().is_none());
    }

    #[test]
    fn modifying_a_plan_returns_to_the_empty_composer_without_provider_work() {
        let mut state = state_with_completed_plan();
        state.reduce(UiEvent::Key(Key::Char('3')));

        assert!(state.screen().plan_handoff().is_none());
        assert_eq!(state.screen().composer().text(), "");
        assert!(state.screen().transcript().cemented().iter().any(|item| matches!(
            &item.content,
            LiveContent::Notice(message) if message == "What would you like to change in the plan?"
        )));
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Char('r'))),
            Vec::<UiEffect>::new()
        );
        assert_eq!(state.screen().composer().text(), "r");
    }

    #[test]
    fn escape_dismisses_the_plan_handoff_and_leaves_it_editable() {
        let mut state = state_with_completed_plan();
        assert!(state.reduce(UiEvent::Key(Key::Esc)).is_empty());
        assert!(state.screen().plan_handoff().is_none());
        assert_eq!(state.screen().composer().text(), "");
    }

    #[test]
    fn custom_agents_do_not_receive_plan_handoff_semantics() {
        let mut state = UiState::new(test_registry());
        state.set_agent("review".to_string());
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::PromptTurnComplete {
                response: FINAL_PLAN.to_string(),
            },
        )));

        assert!(state.screen().plan_handoff().is_none());
    }

    #[test]
    fn ordinary_plan_discussion_stays_visible_without_a_handoff_notice() {
        let mut state = UiState::new(test_registry());
        state.set_agent("plan".to_string());
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::TextChunk(
            "## Summary\n\nThe plan is still being considered.".to_string(),
        ))));
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::PromptTurnComplete {
                response: "## Summary\n\nThe plan is still being considered.".to_string(),
            },
        )));

        assert!(state.screen().plan_handoff().is_none());
        assert!(
            state
                .screen()
                .transcript()
                .cemented()
                .iter()
                .any(|item| matches!(
                    &item.content,
                    LiveContent::Markdown(message)
                        if message == "## Summary\n\nThe plan is still being considered."
                ))
        );
        assert!(
            !state
                .screen()
                .transcript()
                .cemented()
                .iter()
                .any(|item| matches!(
                    &item.content,
                    LiveContent::Notice(message) if message.contains("not finalized")
                ))
        );
    }

    /// The name claims the prompt *explains*, so the body has to read the
    /// prompt.
    ///
    /// Asserting that the `ApprovalReason` round-tripped onto the reducer is not
    /// enough: that holds for any wording at all, including a bare "no sandbox
    /// runner is configured" that says nothing about the command and reads
    /// identically on every prompt in the default setup. A test named for a
    /// rendered explanation has to fail when the explanation is useless.
    #[test]
    fn approval_prompt_explains_when_the_sandbox_backend_is_missing() {
        let mut state = UiState::new(test_registry());
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ApprovalRequested {
                request_id: "sandbox-1".to_string(),
                calls: vec![ApprovalCall {
                    id: "sandbox-1".to_string(),
                    name: "bash".to_string(),
                    args: r#"{"command":"printf retained"}"#.to_string(),
                    reason: ApprovalReason::SandboxUnavailable,
                }],
            },
        )));

        let approval = state.screen().approval().expect("approval state");
        assert_eq!(approval.calls().len(), 1);
        assert_eq!(
            approval.calls()[0].reason,
            ApprovalReason::SandboxUnavailable
        );
        assert!(approval.calls()[0].args.contains("printf retained"));

        let rendered =
            crate::ui::view::layout(state.screen(), 80, 24, &pluto_tui::theme::Theme::dark())
                .lines
                .iter()
                .map(|line| line.plain_text())
                .collect::<Vec<_>>()
                .join("\n");

        assert!(
            rendered.contains("printf retained"),
            "the prompt must show the command being decided on: {rendered}"
        );
        assert!(
            rendered.contains("runs directly on your machine"),
            "the prompt must say what approving does: {rendered}"
        );
        // The old wording named a configuration key instead of a consequence.
        // Pinned by absence so it cannot drift back in unnoticed.
        assert!(
            !rendered.contains("configured"),
            "the prompt explains a consequence, not a configuration fact: {rendered}"
        );
    }

    /// The `/resume` list arrives as a bridge command, and the reducer must
    /// open the picker from it — the model cannot read the store itself.
    #[test]
    fn resume_picker_command_opens_the_session_picker_overlay() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().start_session("current");

        let sessions = vec![crate::ui::session_picker::SessionChoice::new(
            "past",
            "an older task",
            3,
        )];
        let effects = state.reduce(UiEvent::App(PlutoEvent::Command(UiCommand::ResumePicker(
            sessions,
        ))));

        assert!(effects.is_empty());
        let picker = state
            .screen()
            .session_picker()
            .expect("session picker open");
        assert_eq!(picker.current_id(), Some("current"));
        assert_eq!(picker.selection().as_deref(), Some("past"));
    }

    /// An approval that lands while a picker is open must be the modal that
    /// *both* renders and receives keys. It was neither consistently: the
    /// renderer checked `approval` first (`view/layout.rs`) while key routing
    /// checked `overlay` first (`reduce_key`), so the terminal showed the
    /// approval prompt while Enter was delivered to the invisible session
    /// picker — approving a tool by resuming a session.
    ///
    /// The state is reachable because `ApprovalRequested` arrives asynchronously
    /// and never consults the overlay, so this is not a hypothetical ordering.
    #[test]
    fn an_approval_over_an_open_picker_renders_and_routes_to_the_same_modal() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().start_session("current");
        state.reduce(UiEvent::App(PlutoEvent::Command(UiCommand::ResumePicker(
            vec![crate::ui::session_picker::SessionChoice::new(
                "past",
                "an older task",
                3,
            )],
        ))));
        assert!(
            state.screen().session_picker().is_some(),
            "precondition: the /resume picker is open"
        );

        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ApprovalRequested {
                request_id: "call-9".to_string(),
                calls: vec![ApprovalCall {
                    id: "call-9".to_string(),
                    name: "bash".to_string(),
                    args: r#"{"command":"rm -rf /","execution":"host"}"#.to_string(),
                    reason: ApprovalReason::ExplicitHostRequest,
                }],
            },
        )));

        let rendered = view::layout(state.screen(), 80, 24, &Theme::dark())
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        let renders_approval = rendered.contains("call-9") || rendered.contains("bash");
        let renders_picker = rendered.contains("an older task");
        assert!(
            renders_approval != renders_picker,
            "exactly one modal may be on screen, got approval={renders_approval} \
             picker={renders_picker}:\n{rendered}"
        );

        // Whatever is on screen is what Enter must act on.
        let effects = state.reduce(UiEvent::Key(Key::Enter));
        if renders_approval {
            assert!(
                effects
                    .iter()
                    .any(|effect| matches!(effect, UiEffect::ResolveApproval { .. })),
                "the approval is on screen, so Enter must resolve it, got {effects:?}"
            );
            assert!(
                !effects
                    .iter()
                    .any(|effect| matches!(effect, UiEffect::ResumeSession { .. })),
                "Enter reached the invisible session picker and resumed a session: {effects:?}"
            );
        } else {
            assert!(
                effects
                    .iter()
                    .any(|effect| matches!(effect, UiEffect::ResumeSession { .. })),
                "the picker is on screen, so Enter must resume, got {effects:?}"
            );
        }
    }

    #[test]
    fn approval_navigation_emits_a_session_grant_decision() {
        let mut state = UiState::new(test_registry());
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ApprovalRequested {
                request_id: "approval-session".to_string(),
                calls: vec![ApprovalCall {
                    id: "call-session".to_string(),
                    name: "bash".to_string(),
                    args: r#"{"command":"printf retained"}"#.to_string(),
                    reason: ApprovalReason::ExplicitHostRequest,
                }],
            },
        )));

        state.reduce(UiEvent::Key(Key::Down));
        assert_eq!(
            state
                .screen()
                .approval()
                .map(|approval| approval.selected_action()),
            Some(ApprovalAction::AllowSession)
        );
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::ResolveApproval {
                request_id: "approval-session".to_string(),
                decision: ApprovalDecision::AllowSession,
            }]
        );
        assert_eq!(state.screen().pending_approval(), None);
    }

    /// Driven through the real key handler rather than by calling
    /// `confirm_approval` with the action supplied: the question is whether
    /// arrowing to the third row and pressing Enter emits the *durable*
    /// decision, and a test that handed the action over would answer a
    /// different question.
    #[test]
    fn approval_navigation_emits_a_workspace_grant_decision() {
        let mut state = UiState::new(test_registry());
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ApprovalRequested {
                request_id: "approval-workspace".to_string(),
                calls: vec![ApprovalCall {
                    id: "call-workspace".to_string(),
                    name: "bash".to_string(),
                    args: r#"{"command":"printf durable"}"#.to_string(),
                    reason: ApprovalReason::ExplicitHostRequest,
                }],
            },
        )));

        state.reduce(UiEvent::Key(Key::Down));
        state.reduce(UiEvent::Key(Key::Down));
        assert_eq!(
            state
                .screen()
                .approval()
                .map(|approval| approval.selected_action()),
            Some(ApprovalAction::AllowWorkspace)
        );
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::ResolveApproval {
                request_id: "approval-workspace".to_string(),
                decision: ApprovalDecision::AllowWorkspace,
            }]
        );
        assert_eq!(state.screen().pending_approval(), None);
    }

    /// The durable option must not have displaced Reject: the two rows that
    /// were at indices 2 and 3 both moved, and a stale index would turn a
    /// rejection into an approval.
    #[test]
    fn the_new_action_did_not_shift_reject_onto_an_approving_decision() {
        let mut state = UiState::new(test_registry());
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ApprovalRequested {
                request_id: "approval-reject".to_string(),
                calls: vec![ApprovalCall {
                    id: "call-reject".to_string(),
                    name: "bash".to_string(),
                    args: r#"{"command":"printf nope"}"#.to_string(),
                    reason: ApprovalReason::ExplicitHostRequest,
                }],
            },
        )));

        for _ in 0..3 {
            state.reduce(UiEvent::Key(Key::Down));
        }
        assert_eq!(
            state
                .screen()
                .approval()
                .map(|approval| approval.selected_action()),
            Some(ApprovalAction::Reject)
        );
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::ResolveApproval {
                request_id: "approval-reject".to_string(),
                decision: ApprovalDecision::Deny,
            }]
        );
    }

    /// The full `/permissions` round trip through the reducer: the runtime's
    /// listing opens the overlay, Enter emits a revocation, the row survives
    /// until the store confirms, and only then does it go.
    ///
    /// The middle assertion is the point. Dropping the row on the keystroke
    /// would show a grant as revoked while the store still held it, and the
    /// next session would honor a permission the user believes they withdrew.
    #[test]
    fn a_grant_row_survives_until_the_store_confirms_the_revocation() {
        use crate::ui::permissions_picker::GrantChoice;

        let mut state = UiState::new(test_registry());
        state.reduce(UiEvent::App(PlutoEvent::Command(
            UiCommand::PermissionsPicker(vec![
                GrantChoice::new("7", "bash", "cargo test", true, None, "7h 58m"),
                GrantChoice::new("9", "bash", "npm run build", true, None, "2h 10m"),
            ]),
        )));
        assert_eq!(
            state
                .screen()
                .permissions_picker()
                .map(|picker| picker.grants().len()),
            Some(2)
        );

        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::RevokeGrant {
                id: "7".to_string()
            }]
        );
        assert_eq!(
            state
                .screen()
                .permissions_picker()
                .map(|picker| picker.grants().len()),
            Some(2),
            "the row must not disappear before the store confirms"
        );

        state.reduce(UiEvent::App(PlutoEvent::Command(UiCommand::GrantRevoked(
            "7".to_string(),
        ))));
        let picker = state.screen().permissions_picker().expect("still open");
        assert_eq!(picker.grants().len(), 1);
        assert_eq!(picker.grants()[0].id, "9");
    }

    /// Revoking the last grant closes the overlay, rather than leaving an
    /// empty list implying there is still something to revoke.
    #[test]
    fn revoking_the_last_grant_closes_the_permissions_overlay() {
        use crate::ui::permissions_picker::GrantChoice;

        let mut state = UiState::new(test_registry());
        state.reduce(UiEvent::App(PlutoEvent::Command(
            UiCommand::PermissionsPicker(vec![GrantChoice::new(
                "7",
                "bash",
                "cargo test",
                true,
                None,
                "7h 58m",
            )]),
        )));
        state.reduce(UiEvent::Key(Key::Enter));
        state.reduce(UiEvent::App(PlutoEvent::Command(UiCommand::GrantRevoked(
            "7".to_string(),
        ))));

        assert!(state.screen().permissions_picker().is_none());
    }

    #[test]
    fn reject_with_feedback_uses_deny_and_restores_the_composer() {
        let mut state = UiState::new(test_registry());
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ApprovalRequested {
                request_id: "approval-feedback".to_string(),
                calls: vec![ApprovalCall {
                    id: "call-feedback".to_string(),
                    name: "bash".to_string(),
                    args: r#"{"command":"ls -la"}"#.to_string(),
                    reason: ApprovalReason::ExplicitHostRequest,
                }],
            },
        )));

        assert_eq!(
            state.reduce(UiEvent::Key(Key::Char('4'))),
            vec![UiEffect::ResolveApproval {
                request_id: "approval-feedback".to_string(),
                decision: ApprovalDecision::Deny,
            }]
        );
        assert_eq!(state.screen().pending_approval(), None);
        assert!(matches!(
            state.screen().transcript().live(),
            LiveContent::ApprovalRejected { .. }
        ));
    }

    #[test]
    fn submit_returns_submit_prompt_effect() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("hello");
        let effects = state.reduce(UiEvent::Key(Key::Enter));
        assert_eq!(effects, vec![UiEffect::SubmitPrompt("hello".to_string())]);
        assert_eq!(state.screen().composer().text(), ""); // submit clears the buffer
        assert!(state.screen().turn().is_busy());
    }

    #[test]
    fn a_verbose_turn_transitions_from_connecting_to_visible_reasoning() {
        let mut state = UiState::new(test_registry());
        state.apply_config(ConfigDefaults {
            ..ConfigDefaults::default()
        });
        state
            .screen_mut()
            .set_model("anthropic/claude-opus-5".to_string());
        state.screen_mut().set_input("hello");

        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::SubmitPrompt("hello".to_string())]
        );
        assert!(matches!(
            state.screen().transcript().live(),
            LiveContent::Spinner {
                detail: Some(detail),
                ..
            } if detail.provider == "anthropic" && detail.model == "claude-opus-5"
        ));

        // The connection/tool portion of the turn is deliberately much older
        // than the reasoning window. Verbose mode renders the reasoning block
        // and its own window clock without a duplicate state-band headline.
        state.screen_mut().turn_mut().set_tick(2_250);
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ReasoningChunk(
            "Inspecting the workspace.".into(),
        ))));
        assert!(matches!(
            state.screen().transcript().live(),
            LiveContent::Reasoning(_)
        ));
        state.screen_mut().turn_mut().set_tick(2_263);
        let frame = view::layout(state.screen(), 80, 24, &Theme::dark());
        assert!(
            frame
                .lines
                .iter()
                .any(|line| line.plain_text().contains("Thinking · 1s")),
            "the live block did not report its reasoning window: {:?}",
            frame
                .lines
                .iter()
                .map(|line| line.plain_text())
                .collect::<Vec<_>>()
        );
        assert!(
            frame
                .lines
                .iter()
                .filter(|line| line.region == pluto_tui::render::Region::StateBand)
                .all(|line| line.plain_text().is_empty()),
            "verbose reasoning rendered duplicate state chrome"
        );

        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::TextChunk(
            "The answer is ready.".into(),
        ))));
        assert!(matches!(
            state.screen().transcript().live(),
            LiveContent::Markdown(_)
        ));
        assert!(
            state
                .screen()
                .transcript()
                .cemented()
                .iter()
                .any(|item| matches!(&item.content, LiveContent::Reasoning(_)))
        );
        assert!(
            !state
                .screen()
                .transcript()
                .cemented()
                .iter()
                .any(|item| matches!(&item.content, LiveContent::ThoughtReceipt { .. }))
        );
    }

    #[test]
    fn ctrl_r_folds_and_restores_the_live_reasoning_segment() {
        let mut state = UiState::new(test_registry());
        let first = "Now **the big one** asks for a `TDZ` check.";
        start_turn_with_reasoning(&mut state, first);

        assert!(state.reduce(UiEvent::Key(Key::Ctrl('r'))).is_empty());
        let folded = visible_text(&state, 80).join("\n");
        assert!(folded.contains("Ctrl+R show details"), "{folded}");
        assert!(!folded.contains("the big one"), "{folded}");

        let continuation = " The constant is declared below.";
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ReasoningChunk(
            continuation.into(),
        ))));
        let LiveContent::Reasoning(reasoning) = state.screen().transcript().live() else {
            panic!("reasoning stopped being live after a stream chunk");
        };
        assert_eq!(reasoning.text(), format!("{first}{continuation}"));
        assert!(reasoning.is_folded());

        let quiet_tick = crate::ui::screen::MODEL_UPDATE_QUIET_AFTER
            .as_millis()
            .div_ceil(crate::ui::contract::TICK_INTERVAL.as_millis())
            as usize;
        for _ in 0..quiet_tick {
            state.reduce(UiEvent::Tick);
        }
        let quiet = visible_text(&state, 80).join("\n");
        assert!(quiet.contains("Waiting for model"), "{quiet}");

        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ReasoningChunk(
            " A fresh chunk.".into(),
        ))));
        let fresh = visible_text(&state, 80).join("\n");
        assert!(fresh.contains("Thinking"), "{fresh}");
        assert!(fresh.contains("Ctrl+R show details"), "{fresh}");

        state.reduce(UiEvent::Key(Key::Ctrl('R')));
        let expanded = visible_text(&state, 80).join("\n");
        assert!(expanded.contains("the big one"), "{expanded}");
        assert!(expanded.contains("Ctrl+R hide details"), "{expanded}");

        state.reduce(UiEvent::Key(Key::Ctrl('r')));
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::TextChunk(
            "Answer starts here.".into(),
        ))));
        let full_thought = format!("{first}{continuation} A fresh chunk.");
        assert!(
            state
                .screen()
                .transcript()
                .cemented()
                .iter()
                .any(|item| matches!(&item.content,
                    LiveContent::Reasoning(reasoning) if reasoning.text() == full_thought
                ))
        );

        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ReasoningChunk(
            "A new reasoning segment.".into(),
        ))));
        let next_segment = visible_text(&state, 80).join("\n");
        assert!(
            next_segment.contains("A new reasoning segment."),
            "{next_segment}"
        );
        assert!(
            !next_segment.contains("Ctrl+R show details"),
            "{next_segment}"
        );
    }

    #[test]
    fn ctrl_r_is_a_noop_when_reasoning_is_compact_or_zen() {
        for (detail, layout) in [
            (ActivityDetail::Compact, UiLayout::Transcript),
            (ActivityDetail::Verbose, UiLayout::Zen),
        ] {
            let mut state = UiState::new(test_registry());
            state.apply_config(ConfigDefaults {
                activity_detail: Some(detail),
                layout: Some(layout),
                ..ConfigDefaults::default()
            });
            start_turn_with_reasoning(&mut state, "A compact or Zen thought.");

            let before = visible_text(&state, 80);
            assert!(state.reduce(UiEvent::Key(Key::Ctrl('r'))).is_empty());
            assert_eq!(visible_text(&state, 80), before);
        }
    }

    #[test]
    fn ctrl_r_keeps_the_model_picker_refresh_action() {
        let mut state = UiState::new(test_registry());
        start_turn_with_reasoning(&mut state, "A picker is open above this thought.");
        state.set_model_refresh_enabled(true);
        state.screen_mut().open_model_picker();

        assert!(matches!(
            state.reduce(UiEvent::Key(Key::Ctrl('R'))).as_slice(),
            [UiEffect::RefreshModels {
                reason: pluto_engine::models::RefreshReason::PickerAction,
                ..
            }]
        ));
        let LiveContent::Reasoning(reasoning) = state.screen().transcript().live() else {
            panic!("model picker replaced the live reasoning segment");
        };
        assert!(!reasoning.is_folded());
    }

    /// The first-run contract: a prompt typed before any provider exists is
    /// refused in the UI, so nothing reaches the engine to come back as
    /// `unknown provider`, and the text stays in the composer.
    #[test]
    fn onboarding_refuses_prompts_and_keeps_the_composer_text() {
        let mut state = UiState::new(test_registry());
        state.start_session("session");
        state.begin_provider_onboarding();
        // The form is open; the user dismisses it and types anyway.
        state.reduce(UiEvent::Key(Key::Esc));
        assert!(state.screen().provider_setup().is_none());

        state.screen_mut().set_input("hello");
        assert_eq!(state.reduce(UiEvent::Key(Key::Enter)), Vec::new());
        assert_eq!(state.screen().composer().text(), "hello");
        assert!(!state.screen().turn().is_busy());

        let refusals = |state: &UiState| {
            state
                .screen()
                .transcript()
                .cemented()
                .iter()
                .filter(|item| {
                    matches!(&item.content, LiveContent::SessionUpdate(message)
                        if message == crate::ui::screen::composer::PromptBlock::NoProvider.refusal())
                })
                .count()
        };
        assert_eq!(refusals(&state), 1);
        // Repeating the answer verbatim is noise, so a second Enter does not
        // cement a second copy.
        assert_eq!(state.reduce(UiEvent::Key(Key::Enter)), Vec::new());
        assert_eq!(refusals(&state), 1);
    }

    /// Onboarding opens the form itself: the remedy is in front of the user
    /// rather than behind a command they would have to know exists. The
    /// explanation is a separate line, so the same form can follow either the
    /// first-run welcome or a list of unusable providers.
    #[test]
    fn onboarding_announces_itself_and_opens_the_provider_form() {
        let mut state = UiState::new(test_registry());
        state.start_session("session");
        state.note_session("No model provider yet");
        state.begin_provider_onboarding();

        assert!(state.screen().provider_setup().is_some());
        assert!(state.screen().transcript().cemented().iter().any(|item| {
            matches!(&item.content, LiveContent::SessionUpdate(message)
                if message == "No model provider yet")
        }));
    }

    /// The predicate the actor loop is started from.
    ///
    /// A reload that produces a working registry does not make the session
    /// answerable: nothing is selected yet, and `run_loop` validates the
    /// active provider before receiving anything — it fails on an unset model
    /// and consumes the input receiver on its way out, so a loop started here
    /// cannot be replaced by a later one. That shipped once: adding the first
    /// provider printed `invalid agent configuration: unknown provider:` and
    /// left the session with no loop at all. The block must survive the
    /// reload and lift only when a model is accepted.
    #[test]
    fn a_provider_reload_without_a_model_keeps_the_session_blocked() {
        let mut state = UiState::new(test_registry());
        state.start_session("session");
        state.begin_provider_onboarding();
        assert_eq!(
            state.screen().prompt_block(),
            Some(crate::ui::screen::composer::PromptBlock::NoProvider)
        );

        let models = std::collections::BTreeMap::from([(
            "provider/model".to_string(),
            ModelDescriptor {
                id: "provider/model".to_string(),
                provider: "provider".to_string(),
                wire_model: "model".to_string(),
                tool_support: CapabilityEvidence::Supported,
                ..Default::default()
            },
        )]);
        state.reload_providers(test_registry(), &models);

        assert_eq!(
            state.screen().prompt_block(),
            Some(crate::ui::screen::composer::PromptBlock::NoModel),
            "a reload with nothing selected must not report the session ready"
        );

        state
            .screen_mut()
            .request_model_switch("provider/model".to_string(), None, false);
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ModelSwitchAccepted {
                id: "provider/model".to_string(),
                reasoning_effort: None,
                context_tokens: 200_000,
            },
        )));

        assert_eq!(
            state.screen().prompt_block(),
            None,
            "an accepted switch resolved to a registered provider, so the session can answer"
        );
    }

    #[test]
    fn busy_enter_queues_separate_steers_and_rejections_restore_them_in_order() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("initial");
        state.reduce(UiEvent::Key(Key::Enter));

        let mut ids = Vec::new();
        for text in ["first steer", "second steer"] {
            state.screen_mut().set_input(text);
            let effects = state.reduce(UiEvent::Key(Key::Enter));
            let [UiEffect::SubmitSteer(request)] = effects.as_slice() else {
                panic!("busy Enter did not submit a steer: {effects:?}");
            };
            ids.push(request.id.clone());
        }
        assert_eq!(state.screen().composer().steers().count(), 2);
        assert!(state.screen().composer().text().is_empty());

        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::SteerRejected {
            id: ids[0].clone(),
            reason: SteerRejection::PromptTurnCancelled,
        })));
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::SteerRejected {
            id: ids[1].clone(),
            reason: SteerRejection::PromptTurnCancelled,
        })));
        assert_eq!(
            state.screen().composer().text(),
            "first steer\n\nsecond steer"
        );
        assert_eq!(state.screen().composer().steers().count(), 0);
    }

    #[test]
    fn pending_steer_is_volatile_until_the_engine_applies_it() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("initial");
        state.reduce(UiEvent::Key(Key::Enter));
        state.screen_mut().set_input("focus the parser");
        let effects = state.reduce(UiEvent::Key(Key::Enter));
        let [UiEffect::SubmitSteer(request)] = effects.as_slice() else {
            panic!("expected steer effect: {effects:?}");
        };
        let id = request.id.clone();

        assert!(!state.screen().transcript().cemented().iter().any(
            |item| matches!(&item.content, LiveContent::Echo(text) if text == "focus the parser")
        ));
        let pending =
            view::layout_with_registry(state.screen(), 80, 30, &Theme::dark(), &test_registry())
                .lines
                .iter()
                .map(|line| line.plain_text())
                .collect::<Vec<_>>()
                .join("\n");
        assert!(pending.contains("focus the parser"));
        assert!(pending.contains("applies before the next model request"));

        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::TextChunk(
            "current answer".to_string(),
        ))));
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::SteerApplied {
            id,
        })));
        assert_eq!(state.screen().composer().steers().count(), 0);
        assert!(state.screen().transcript().cemented().iter().any(
            |item| matches!(&item.content, LiveContent::Echo(text) if text == "focus the parser")
        ));
        let answer = state
            .screen()
            .transcript()
            .cemented()
            .iter()
            .position(|item| matches!(&item.content, LiveContent::Markdown(text) if text == "current answer"))
            .unwrap();
        let steer = state
            .screen()
            .transcript()
            .cemented()
            .iter()
            .position(|item| matches!(&item.content, LiveContent::Echo(text) if text == "focus the parser"))
            .unwrap();
        assert!(
            answer < steer,
            "the completed response must precede its steer"
        );
    }

    /// Progress and terminal outcomes are routed by variant, so the reducer is
    /// where the difference has to hold: a mid-turn diagnostic that clears
    /// `busy` hands the composer back while the model is still streaming, and
    /// the answer that arrives afterwards lands on a turn the UI thinks ended.
    #[test]
    fn progress_keeps_the_turn_busy_where_a_notice_ends_it() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("summarize the file");
        state.screen_mut().submit_input();
        assert!(state.screen().turn().is_busy());

        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Progress(
            "elided 3 earlier tool results".to_string(),
        ))));
        assert!(
            state.screen().turn().is_busy(),
            "a trim is not the end of the turn"
        );

        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Notice(
            "the model request ended without a reply".to_string(),
        ))));
        assert!(
            !state.screen().turn().is_busy(),
            "a reply-less outcome is terminal and must release the composer"
        );
    }

    /// A progress message must settle what the turn has already produced before
    /// cementing itself.
    ///
    /// Cementing straight into scrollback leaves the streamed answer live and
    /// any held tool batch unflushed, so the diagnostic lands above work that
    /// happened before it and the durable transcript reads out of order.
    #[test]
    fn progress_cements_below_the_work_that_preceded_it() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("read the file");
        state.screen_mut().submit_input();
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::TextChunk(
            "before the trim".to_string(),
        ))));
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Progress(
            "elided 2 earlier tool results".to_string(),
        ))));

        let cemented = state.screen().transcript().cemented();
        let answer = cemented
            .iter()
            .position(|item| matches!(&item.content, LiveContent::Markdown(text) if text == "before the trim"))
            .expect("the streamed text must be settled into scrollback");
        let progress = cemented
            .iter()
            .position(|item| matches!(&item.content, LiveContent::Notice(text) if text.contains("elided")))
            .expect("the progress message must reach scrollback");
        assert!(
            answer < progress,
            "the trim notice must follow the text that preceded it: {cemented:#?}"
        );
    }

    #[test]
    fn context_command_renders_the_engine_snapshot_through_the_reducer() {
        let mut state = UiState::new(test_registry());
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ContextSnapshot(sizing_snapshot()),
        )));
        state.screen_mut().set_input("/context");

        assert!(state.reduce(UiEvent::Key(Key::Enter)).is_empty());
        let output = state
            .render_frame(&Theme::dark(), 140, 40)
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");

        for expected in [
            "Context window: 1,048,576 tokens",
            "Prompt occupancy limit: 974,848 tokens",
            "Output reserve: 65,536 tokens (advertised 943,718 tokens; clamped)",
            "Safety reserve: 8,192 tokens",
            "Overhead: system 12,000 B, tool schemas 6,000 B, plan 0 B; total 18,000 B (6,000 tokens)",
            "History budget: 2,906,544 B (automatic model-window budget)",
            "Active request demand before trimming: 1,200,000 B",
            "Active request byte budget: 2,924,544 B",
            "Active history demand used for compaction threshold: 1,182,000 B",
            "Compaction threshold (history only): 2,034,580 B",
            "Durable history retained (including active tail): 700,000 B",
            "Active summary: checkpoint #44 covers through #39 (18 entries)",
            "Sizing ratio prior: 3 bytes/token; calibration deferred, no calibration observations",
            "Compaction mode: summarize",
        ] {
            assert!(
                output.contains(expected),
                "missing {expected:?} in:\n{output}"
            );
        }
        assert!(
            state.screen().transcript().cemented().iter().any(|item| {
                matches!(&item.content, LiveContent::Notice(text) if text.contains("Context window:"))
            }),
            "the command result is an immutable transcript record"
        );
    }

    #[test]
    fn context_command_compares_history_demand_to_the_history_threshold() {
        let mut snapshot = sizing_snapshot();
        snapshot.system_prompt_bytes = Some(120_000);
        snapshot.tool_schema_bytes = Some(60_000);
        snapshot.overhead_bytes = Some(180_000);
        snapshot.overhead_tokens = Some(60_000);
        snapshot.active_pressure_bytes = 2_100_000;
        snapshot.active_pressure_budget_bytes = Some(3_086_544);

        let mut state = UiState::new(test_registry());
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ContextSnapshot(snapshot),
        )));
        state.screen_mut().set_input("/context");
        state.reduce(UiEvent::Key(Key::Enter));

        let report = state
            .render_frame(&Theme::dark(), 140, 40)
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            report.contains("Active request demand before trimming: 2,100,000 B"),
            "{report}"
        );
        assert!(
            report.contains("Active history demand used for compaction threshold: 1,920,000 B"),
            "{report}"
        );
        assert!(
            report.contains("Compaction threshold (history only): 2,034,580 B"),
            "{report}"
        );
    }

    #[test]
    fn context_command_before_sizing_reports_absence_without_an_estimate() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("/context");

        assert!(state.reduce(UiEvent::Key(Key::Enter)).is_empty());

        let report = state
            .screen()
            .transcript()
            .cemented()
            .iter()
            .find_map(|item| match &item.content {
                LiveContent::Notice(text) => Some(text.as_str()),
                _ => None,
            })
            .expect("/context records its report in the transcript");
        assert_eq!(
            report,
            "Context sizing has not been measured for the current model yet.\nCompaction mode: reported with the next sizing snapshot"
        );
    }

    #[test]
    fn context_status_uses_the_full_window_and_spends_auxiliary_tokens_separately() {
        let mut state = UiState::new(test_registry());
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ContextSnapshot(sizing_snapshot()),
        )));
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::StreamUsage {
            input_tokens: 53_123,
            output_tokens: 456,
            cached_input_tokens: 0,
            cache_write_tokens: 0,
        })));
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::AuxiliaryUsage {
                usage: Some(pluto_engine::providers::TokenUsage {
                    input_tokens: 1_234,
                    output_tokens: 56,
                    ..Default::default()
                }),
            },
        )));

        let meter = state.screen().tokens();
        assert_eq!(meter.context_limit(), 1_048_576);
        assert_eq!(meter.context_tokens(), 53_123);
        assert_eq!(meter.input_tokens(), 54_357);
        assert_eq!(meter.output_tokens(), 512);
        let status = state
            .render_frame(&Theme::dark(), 140, 40)
            .lines
            .iter()
            .filter(|line| line.region == pluto_tui::render::Region::Status)
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(status.contains("53.1k/1.05M"), "{status}");
        assert!(!status.contains("demand"), "{status}");

        let mut abandoned = sizing_snapshot();
        abandoned.summarization_abandoned = true;
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ContextSnapshot(abandoned),
        )));
        let status = state
            .render_frame(&Theme::dark(), 140, 40)
            .lines
            .iter()
            .filter(|line| line.region == pluto_tui::render::Region::Status)
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(status.contains("summary stopped"), "{status}");

        state.screen_mut().set_input("/context");
        state.reduce(UiEvent::Key(Key::Enter));
        let report = state
            .render_frame(&Theme::dark(), 140, 40)
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            report.contains("Summarization: disabled for this session after repeated failures"),
            "{report}"
        );
    }

    #[test]
    fn context_status_does_not_invent_a_limit_when_the_snapshot_has_none() {
        let mut state = UiState::new(test_registry());
        state.set_context_limit(128_000);
        let mut snapshot = sizing_snapshot();
        snapshot.context_window_tokens = None;
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ContextSnapshot(snapshot),
        )));
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::StreamUsage {
            input_tokens: 53_123,
            output_tokens: 456,
            cached_input_tokens: 0,
            cache_write_tokens: 0,
        })));

        let status = state
            .render_frame(&Theme::dark(), 140, 40)
            .lines
            .iter()
            .filter(|line| line.region == pluto_tui::render::Region::Status)
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(status.contains("53.1k/?"), "{status}");
        assert!(!status.contains("53.1k/200k"), "{status}");
        assert!(!status.contains("53.1k/128k"), "{status}");
        assert!(!status.contains("53.1k/974.8k"), "{status}");
        assert!(!status.contains("demand"), "{status}");
    }

    #[test]
    fn context_command_keeps_the_live_summary_indicator_visible_while_busy() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("continue working");
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::SubmitPrompt("continue working".into())]
        );
        assert!(state.screen().turn().is_busy());

        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ContextSnapshot(sizing_snapshot()),
        )));
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ContextCompacting,
        )));
        assert!(state.screen().context_state().is_compacting());

        state.screen_mut().set_input("/context");
        assert!(state.reduce(UiEvent::Key(Key::Enter)).is_empty());
        assert!(state.screen().turn().is_busy());
        assert!(state.screen().context_state().is_compacting());

        let frame = state.render_frame(&Theme::dark(), 120, 30);
        let rendered = frame
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        let status = frame
            .lines
            .iter()
            .filter(|line| line.region == pluto_tui::render::Region::Status)
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            rendered.contains("Context window: 1,048,576 tokens"),
            "{rendered}"
        );
        assert!(status.contains("Summarizing context…"), "{status}");
        assert!(state.screen().turn().is_busy());
        assert!(state.screen().context_state().is_compacting());
    }

    #[test]
    fn compaction_status_is_live_even_when_statusline_is_hidden_then_cements_outcome() {
        let mut state = UiState::new(test_registry());
        state.apply_config(ConfigDefaults {
            layout: Some(crate::ui::screen::statusline::UiLayout::Zen),
            statusline: Some(&[]),
            ..ConfigDefaults::default()
        });
        state.screen_mut().set_input("work through the task");
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::SubmitPrompt("work through the task".into())]
        );
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ContextCompacting,
        )));

        let busy = state
            .render_frame(&Theme::dark(), 100, 24)
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(busy.contains("Summarizing context…"), "{busy}");
        assert!(state.screen().turn().is_busy());
        assert!(!state.screen().transcript().cemented().iter().any(|item| {
            matches!(&item.content, LiveContent::Notice(text) if text == "Summarizing context…")
        }));

        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ContextCompacted {
                reclaimed_bytes: 120_000,
                covered_entries: 8,
            },
        )));
        let settled = state
            .render_frame(&Theme::dark(), 100, 24)
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!settled.contains("Summarizing context…"), "{settled}");
        assert!(settled.contains("Context summarized: 8 earlier entries replaced"));
        assert!(state.screen().turn().is_busy());

        let mut fallback = UiState::new(test_registry());
        fallback.screen_mut().set_input("work through the task");
        fallback.reduce(UiEvent::Key(Key::Enter));
        fallback.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ContextCompacting,
        )));
        fallback.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ContextCompactionFailed {
                reason: CompactionFailure::Provider("timed out".into()),
                elided: 2,
                dropped: 1,
            },
        )));
        let fallback_view = fallback
            .render_frame(&Theme::dark(), 120, 24)
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!fallback_view.contains("Summarizing context…"));
        assert!(fallback_view.contains("Context summarization failed"));
        assert!(fallback_view.contains("Trimmed instead: elided 2 tool results,"));
        assert!(fallback_view.contains("dropped 1 messages"));
        assert!(fallback.screen().turn().is_busy());
    }

    #[test]
    fn legacy_compact_auto_alias_preserves_the_active_turn_and_keeps_blocking_steers() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("continue working");
        state.reduce(UiEvent::Key(Key::Enter));
        assert!(state.screen().turn().is_busy());

        state.screen_mut().set_input("/compact auto");
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::SetCompaction(CompactionMode::Trim)]
        );
        assert!(state.screen().turn().is_busy());
        assert_eq!(
            state.screen().context_state().mode(),
            Some(CompactionMode::Trim)
        );

        state.screen_mut().set_input("keep going");
        assert!(matches!(
            state.reduce(UiEvent::Key(Key::Enter)).as_slice(),
            [UiEffect::SubmitSteer(_)]
        ));
        assert!(state.screen().turn().is_busy());
    }

    #[test]
    fn an_in_flight_snapshot_does_not_revert_a_new_compaction_mode() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("continue working");
        state.reduce(UiEvent::Key(Key::Enter));
        assert!(state.screen().turn().is_busy());

        state.screen_mut().set_input("/compact off");
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::SetCompaction(CompactionMode::Off)]
        );
        assert!(state.screen().turn().is_busy());

        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ContextSnapshot(sizing_snapshot()),
        )));
        assert_eq!(
            state.screen().context_state().mode(),
            Some(CompactionMode::Off)
        );

        state.screen_mut().set_input("/context");
        state.reduce(UiEvent::Key(Key::Enter));
        assert!(state.screen().turn().is_busy());
        assert!(state.screen().transcript().cemented().iter().any(|item| {
            matches!(&item.content, LiveContent::Notice(text) if text.contains("Compaction mode: off"))
        }));
    }

    #[test]
    fn accepted_model_switch_clears_old_context_occupancy_and_snapshot() {
        let mut state = UiState::new(test_registry());
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ContextSnapshot(sizing_snapshot()),
        )));
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::StreamUsage {
            input_tokens: 53_123,
            output_tokens: 456,
            cached_input_tokens: 0,
            cache_write_tokens: 0,
        })));
        state
            .screen_mut()
            .request_model_switch("provider/new-model".to_string(), None, false);

        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ModelSwitchAccepted {
                id: "provider/new-model".to_string(),
                reasoning_effort: None,
                context_tokens: 128_000,
            },
        )));

        assert_eq!(state.screen().tokens().context_tokens(), 0);
        assert_eq!(state.screen().tokens().context_limit(), 128_000);
        assert_eq!(state.screen().tokens().input_tokens(), 53_123);
        assert!(state.screen().context_state().snapshot().is_none());

        let status = state
            .render_frame(&Theme::dark(), 140, 40)
            .lines
            .iter()
            .filter(|line| line.region == pluto_tui::render::Region::Status)
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(status.contains("0/128k"), "{status}");

        let mut next_snapshot = sizing_snapshot();
        next_snapshot.context_window_tokens = Some(256_000);
        next_snapshot.context_limit_tokens = Some(192_000);
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ContextSnapshot(next_snapshot),
        )));
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::StreamUsage {
            input_tokens: 9_876,
            output_tokens: 123,
            cached_input_tokens: 0,
            cache_write_tokens: 0,
        })));
        assert_eq!(state.screen().tokens().context_limit(), 256_000);
        let status = state
            .render_frame(&Theme::dark(), 140, 40)
            .lines
            .iter()
            .filter(|line| line.region == pluto_tui::render::Region::Status)
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(status.contains("9.8k/256k"), "{status}");
        assert!(!status.contains("9.8k/192k"), "{status}");
    }

    #[test]
    fn escape_starts_cancelling_without_declaring_idle() {
        // Regression for the P1 defect: cancellation used to clear `busy`
        // immediately, so the UI looked idle/ready while the engine was
        // still tearing down — and a prompt submitted in that window was
        // silently dropped by the engine's FSM. It must now enter an
        // explicit `Cancelling` state that stays busy (composer locked)
        // until `AgentEvent::PromptTurnCancelled` confirms the engine caught up.
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("x");
        state.screen_mut().submit_input(); // busy
        let effects = state.reduce(UiEvent::Key(Key::Esc));
        assert_eq!(effects, vec![UiEffect::CancelAgent]);
        assert!(
            state.screen().turn().is_busy(),
            "cancelling must still read as busy, not idle"
        );
        assert!(state.screen().turn().is_cancelling());
    }

    #[test]
    fn cancelling_drops_a_submitted_prompt_and_locks_the_composer() {
        // The lost-prompt bug: cancel, then submit immediately. Before the
        // fix, `busy` was already false so the composer accepted the new
        // text and emitted `SubmitPrompt`, which the engine's FSM would then
        // silently drop (an `AwaitingLlm`/mid-cancel state ignores a stray
        // `Prompt`). The honest fix is to never accept the submission in the
        // first place: the composer must stay locked until the engine
        // confirms it is actually ready.
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("first");
        state.screen_mut().submit_input();
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolStarted {
            id: "c1".into(),
            name: "bash".into(),
            args: "sleep 30".into(),
        })));
        state.reduce(UiEvent::Key(Key::Esc));
        assert!(state.screen().turn().is_cancelling());

        state
            .screen_mut()
            .set_input("second, typed while cancelling");
        let effects = state.reduce(UiEvent::Key(Key::Enter));

        assert!(
            effects.is_empty(),
            "no SubmitPrompt effect must be emitted while cancelling"
        );
        assert_eq!(
            state.screen().composer().text(),
            "second, typed while cancelling",
            "the composer must not silently clear text it refused to submit"
        );
        assert!(state.screen().turn().is_cancelling());
    }

    #[test]
    fn turn_cancelled_recovers_the_composer() {
        // Recovery: once the engine confirms with `PromptTurnCancelled`, the
        // composer must accept submissions normally again.
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("x");
        state.screen_mut().submit_input();
        state.reduce(UiEvent::Key(Key::Esc));
        assert!(state.screen().turn().is_cancelling());

        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::PromptTurnCancelled,
        )));
        assert!(!state.screen().turn().is_busy());
        assert!(!state.screen().turn().is_cancelling());

        state.screen_mut().set_input("retry");
        let effects = state.reduce(UiEvent::Key(Key::Enter));
        assert_eq!(effects, vec![UiEffect::SubmitPrompt("retry".to_string())]);
    }

    #[test]
    fn stray_events_while_cancelling_do_not_downgrade_to_busy() {
        // The old task can still have events queued ahead of its own
        // cancellation (a text chunk sent before the CancellationToken took
        // effect, a tool result racing the abort). Those must not knock the
        // composer from `Cancelling` back to plain `Busy` — only
        // `PromptTurnCancelled` may clear it, or a race between an in-flight chunk
        // and the confirmation would silently re-arm submission early.
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("x");
        state.screen_mut().submit_input();
        state.reduce(UiEvent::Key(Key::Esc));
        assert!(state.screen().turn().is_cancelling());

        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::TextChunk(
            "tail end".to_string(),
        ))));
        assert!(
            state.screen().turn().is_cancelling(),
            "a stray in-flight chunk must not downgrade Cancelling to Busy"
        );
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolResult {
            id: "c1".into(),
            name: "bash".into(),
            output: "cancelled".into(),
            status: ToolStatus::Cancelled,
        })));
        assert!(matches!(
            &state.screen().transcript().live(),
            LiveContent::Spinner { label, .. } if label == "Cancelling"
        ));

        let effects = state.reduce(UiEvent::Key(Key::Enter));
        assert!(
            effects.is_empty(),
            "the composer must still refuse submission after the stray event"
        );
    }

    #[test]
    fn repeated_escape_while_cancelling_does_not_double_cancel() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("x");
        state.screen_mut().submit_input();
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Esc)),
            vec![UiEffect::CancelAgent]
        );
        assert!(
            state.reduce(UiEvent::Key(Key::Esc)).is_empty(),
            "a second Escape before PromptTurnCancelled must not re-emit CancelAgent"
        );
        assert!(state.screen().turn().is_cancelling());
    }

    #[test]
    fn ctrl_c_requires_a_second_press_inside_the_window() {
        let mut state = UiState::new(test_registry());
        let now = std::time::Instant::now();
        assert!(
            state
                .reduce_at(UiEvent::Key(Key::Ctrl('c')), now)
                .is_empty()
        );
        assert!(state.screen().composer().exit_confirmation_visible());
        assert_eq!(
            state.reduce_at(
                UiEvent::Key(Key::Ctrl('c')),
                now + std::time::Duration::from_millis(500),
            ),
            vec![UiEffect::Quit]
        );
        assert!(!state.screen().composer().exit_confirmation_visible());
    }

    #[test]
    fn expired_ctrl_c_rearms_instead_of_quitting() {
        let mut state = UiState::new(test_registry());
        let now = std::time::Instant::now();
        state.reduce_at(UiEvent::Key(Key::Ctrl('c')), now);
        state.reduce_at(UiEvent::Tick, now + super::EXIT_CONFIRMATION_WINDOW);
        assert!(!state.screen().composer().exit_confirmation_visible());
        assert!(
            state
                .reduce_at(
                    UiEvent::Key(Key::Ctrl('c')),
                    now + super::EXIT_CONFIRMATION_WINDOW,
                )
                .is_empty()
        );
        assert!(state.screen().composer().exit_confirmation_visible());
    }

    #[test]
    fn other_user_input_disarms_exit_but_agent_events_do_not() {
        let mut state = UiState::new(test_registry());
        let now = std::time::Instant::now();
        state.reduce_at(UiEvent::Key(Key::Ctrl('c')), now);
        state.reduce_at(
            UiEvent::App(PlutoEvent::Agent(AgentEvent::StreamUsage {
                input_tokens: 1,
                output_tokens: 2,
                cached_input_tokens: 0,
                cache_write_tokens: 0,
            })),
            now,
        );
        assert!(state.screen().composer().exit_confirmation_visible());

        state.reduce_at(UiEvent::Key(Key::Char('x')), now);
        assert!(!state.screen().composer().exit_confirmation_visible());
        state.reduce_at(UiEvent::Key(Key::Ctrl('c')), now);
        state.reduce_at(UiEvent::Paste("paste".into()), now);
        assert!(!state.screen().composer().exit_confirmation_visible());
    }

    #[test]
    fn ctrl_c_arms_exit_without_cancelling_a_busy_turn() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("busy");
        state.screen_mut().submit_input();

        assert!(state.reduce(UiEvent::Key(Key::Ctrl('c'))).is_empty());
        assert!(state.screen().turn().is_busy());
        assert!(!state.screen().turn().is_cancelling());
    }

    #[test]
    fn theme_command_emits_set_theme_effect() {
        let mut state = UiState::new(test_registry());
        for c in "/theme light".chars() {
            state.screen_mut().push_char(c);
        }
        let effects = state.reduce(UiEvent::Key(Key::Enter));
        assert_eq!(effects.len(), 2);
        assert!(matches!(&effects[0], UiEffect::SetTheme { .. }));
        assert!(matches!(&effects[1], UiEffect::PersistPreferences));
    }

    #[test]
    fn model_picker_selects_effort_and_enter_persists() {
        let mut state = UiState::new(test_registry());
        let models = std::collections::BTreeMap::from([
            (
                "dragfire/gpt-5.4".to_string(),
                ModelDescriptor {
                    id: "dragfire/gpt-5.4".to_string(),
                    provider: "dragfire".to_string(),
                    wire_model: "gpt-5.4".to_string(),
                    capabilities: vec![ModelCapability::Thinking],
                    support_efforts: vec![
                        ReasoningEffort::Low,
                        ReasoningEffort::High,
                        ReasoningEffort::Xhigh,
                    ],
                    display_name: None,
                    max_context_size: None,
                    max_output_size: None,
                    reasoning_key: None,
                    reasoning_style: pluto_engine::config::ReasoningStyle::Flat,
                    tool_support: CapabilityEvidence::Supported,
                    ..Default::default()
                },
            ),
            (
                "opencode/sonnet".to_string(),
                ModelDescriptor {
                    id: "opencode/sonnet".to_string(),
                    provider: "opencode".to_string(),
                    wire_model: "sonnet".to_string(),
                    display_name: None,
                    capabilities: Vec::new(),
                    support_efforts: Vec::new(),
                    max_context_size: None,
                    max_output_size: None,
                    reasoning_key: None,
                    tool_support: CapabilityEvidence::Supported,
                    ..Default::default()
                },
            ),
        ]);
        state.set_model("dragfire/gpt-5.4".to_string());
        state.set_reasoning_effort(Some(ReasoningEffort::High));
        state.set_model_catalog(&models);
        state.screen_mut().open_model_picker();

        assert_eq!(state.screen().model_picker().unwrap().providers()[0], "All");
        state.reduce(UiEvent::Key(Key::Right));
        // Enter saves the selection as the new default; Alt+S applies it for
        // this session only. That way round and not the other: on the default
        // key, trying a model out would rewrite the user's hand-authored
        // `config.toml`.
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::RequestModelSwitch {
                id: "dragfire/gpt-5.4".to_string(),
                reasoning_effort: Some(ReasoningEffort::Xhigh),
                persist: true,
            }]
        );
        assert!(state.screen().model_picker().is_none());

        // Enter persisted the request, so the acknowledgement must carry the
        // write through to `PersistPreferences`.
        assert_eq!(
            state.reduce(UiEvent::App(PlutoEvent::Agent(
                AgentEvent::ModelSwitchAccepted {
                    id: "dragfire/gpt-5.4".to_string(),
                    reasoning_effort: Some(ReasoningEffort::Xhigh),
                    context_tokens: 1_048_576,
                }
            ))),
            vec![UiEffect::PersistPreferences]
        );
        assert_eq!(state.screen().selection().model(), "dragfire/gpt-5.4");
        assert_eq!(
            state.screen().selection().reasoning_effort(),
            Some(ReasoningEffort::Xhigh)
        );
    }

    #[test]
    fn published_catalog_marks_an_unavailable_default_without_switching_it() {
        let registry = test_registry();
        let mut state = UiState::new(registry.clone());
        state.set_model("provider/missing".to_string());
        let models = std::collections::BTreeMap::from([(
            "provider/available".to_string(),
            ModelDescriptor {
                id: "provider/available".to_string(),
                provider: "provider".to_string(),
                wire_model: "available".to_string(),
                tool_support: pluto_engine::config::CapabilityEvidence::Supported,
                ..Default::default()
            },
        )]);

        state.publish_model_catalog(registry, &models);

        assert_eq!(state.screen().selection().model(), "provider/missing");
        assert!(state.screen().model_refresh().no_longer_listed());
    }

    /// Alt+S is the explicit session-only scope: it applies the highlighted
    /// model without persisting it as the default.
    #[test]
    fn model_picker_alt_s_is_session_only() {
        let mut state = UiState::new(test_registry());
        let models = std::collections::BTreeMap::from([(
            "acme/atlas".to_string(),
            ModelDescriptor {
                id: "acme/atlas".to_string(),
                provider: "acme".to_string(),
                wire_model: "atlas".to_string(),
                display_name: Some("Atlas".to_string()),
                tool_support: CapabilityEvidence::Supported,
                ..Default::default()
            },
        )]);
        state.set_model_catalog(&models);
        state.screen_mut().open_model_picker();

        assert_eq!(
            state.reduce(UiEvent::Key(Key::Alt('s'))),
            vec![UiEffect::RequestModelSwitch {
                id: "acme/atlas".to_string(),
                reasoning_effort: None,
                persist: false,
            }]
        );
    }

    fn state_with_pickers() -> UiState {
        UiState::new(test_registry())
    }

    /// Rendering is gated, but the palette's reducer still has to dispatch the
    /// highlighted command through the production key path.
    #[test]
    fn unified_palette_enter_dispatches_the_highlighted_command() {
        let mut state = state_with_pickers();
        for character in "/yolo".chars() {
            state.reduce(UiEvent::Key(Key::Char(character)));
        }
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::SetAutoApprove(true)]
        );
    }

    #[test]
    fn unified_model_picker_enter_dispatches_the_highlighted_model() {
        let mut state = state_with_pickers();
        let models = std::collections::BTreeMap::from([(
            "acme/atlas".to_string(),
            ModelDescriptor {
                id: "acme/atlas".to_string(),
                provider: "acme".to_string(),
                wire_model: "atlas".to_string(),
                display_name: Some("Atlas".to_string()),
                tool_support: CapabilityEvidence::Supported,
                ..Default::default()
            },
        )]);
        state.set_model_catalog(&models);
        state.screen_mut().open_model_picker();

        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::RequestModelSwitch {
                id: "acme/atlas".to_string(),
                reasoning_effort: None,
                persist: true,
            }]
        );
    }

    #[test]
    fn unified_agent_picker_enter_dispatches_the_highlighted_agent() {
        let mut state = state_with_pickers();
        state.set_agent_catalog(vec![
            crate::ui::agent_picker::AgentChoice::new("build", None, "built-in"),
            crate::ui::agent_picker::AgentChoice::new("plan", None, "built-in"),
        ]);
        state.screen_mut().open_agent_picker();
        state.reduce(UiEvent::Key(Key::Down));

        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::RequestAgentSwitch {
                name: "plan".to_string(),
                persist: true,
            }]
        );
    }

    #[test]
    fn unified_session_picker_enter_dispatches_the_highlighted_session() {
        let mut state = state_with_pickers();
        state.reduce(UiEvent::App(PlutoEvent::Command(UiCommand::ResumePicker(
            vec![
                crate::ui::session_picker::SessionChoice::new("s-1", "first", 1),
                crate::ui::session_picker::SessionChoice::new("s-2", "second", 2),
            ],
        ))));
        state.reduce(UiEvent::Key(Key::Down));

        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::ResumeSession {
                id: "s-2".to_string()
            }]
        );
    }

    #[test]
    fn unified_permissions_picker_enter_dispatches_the_highlighted_grant() {
        let mut state = state_with_pickers();
        state.reduce(UiEvent::App(PlutoEvent::Command(
            UiCommand::PermissionsPicker(vec![
                crate::ui::permissions_picker::GrantChoice::new(
                    "grant-1",
                    "bash",
                    "cargo test",
                    true,
                    None,
                    "7h",
                ),
                crate::ui::permissions_picker::GrantChoice::new(
                    "grant-2",
                    "bash",
                    "cargo check",
                    true,
                    None,
                    "7h",
                ),
            ]),
        )));
        state.reduce(UiEvent::Key(Key::Down));

        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::RevokeGrant {
                id: "grant-2".to_string()
            }]
        );
    }

    /// An overlay consumes input ahead of the composer and palette. This is the
    /// half of the old `active_overlay_consumes_input_before_approval_and_palette`
    /// that was actually about overlays; the approval half of it asserted the
    /// defect — see the test below.
    #[test]
    fn an_active_overlay_consumes_input_before_the_palette() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().open_model_picker();

        assert!(state.reduce(UiEvent::Key(Key::Char('n'))).is_empty());
        assert_eq!(
            state.screen().model_picker().map(|picker| picker.search()),
            Some("n")
        );
        assert!(
            state.screen().composer().text().is_empty(),
            "the key never reached the composer"
        );
    }

    /// The approval is in front of the picker, so it is the approval that
    /// answers.
    ///
    /// Asserted on the rendered frame, not on the key router. A test that only
    /// consults the router restates the routing code: the router can be
    /// perfectly self-consistent while disagreeing with `view::layout` about
    /// which surface is in front, and then `n` typed over a rendered approval
    /// prompt lands in the picker's search box with the approval still pending.
    #[test]
    fn an_approval_answers_ahead_of_the_picker_it_covers() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().open_model_picker();
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ApprovalRequested {
                request_id: "approval-1".into(),
                calls: vec![],
            },
        )));

        let effects = state.reduce(UiEvent::Key(Key::Char('n')));
        assert!(
            matches!(
                effects.as_slice(),
                [UiEffect::ResolveApproval { request_id, .. }] if request_id == "approval-1"
            ),
            "the visible approval is what `n` rejects, got {effects:?}"
        );
        assert_eq!(state.screen().pending_approval(), None);
        assert_eq!(
            state.screen().model_picker().map(|picker| picker.search()),
            Some(""),
            "the covered picker is untouched and still open underneath"
        );
    }

    #[test]
    fn provider_setup_routes_the_key_to_a_masked_effect_only() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_provider_catalog(vec![
            crate::ui::provider_setup::ProviderOption::new(
                "openrouter",
                "Hundreds of models",
                true,
                false,
            ),
        ]);
        state.screen_mut().open_provider_setup();

        assert!(state.screen().composer().text().is_empty());
        assert!(state.reduce(UiEvent::Key(Key::Enter)).is_empty());
        assert!(
            state
                .reduce(UiEvent::Paste("sk-or-test".to_string()))
                .is_empty()
        );
        assert!(state.screen().composer().text().is_empty());
        assert_eq!(
            state
                .screen()
                .provider_setup()
                .expect("provider setup")
                .masked_key(),
            "••••••••••"
        );

        let effects = state.reduce(UiEvent::Key(Key::Enter));
        let [UiEffect::AddProvider { name, api_key }] = effects.as_slice() else {
            panic!("expected one provider effect: {effects:?}");
        };
        assert_eq!(name, "openrouter");
        assert_eq!(api_key.as_ref().expect("key").expose(), "sk-or-test");
        assert!(format!("{effects:?}").contains("<redacted>"));
        assert!(!format!("{effects:?}").contains("sk-or-test"));
        assert_eq!(
            state
                .screen()
                .provider_setup()
                .expect("provider setup")
                .step(),
            crate::ui::provider_setup::SetupStep::Working
        );

        state.reduce(UiEvent::App(PlutoEvent::Command(
            UiCommand::ProviderSetupFinished(Err("bad key".to_string())),
        )));
        assert_eq!(
            state
                .screen()
                .provider_setup()
                .expect("provider setup")
                .step(),
            crate::ui::provider_setup::SetupStep::EnterKey
        );
    }

    #[test]
    fn multiline_paste_keeps_newlines_in_the_composer() {
        let mut state = UiState::new(test_registry());
        let pasted = "const first = 1;\nconst second = 2;\nsecond + first";

        assert!(state.reduce(UiEvent::Paste(pasted.to_string())).is_empty());
        assert_eq!(state.screen().composer().text(), pasted);
    }

    #[test]
    fn escape_closes_an_overlay_without_reaching_the_composer() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().open_model_picker();

        assert!(state.reduce(UiEvent::Key(Key::Esc)).is_empty());
        assert!(state.screen().overlay().is_none());
        assert!(state.screen().composer().text().is_empty());
    }

    #[test]
    fn escape_closes_a_busy_palette_before_interrupting_the_turn() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("busy");
        state.screen_mut().submit_input();
        state
            .screen_mut()
            .set_input_with_registry("/theme", &test_registry());

        assert!(state.screen().composer().palette_visible());
        assert!(state.reduce(UiEvent::Key(Key::Esc)).is_empty());
        assert!(!state.screen().composer().palette_visible());
        assert!(state.screen().turn().is_busy());
        assert!(!state.screen().turn().is_cancelling());

        assert_eq!(
            state.reduce(UiEvent::Key(Key::Esc)),
            vec![UiEffect::CancelAgent]
        );
        assert!(state.screen().turn().is_cancelling());
    }

    #[test]
    fn ctrl_c_exit_confirmation_preserves_an_open_palette() {
        let mut state = UiState::new(test_registry());
        state
            .screen_mut()
            .set_input_with_registry("/theme", &test_registry());

        assert!(state.reduce(UiEvent::Key(Key::Ctrl('c'))).is_empty());
        assert!(state.screen().composer().palette_visible());
        assert_eq!(state.screen().composer().text(), "/theme");
        assert!(state.screen().composer().exit_confirmation_visible());
    }

    #[test]
    fn model_picker_reflow_stays_inline_below_transcript_history() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().start_session("session-id");
        state
            .screen_mut()
            .transcript_mut()
            .push_cemented_for_test(CementedItem::new(
                2,
                LiveContent::Echo("history".to_string()),
            ));
        state.screen_mut().open_model_picker();

        let (frame, emission, formatted, _) = state.reflow_frame(&Theme::dark(), 79, 24, Some(10));
        assert!(
            frame
                .lines
                .iter()
                .any(|line| line.region == pluto_tui::render::Region::Cement)
        );
        assert!(
            frame
                .lines
                .iter()
                .any(|line| line.region == pluto_tui::render::Region::Palette)
        );
        assert!(
            frame
                .lines
                .iter()
                .any(|line| line.region == pluto_tui::render::Region::InputContent)
        );
        assert!(!frame.cement_live);
        assert!(formatted > 0);
        assert!(frame.caret.is_some());
        assert!(emission.emitted_rows > 0);
    }

    #[test]
    fn pending_model_switches_ignore_additional_requests_until_acknowledged() {
        let mut state = UiState::new(test_registry());
        let first = state.screen_mut().request_model_switch(
            "provider/first".into(),
            Some(ReasoningEffort::Low),
            true,
        );
        let second = state.screen_mut().request_model_switch(
            "provider/second".into(),
            Some(ReasoningEffort::High),
            false,
        );

        assert!(first.is_some());
        assert!(second.is_none());
        assert_eq!(state.screen().selection().model(), "");
        assert_eq!(
            state
                .screen()
                .pending_model_switch()
                .map(|intent| intent.id.as_str()),
            Some("provider/first")
        );
    }

    #[test]
    fn mismatched_model_switch_events_do_not_discard_the_pending_request() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().request_model_switch(
            "provider/requested".into(),
            Some(ReasoningEffort::High),
            true,
        );

        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ModelSwitchAccepted {
                id: "provider/stale".into(),
                reasoning_effort: Some(ReasoningEffort::High),
                context_tokens: 200_000,
            },
        )));
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ModelSwitchRejected {
                id: "provider/stale".into(),
                reason: "stale response".into(),
            },
        )));

        assert_eq!(
            state
                .screen()
                .pending_model_switch()
                .map(|intent| intent.id.as_str()),
            Some("provider/requested")
        );
        assert!(state.screen().transcript().cemented().is_empty());
    }

    #[test]
    fn accepted_model_switch_commits_and_persists_after_engine_acknowledgement() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_model("provider/initial".to_string());
        state.screen_mut().start_session("session-id");

        state
            .screen_mut()
            .request_model_switch("provider/accepted".to_string(), None, true);
        let effects = state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ModelSwitchAccepted {
                id: "provider/accepted".to_string(),
                reasoning_effort: None,
                context_tokens: 200_000,
            },
        )));

        assert_eq!(effects, vec![UiEffect::PersistPreferences]);
        assert_eq!(state.screen().selection().model(), "provider/accepted");
        assert!(state.screen().transcript().cemented().iter().any(|item| {
            matches!(
                &item.content,
                LiveContent::SessionUpdate(message)
                    if message == "Model changed to provider/accepted (saved to config)"
            )
        }));
    }

    /// The default scope. `config.toml` is hand-authored and the preference
    /// writer does not preserve its comments, so an ordinary switch must
    /// produce no write at all — not a write that happens to be idempotent.
    #[test]
    fn a_session_scoped_switch_commits_without_persisting_anything() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_model("provider/initial".to_string());
        state.screen_mut().start_session("session-id");

        state
            .screen_mut()
            .request_model_switch("provider/accepted".to_string(), None, false);
        let effects = state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ModelSwitchAccepted {
                id: "provider/accepted".to_string(),
                reasoning_effort: None,
                context_tokens: 200_000,
            },
        )));

        assert!(effects.is_empty(), "{effects:?}");
        assert_eq!(state.screen().selection().model(), "provider/accepted");
        assert!(state.screen().transcript().cemented().iter().any(|item| {
            matches!(
                &item.content,
                LiveContent::SessionUpdate(message)
                    if message == "Model changed to provider/accepted (this session only)"
            )
        }));
    }

    #[test]
    fn rejected_model_switch_keeps_current_model_and_surfaces_notice() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_model("provider/initial".to_string());

        state
            .screen_mut()
            .request_model_switch("provider/rejected".to_string(), None, true);
        let effects = state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ModelSwitchRejected {
                id: "provider/rejected".to_string(),
                reason: "unknown provider".to_string(),
            },
        )));

        assert!(effects.is_empty());
        assert_eq!(state.screen().selection().model(), "provider/initial");
        assert!(state.screen().transcript().cemented().iter().any(|item| {
            matches!(
                &item.content,
                LiveContent::Notice(message)
                    if message == "Model switch to provider/rejected rejected: unknown provider"
            )
        }));
    }

    #[test]
    fn rejected_model_switch_does_not_complete_an_in_flight_turn() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("in flight");
        assert!(state.screen_mut().submit_input().is_some());

        state
            .screen_mut()
            .request_model_switch("provider/rejected".to_string(), None, true);
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ModelSwitchRejected {
                id: "provider/rejected".to_string(),
                reason: "resolver failed".to_string(),
            },
        )));

        assert!(state.screen().turn().is_busy());
        assert!(state.screen().transcript().cemented().iter().any(|item| {
            matches!(&item.content, LiveContent::Notice(message) if message.contains("rejected"))
        }));
    }

    #[test]
    fn clear_command_emits_clear_effect_and_drops_the_transcript() {
        let mut state = UiState::new(test_registry());
        state
            .screen_mut()
            .set_model("opencode/deepseek-v4-flash-free".to_string());
        state.screen_mut().start_session("session-id");
        state
            .screen_mut()
            .transcript_mut()
            .push_cemented_for_test(CementedItem::new(
                2,
                LiveContent::Echo("old conversation".to_string()),
            ));
        for c in "/clear".chars() {
            state.screen_mut().push_char(c);
        }

        let effects = state.reduce(UiEvent::Key(Key::Enter));

        assert_eq!(effects, vec![UiEffect::ClearTranscript]);
        assert_eq!(state.screen().transcript().cemented().len(), 1);
        assert!(matches!(
            state.screen().transcript().cemented()[0].content,
            LiveContent::SessionHeader { .. }
        ));
        assert_eq!(
            state.screen().selection().model(),
            "opencode/deepseek-v4-flash-free",
            "the model survives the clear"
        );
        assert!(state.screen().composer().text().is_empty());
    }

    #[test]
    fn palette_keys_navigate_without_unrelated_effects() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("/");
        assert!(state.screen().composer().palette().is_some());
        // The grouped root opens on the first *available* row, which is a
        // leaf. Right opens groups only, so it must be inert here — drill in
        // by name instead.
        assert!(state.reduce(UiEvent::Key(Key::Right)).is_empty());
        assert_eq!(state.screen().composer().text(), "/");
        for character in "provider".chars() {
            state.reduce(UiEvent::Key(Key::Char(character)));
        }
        assert!(state.reduce(UiEvent::Key(Key::Right)).is_empty());
        assert_eq!(state.screen().composer().text(), "/provider ");
        assert!(state.reduce(UiEvent::Key(Key::Left)).is_empty());
        assert_eq!(state.screen().composer().text(), "/");
        assert!(state.reduce(UiEvent::Key(Key::Esc)).is_empty());
        assert_eq!(state.screen().composer().text(), "/");
        assert!(
            state
                .screen()
                .composer()
                .palette()
                .is_some_and(|palette| palette.dismissed)
        );
    }

    /// Palette navigation wraps at both ends: Up from the first row selects the
    /// last, Down from the last selects the first.
    ///
    /// Driven through the real key path rather than `Screen::palette_step`,
    /// because the wrap is only observable as what the next Enter selects.
    /// Substituting a clamp for the wrap is invisible to every test that calls
    /// `palette_step` directly.
    #[test]
    fn palette_selection_wraps_at_both_ends() {
        let selected = |state: &UiState| {
            state
                .screen()
                .composer()
                .palette()
                .expect("palette open")
                .selected
        };
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("/");
        let last = state.screen().palette_candidates().len() - 1;
        assert!(last > 0, "the wrap is only meaningful with several rows");

        assert_eq!(selected(&state), 0);
        state.reduce(UiEvent::Key(Key::Up));
        assert_eq!(
            selected(&state),
            last,
            "Up from the first row wraps to the last"
        );
        state.reduce(UiEvent::Key(Key::Down));
        assert_eq!(
            selected(&state),
            0,
            "Down from the last row wraps to the first"
        );
    }

    #[test]
    fn palette_enter_executes_leaf_but_group_enter_only_drills_down() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("/provider");
        assert!(state.reduce(UiEvent::Key(Key::Enter)).is_empty());
        assert_eq!(state.screen().composer().text(), "/provider ");
        let mut leaf_state = UiState::new(test_registry());
        leaf_state.screen_mut().set_input("/theme ");
        let effects = leaf_state.reduce(UiEvent::Key(Key::Enter));
        assert_eq!(effects.len(), 2);
        assert_eq!(leaf_state.screen().composer().text(), "");
    }

    #[test]
    fn picker_commands_open_their_picker_on_enter_before_enum_completion() {
        for (command, agent) in [("/agent", true), ("/model", false)] {
            let mut state = UiState::new(test_registry());
            for character in command.chars() {
                state.reduce(UiEvent::Key(Key::Char(character)));
            }

            state.reduce(UiEvent::Key(Key::Enter));

            let overlay = state.screen().overlay().expect("picker overlay");
            assert_eq!(overlay.agent_picker_ref().is_some(), agent, "{command}");
            assert_eq!(overlay.model_picker_ref().is_some(), !agent, "{command}");
            assert!(state.screen().composer().palette().is_none(), "{command}");
        }
    }

    #[test]
    fn picker_commands_open_their_picker_on_right_before_enum_completion() {
        for (command, agent) in [("/agent", true), ("/model", false)] {
            let mut state = UiState::new(test_registry());
            for character in command.chars() {
                state.reduce(UiEvent::Key(Key::Char(character)));
            }

            state.reduce(UiEvent::Key(Key::Right));

            let overlay = state.screen().overlay().expect("picker overlay");
            assert_eq!(overlay.agent_picker_ref().is_some(), agent, "{command}");
            assert_eq!(overlay.model_picker_ref().is_some(), !agent, "{command}");
            assert!(state.screen().composer().palette().is_none(), "{command}");
        }
    }

    /// Headers are presentation-only. Five selectable session entries and
    /// nine configure entries precede `/yolo`, so this fixed key sequence
    /// crosses the inserted headers and must dispatch the selected command,
    /// not the row above it.
    #[test]
    fn palette_root_selection_crosses_a_header_and_dispatches_the_selected_command() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("/");
        for _ in 0..14 {
            state.reduce(UiEvent::Key(Key::Down));
        }

        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::SetAutoApprove(true)]
        );
    }

    /// Match quality chooses the initial row, but the candidate list remains
    /// in display order. This drives the actual key path so a rank-ordered
    /// list cannot make Down appear to move upward across the section header.
    #[test]
    fn palette_root_filtered_navigation_follows_display_order() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("/t");

        let selected = |state: &UiState| {
            state
                .screen()
                .composer()
                .palette()
                .expect("palette open")
                .selected
        };
        assert_eq!(selected(&state), 2);
        assert!(matches!(
            state.screen().palette_candidates().get(selected(&state)),
            Some(CompletionItem::Command(id)) if id.as_str() == THEME_SELECT_COMMAND
        ));

        state.reduce(UiEvent::Key(Key::Down));
        assert_eq!(selected(&state), 3);
        assert!(matches!(
            state.screen().palette_candidates().get(selected(&state)),
            Some(CompletionItem::Command(id)) if id.as_str() == AGENT_SELECT_COMMAND
        ));

        state.reduce(UiEvent::Key(Key::Down));
        assert_eq!(selected(&state), 4);
        assert!(matches!(
            state.screen().palette_candidates().get(selected(&state)),
            Some(CompletionItem::Command(id)) if id.as_str() == LAYOUT_COMMAND
        ));
    }

    #[test]
    fn palette_root_busy_starts_on_the_first_available_command() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("run");
        assert_eq!(state.screen_mut().submit_input().as_deref(), Some("run"));
        state.screen_mut().set_input("/");

        assert!(matches!(
            state
                .screen()
                .composer()
                .palette_selected_item(state.registry()),
                Some(CompletionItem::Command(id)) if id.as_str() == crate::ui::command::CONTEXT_COMMAND
        ));
    }

    /// The grouped renderer inserts section rows, but the reducer still wraps
    /// over the candidate list at both ends. Drive both crossings into Enter
    /// so a highlight-only test cannot miss an off-by-one dispatch.
    #[test]
    fn palette_root_selection_wraps_at_both_ends_without_dispatching_a_header() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("/");
        state.reduce(UiEvent::Key(Key::Up));
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::OpenPermissionsPicker]
        );

        let mut group_state = UiState::new(test_registry());
        group_state.screen_mut().set_input("/");
        group_state.reduce(UiEvent::Key(Key::Up));
        group_state.reduce(UiEvent::Key(Key::Down));
        group_state.reduce(UiEvent::Key(Key::Down));
        assert_eq!(
            group_state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::OpenResumePicker]
        );
    }

    #[test]
    fn palette_root_refuses_turn_destructive_commands_but_queues_agent_switches() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("run");
        assert_eq!(state.screen_mut().submit_input().as_deref(), Some("run"));

        state.screen_mut().set_input("/clear");
        assert!(state.reduce(UiEvent::Key(Key::Enter)).is_empty());
        assert_eq!(state.screen().composer().text(), "/clear");

        state.screen_mut().set_input("/agent plan");
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::RequestAgentSwitch {
                name: "plan".to_string(),
                persist: true,
            }]
        );
    }

    /// A no-match Enter is a prompt submission only under the gated palette.
    /// This drives the reducer entry point rather than calling `submit_input`
    /// with the value whose treatment is under test.
    #[test]
    fn palette_root_no_match_sends_the_slash_text_as_a_prompt() {
        let mut state = UiState::new(test_registry());
        for character in "/retry".chars() {
            state.reduce(UiEvent::Key(Key::Char(character)));
        }

        assert!(state.screen().palette_candidates().is_empty());
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::SubmitPrompt("/retry".to_string())]
        );
        assert!(state.screen().turn().is_busy());
        assert_eq!(state.screen().composer().text(), "");
    }

    #[test]
    fn statusline_palette_uses_space_to_toggle_and_enter_to_commit() {
        let mut state = UiState::new(test_registry());
        for key in "/statusline".chars().map(Key::Char) {
            state.reduce(UiEvent::Key(key));
        }
        state.reduce(UiEvent::Key(Key::Enter));
        assert!(state.screen().composer().statusline_editor());

        assert!(state.reduce(UiEvent::Key(Key::Char(' '))).is_empty());
        assert!(
            !state
                .screen()
                .statusline_visible(crate::ui::screen::statusline::StatusLine::Agent)
        );
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::PersistPreferences]
        );
        assert!(
            !state
                .screen()
                .statusline_visible(crate::ui::screen::statusline::StatusLine::Agent)
        );
        assert!(state.screen().composer().text().is_empty());
    }

    #[test]
    fn selecting_statusline_from_the_root_palette_leaves_the_editor_open() {
        let mut state = UiState::new(test_registry());
        // Typed rather than counted in Downs: the grouped root's row order is
        // the section vocabulary's to change, and a test that counts keystrokes
        // to reach a command breaks on every regrouping without a real defect.
        for character in "/statusline".chars() {
            state.reduce(UiEvent::Key(Key::Char(character)));
        }
        state.reduce(UiEvent::Key(Key::Enter));
        assert!(state.screen().composer().statusline_editor());
        assert_eq!(state.screen().composer().text(), "/statusline ");
    }

    #[test]
    fn shifted_arrows_reorder_statusline_entries_and_keep_them_selected() {
        let mut state = UiState::new(test_registry());
        for key in "/statusline".chars().map(Key::Char) {
            state.reduce(UiEvent::Key(key));
        }
        state.reduce(UiEvent::Key(Key::Enter));

        state.reduce(UiEvent::Key(Key::ShiftDown));
        assert_eq!(
            state
                .screen()
                .statusline_state()
                .effective()
                .order()
                .map(StatusLine::label)
                .collect::<Vec<_>>(),
            vec![
                "layout", "agent", "context", "input", "output", "model", "approval"
            ]
        );
        state.reduce(UiEvent::Key(Key::Char(' ')));
        state.reduce(UiEvent::Key(Key::ShiftDown));
        assert_eq!(
            state
                .screen()
                .statusline_state()
                .effective()
                .order()
                .map(StatusLine::label)
                .collect::<Vec<_>>(),
            vec![
                "layout", "context", "agent", "input", "output", "model", "approval"
            ]
        );
        assert!(!state.screen().statusline_visible(StatusLine::Agent));
    }

    #[test]
    fn statusline_escape_discards_the_draft_and_closes_the_editor() {
        let mut state = UiState::new(test_registry());
        for key in "/statusline".chars().map(Key::Char) {
            state.reduce(UiEvent::Key(key));
        }
        state.reduce(UiEvent::Key(Key::Enter));
        state.reduce(UiEvent::Key(Key::Char(' ')));
        assert!(state.reduce(UiEvent::Key(Key::Esc)).is_empty());
        assert!(!state.screen().composer().statusline_editor());
        assert!(state.screen().composer().palette().is_none());
        assert!(state.screen().composer().text().is_empty());
        assert!(
            state
                .screen()
                .statusline_visible(crate::ui::screen::statusline::StatusLine::Agent)
        );
    }

    #[test]
    fn agent_events_drive_the_model() {
        let mut state = UiState::new(test_registry());
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolStarted {
            id: "t1".to_string(),
            name: "bash".to_string(),
            args: "ls".to_string(),
        })));
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolResult {
            id: "t1".to_string(),
            name: "bash".to_string(),
            output: "x".to_string(),
            status: ToolStatus::Ok,
        })));
        assert!(state.screen().turn().is_busy());
    }

    #[test]
    fn resize_relays_size() {
        let mut state = UiState::new(test_registry());
        state.reduce(UiEvent::Resize {
            width: 100,
            height: 30,
        });
        assert_eq!(state.size(), (100, 30));
    }

    #[test]
    fn resize_preview_does_not_cement_overflowing_live_content() {
        let mut state = UiState::new(test_registry());
        state
            .screen_mut()
            .on_text_chunk("preview remains live".repeat(20));
        let before = state.screen().transcript().cemented().len();
        let _ = state.preview_frame(&Theme::dark(), 12, 2);
        assert_eq!(state.screen().transcript().cemented().len(), before);
        assert!(matches!(
            state.screen().transcript().live(),
            LiveContent::Markdown(_)
        ));
    }

    #[test]
    fn bridge_quit_returns_effect() {
        let mut state = UiState::new(test_registry());
        assert_eq!(
            state.reduce(UiEvent::App(PlutoEvent::Command(UiCommand::Quit))),
            vec![UiEffect::Quit]
        );
    }

    #[test]
    fn quit_effect_cements_an_open_task_list() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().on_event(AgentEvent::ToolStarted {
            id: "plan".into(),
            name: "update_plan".into(),
            args: "{}".into(),
        });
        state.screen_mut().on_event(AgentEvent::ToolResult {
            id: "plan".into(),
            name: "update_plan".into(),
            output: serde_json::json!({
                "items": [{"content": "unfinished", "status": "in_progress"}],
                "done": 0,
                "total": 1
            })
            .to_string(),
            status: ToolStatus::Ok,
        });

        assert_eq!(
            state.reduce(UiEvent::App(PlutoEvent::Command(UiCommand::Quit))),
            vec![UiEffect::Quit]
        );
        assert!(
            state
                .screen()
                .transcript()
                .cemented()
                .iter()
                .any(|item| matches!(
                    &item.content,
                    LiveContent::ToolComplete { name, .. } if name == "update_plan"
                ))
        );
    }

    #[test]
    fn bridge_prompt_returns_same_effects_as_direct_submit() {
        let mut direct = UiState::new(test_registry());
        direct.screen_mut().set_input("hello");
        let direct_effects = direct.reduce(UiEvent::Key(Key::Enter));

        let mut bridged = UiState::new(test_registry());
        let bridged_effects =
            bridged.reduce(UiEvent::App(PlutoEvent::Command(UiCommand::Prompt {
                text: "hello".to_string(),
                dispatch: PromptDispatch::AlreadySubmitted,
            })));

        assert_eq!(bridged_effects, direct_effects);
        assert_eq!(
            bridged_effects,
            vec![UiEffect::SubmitPrompt("hello".to_string())]
        );
        // Both paths leave identical UI state: input cleared, busy.
        assert_eq!(bridged.screen().composer().text(), "");
        assert!(bridged.screen().turn().is_busy());
        assert_eq!(
            direct.screen().composer().text(),
            bridged.screen().composer().text()
        );
        assert_eq!(
            direct.screen().turn().is_busy(),
            bridged.screen().turn().is_busy()
        );
    }

    #[test]
    fn bridge_prompt_dispatch_is_transparent_to_the_reducer() {
        // The reducer returns the same `SubmitPrompt` regardless of dispatch;
        // the executor consults `PromptDispatch` to avoid double-submitting.
        for dispatch in [
            PromptDispatch::SubmitToRunner,
            PromptDispatch::AlreadySubmitted,
        ] {
            let mut state = UiState::new(test_registry());
            let effects = state.reduce(UiEvent::App(PlutoEvent::Command(UiCommand::Prompt {
                text: "x".to_string(),
                dispatch,
            })));
            assert_eq!(effects, vec![UiEffect::SubmitPrompt("x".to_string())]);
            assert!(state.screen().turn().is_busy());
        }
    }

    #[test]
    fn empty_bridge_prompt_emits_no_effect() {
        // Intentional contract (documented, not a fixture gap): an EMPTY bridge
        // prompt yields no `SubmitPrompt` effect. Because the executor only
        // acts (runner submission / prompt record) in response to that effect,
        // an empty prompt can never reach the runner or the session history.
        // The legacy bridge handler saved unconditionally; the reducer contract
        // now guarantees no empty submission.
        let mut state = UiState::new(test_registry());
        let effects = state.reduce(UiEvent::App(PlutoEvent::Command(UiCommand::Prompt {
            text: String::new(),
            dispatch: PromptDispatch::AlreadySubmitted,
        })));
        assert!(effects.is_empty());
        assert!(!state.screen().turn().is_busy());
        assert_eq!(state.screen().composer().text(), "");
    }

    #[test]
    fn bridge_cancel_mutates_model_without_cancel_effect() {
        // The driver pre-cancels the runner; the reducer only reconciles the
        // model, so the executor cannot double-cancel.
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("x");
        state.screen_mut().submit_input();
        let effects = state.reduce(UiEvent::App(PlutoEvent::Command(UiCommand::Cancel)));
        assert!(effects.is_empty());
        assert!(!state.screen().turn().is_busy());
    }

    /// `/diff` reaches the model only as `DiffScanned`; the reducer cements a
    /// themed mutation block per rendered item and a muted notice when nothing
    /// is there.
    #[test]
    fn diff_scanned_cements_mutation_blocks_and_hits_a_notice_when_empty() {
        use pluto_engine::tools::diff::FileDiff;
        use pluto_engine::tools::{ChangeKind, DiffOutcome};

        let mut state = UiState::new(test_registry());
        state.screen_mut().start_session("test-id");
        let outcomes = vec![DiffOutcome::Rendered {
            path: "src/main.rs".to_string(),
            operation: ChangeKind::Modified,
            diff: FileDiff {
                text: "@@ -1,1 +1,2 @@\n-a\n+B\n".to_string(),
                lines_added: 1,
                lines_removed: 1,
                truncated: false,
            },
        }];
        let effects = state.reduce(UiEvent::App(PlutoEvent::Command(UiCommand::DiffScanned(
            outcomes,
        ))));
        assert!(effects.is_empty());

        let rendered =
            crate::ui::view::layout(state.screen(), 80, 24, &pluto_tui::theme::Theme::dark())
                .lines
                .iter()
                .map(|line| line.plain_text())
                .collect::<Vec<_>>()
                .join("\n");
        assert!(rendered.contains("src/main.rs"), "{rendered}");
        assert!(rendered.contains("-a"), "{rendered}");
        assert!(rendered.contains("+B"), "{rendered}");

        // No changes → a muted notice, never an empty view.
        let mut empty = UiState::new(test_registry());
        empty.reduce(UiEvent::App(PlutoEvent::Command(UiCommand::DiffScanned(
            Vec::new(),
        ))));
        assert!(empty.screen().transcript().cemented().iter().any(|item| {
            matches!(&item.content, LiveContent::Notice(message)
                if message == "No workspace changes this session.")
        }));
    }
}
