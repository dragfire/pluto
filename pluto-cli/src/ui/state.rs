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

use pluto_engine::agent::{AgentEvent, SubagentOccupancySnapshot, ToolStatus};
use pluto_engine::config::{ModelDescriptor, ReasoningEffort};
use pluto_engine::identity::SubagentId;

use crate::ui::command::CommandRegistry;
use crate::ui::components::Behavior;
use crate::ui::components::input::InputBehavior;
use crate::ui::components::palette::PaletteBehavior;
use crate::ui::components::transcript::TranscriptHistoryState;
use crate::ui::contract::{Effects, Key, PlutoEvent, Reducer, UiCommand, UiEffect, UiEvent};
use crate::ui::modal::Modal;
use crate::ui::modal::approval::{ApprovalAction, ApprovalAnswers, ApprovalSource, ApprovalState};
use crate::ui::overlay::OverlayState;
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
    /// Child targets rendered in the last committed frame. Esc may cancel a
    /// selected child only after its visible row has supplied that target.
    visible_subagents: Vec<SubagentId>,
    /// Last known terminal size (relayed from UI events for the renderer).
    size: (u16, u16),
    last_background_refresh: Option<Instant>,
}

impl UiState {
    /// A fresh state with the product defaults.
    pub fn new(registry: Arc<CommandRegistry>) -> Self {
        Self {
            registry,
            model: Screen::new(),
            visible_subagents: Vec::new(),
            size: (80, 24),
            last_background_refresh: None,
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

    pub(crate) fn update_subagent_occupancy(
        &mut self,
        occupancy: SubagentOccupancySnapshot,
    ) -> bool {
        self.model.update_subagent_occupancy(occupancy)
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

    pub fn restore_identified_transcript(
        &mut self,
        entries: &[pluto_engine::history::IdentifiedHistoryEntry],
        blocks_shown: usize,
    ) {
        self.model.restore_identified_entries(entries, blocks_shown);
    }

    pub fn restore_subagents(
        &mut self,
        records: impl IntoIterator<Item = pluto_engine::history::SubagentRecord>,
    ) {
        self.model.restore_subagents(records);
    }

    /// Normalize the model into a render-ready frame, applying the
    /// `cement_live` overflow transition ONCE. The single render-time mutation
    /// on the model: callers hand the result to the renderer for pure
    /// emission. Takes the renderer's style context (`theme`) so the
    /// model stays the owner of the mutation.
    pub fn render_frame(&mut self, theme: &Theme, width: u16, height: u16) -> view::Frame {
        let Some(content_width) = inline_content_width(width) else {
            self.visible_subagents.clear();
            return view::Frame::default();
        };
        let (frame, feedback) = view::normalize_with_registry_visibility(
            &mut self.model,
            theme,
            content_width,
            height,
            &self.registry,
        );
        self.apply_layout_feedback(feedback);
        frame
    }

    fn apply_layout_feedback(&mut self, feedback: view::LayoutFeedback) {
        self.visible_subagents = feedback.visible_subagents;
    }

    /// Whether a clock tick changes what is on screen: a busy turn, a live
    /// child's elapsed time and animation, or an expiring exit prompt.
    pub fn tick_needs_draw(&self) -> bool {
        self.model.turn().is_busy()
            || self.model.has_live_subagent()
            || self.model.composer().exit_confirmation_visible()
            || self.model.background_detail_active()
    }

    pub(crate) fn background_tick_refresh_effects(&mut self) -> Vec<UiEffect> {
        let detail_task_id = match self
            .model
            .modals()
            .overlay()
            .and_then(OverlayState::background_jobs_ref)
        {
            Some(state) => state.detail_task_id.clone(),
            None => return Vec::new(),
        };
        let now = Instant::now();
        if let Some(last) = self.last_background_refresh
            && now.duration_since(last) < Duration::from_millis(250)
        {
            return Vec::new();
        }
        self.last_background_refresh = Some(now);
        vec![UiEffect::RefreshBackgroundJobs { detail_task_id }]
    }

    /// Preview layout while terminal geometry is changing. It updates only the
    /// rendered child-target metadata used by Esc routing and the child
    /// session view's body shape used by scrolling; it never triggers the
    /// overflow-to-cement model transition.
    pub fn preview_frame(&mut self, theme: &Theme, width: u16, height: u16) -> view::Frame {
        let Some(content_width) = inline_content_width(width) else {
            self.visible_subagents.clear();
            return view::Frame::default();
        };
        let (frame, mut feedback) = view::layout_live_with_registry_visibility(
            &self.model,
            content_width,
            height,
            theme,
            &self.registry,
        );
        if let Some(body) = feedback.child_session_body.take() {
            self.model.observe_child_session_body(body);
        }
        self.apply_layout_feedback(feedback);
        frame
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
            self.visible_subagents.clear();
            return view::TrackedLayout {
                frame: view::Frame::default(),
                history: previous.unwrap_or_default(),
                first_id_prefix: None,
                feedback: view::LayoutFeedback::default(),
            };
        };
        let mut tracked = view::normalize_tracked_with_registry(
            &mut self.model,
            theme,
            content_width,
            height,
            &self.registry,
            previous,
        );
        let feedback = std::mem::take(&mut tracked.feedback);
        self.apply_layout_feedback(feedback);
        tracked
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
                feedback: view::LayoutFeedback::default(),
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
            self.visible_subagents.clear();
            return (
                view::Frame::default(),
                Default::default(),
                0,
                ReplayScope::Complete,
            );
        };
        let (mut live, feedback) = view::normalize_live_with_registry_visibility(
            &mut self.model,
            theme,
            content_width,
            height,
            &self.registry,
        );
        self.apply_layout_feedback(feedback);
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
/// keep this value cheap to assemble from `CliConfig`.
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
                self.model.advance_subagent_tick();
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
        // sequence here could disagree with `view::layout` and deliver Enter to
        // a picker the user cannot see.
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
                    Key::Enter => return confirm_approval(&mut self.model),
                    Key::Char('y') | Key::Char('Y') => {
                        return choose_approval(&mut self.model, |approval| {
                            approval.select(ApprovalAction::AllowOnce)
                        });
                    }
                    Key::Esc | Key::Char('n') | Key::Char('N') => {
                        return choose_approval(&mut self.model, |approval| {
                            approval.select(ApprovalAction::Reject)
                        });
                    }
                    Key::Char(character @ '1'..='9') => {
                        let index = character as usize - '1' as usize;
                        return choose_approval(&mut self.model, |approval| {
                            approval.select_row(index)
                        });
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
                if let Some(selected) = self.model.selected_subagent()
                    && self.model.selected_subagent_is_live()
                {
                    if self.visible_subagents.contains(selected) {
                        vec![UiEffect::CancelSubagents {
                            ids: vec![selected.clone()],
                        }]
                    } else {
                        Vec::new()
                    }
                } else if self.model.turn().is_cancelling() {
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
            Key::Alt('j') if !self.model.composer().palette_visible() => {
                self.model.cycle_subagent_selection(true);
                Vec::new()
            }
            Key::Alt('k') if !self.model.composer().palette_visible() => {
                self.model.cycle_subagent_selection(false);
                Vec::new()
            }
            Key::Alt('o') if !self.model.composer().palette_visible() => {
                self.model.open_child_session().into_iter().collect()
            }
            Key::Alt('a') if !self.model.composer().palette_visible() => {
                self.model.open_subagent_picker();
                Vec::new()
            }
            Key::Ctrl('l') => {
                let layout = self.model.statusline_state().layout().cycle();
                self.model.set_layout(layout);
                vec![UiEffect::PersistPreferences]
            }
            Key::Ctrl('r' | 'R') => {
                self.model.toggle_reasoning_fold();
                Vec::new()
            }
            Key::Ctrl('o') if !self.model.composer().palette_visible() => {
                if let Some((id, opened)) = self.model.select_subagent_for_inspection() {
                    if opened {
                        self.model
                            .request_subagent_transcript(&id)
                            .into_iter()
                            .collect()
                    } else {
                        Vec::new()
                    }
                } else {
                    self.model.expand_latest();
                    Vec::new()
                }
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
        if let Some(Modal::Overlay(overlay)) = self.model.modals().top()
            && overlay
                .subagent_picker_ref()
                .is_some_and(|picker| picker.editing().is_none())
        {
            return Vec::new();
        }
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
            UiCommand::BackgroundJobsSnapshot {
                session_id,
                snapshot,
                open,
            } => {
                if session_id != self.model.session_id() {
                    Vec::new()
                } else {
                    if open {
                        self.model.open_background_jobs(snapshot);
                    } else {
                        self.model.update_background_jobs_snapshot(snapshot);
                    }
                    Vec::new()
                }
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
            UiCommand::SubagentTranscriptLoaded {
                id,
                request,
                entries,
            } => {
                self.model
                    .install_subagent_transcript(&id, request, entries);
                Vec::new()
            }
            UiCommand::SubagentActionFinished {
                id,
                ordinal,
                request,
                kind,
                result,
            } => {
                self.model
                    .finish_subagent_action(&id, ordinal, request, kind, result);
                Vec::new()
            }
            UiCommand::ModelCatalogRefreshed(report) => {
                self.model.note_model_refresh(&report);
                Vec::new()
            }
            UiCommand::McpServers {
                servers,
                tool_loading,
            } => {
                // Like `/context`, it can come while a turn is running.
                self.model
                    .on_progress(crate::ui::mcp_report::mcp_report(&servers, tool_loading));
                Vec::new()
            }
            UiCommand::Quit => vec![UiEffect::Quit],
        }
    }
}

/// A shortcut for a row this menu does not have MUST NOT confirm the row that
/// happens to be selected.
fn choose_approval(
    screen: &mut Screen,
    select: impl FnOnce(&mut ApprovalState) -> bool,
) -> Effects {
    if screen.modals_mut().approval_mut().is_some_and(select) {
        confirm_approval(screen)
    } else {
        Vec::new()
    }
}

fn confirm_approval(screen: &mut Screen) -> Effects {
    let Some(resolution) = screen.confirm_approval() else {
        return Vec::new();
    };
    match (resolution.source, resolution.answers) {
        (ApprovalSource::Subagent(id), ApprovalAnswers::Together(_) | ApprovalAnswers::ByStep) => {
            vec![UiEffect::ResolveSubagentApproval {
                id,
                request_id: pluto_engine::providers::ToolCallId::from(resolution.request_id),
                decisions: resolution.decisions,
            }]
        }
        (ApprovalSource::Root { issuing_message_id }, ApprovalAnswers::Together(decision)) => {
            vec![UiEffect::ResolveApproval {
                issuing_message_id,
                request_id: resolution.request_id,
                decision,
            }]
        }
        (ApprovalSource::Root { issuing_message_id }, ApprovalAnswers::ByStep) => {
            vec![UiEffect::ResolveApprovalCalls {
                issuing_message_id,
                request_id: resolution.request_id,
                decisions: resolution.decisions,
            }]
        }
    }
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
        AgentEvent::Subagent { id, ordinal, event } => {
            model.on_subagent_event(id, ordinal, *event);
            Vec::new()
        }
        // Everything else is presentation, which `Screen` owns. Enumerated
        // rather than caught by `event =>`: a catch-all would let a new variant
        // that needs handling above compile into silence.
        event @ (AgentEvent::TextChunk(_)
        | AgentEvent::ReasoningChunk(_)
        | AgentEvent::ToolCallPreparing { .. }
        | AgentEvent::ApprovalRequested { .. }
        | AgentEvent::ToolBatch { .. }
        | AgentEvent::ToolStarted { .. }
        | AgentEvent::ToolResult { .. }
        | AgentEvent::StreamUsage { .. }
        | AgentEvent::RequestUsageUnreported
        | AgentEvent::AuxiliaryUsage { .. }
        | AgentEvent::ContextSnapshot(_)
        | AgentEvent::BudgetExhausted { .. }
        | AgentEvent::BudgetWarning(_)
        | AgentEvent::PromptTurnComplete { .. }
        | AgentEvent::ChildrenWaitStarted
        | AgentEvent::ChildrenWaitEnded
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
            // Background job terminal completions emit this exact prefix;
            // compaction/subagent Progress must not poll the job manager.
            let refresh_background = matches!(&event, AgentEvent::Progress(text) if text.starts_with("Background command "))
                || matches!(
                    &event,
                    AgentEvent::ToolResult {
                        name,
                        status: ToolStatus::Ok,
                        output,
                        ..
                    }
                        if name == "bash" && output.contains("\"mode\":\"background\"")
                );
            model.on_event(event);
            if refresh_background {
                vec![UiEffect::RefreshBackgroundJobs {
                    detail_task_id: None,
                }]
            } else {
                Vec::new()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{ConfigDefaults, Modal, OverlayState, UiState};
    use crate::ui::command::{
        AGENT_SELECT_COMMAND, CompletionItem, LAYOUT_COMMAND, THEME_SELECT_COMMAND, test_registry,
    };
    use crate::ui::contract::{
        Key, PlutoEvent, PromptDispatch, Reducer, SessionLaunch, TranscriptRequestId, UiCommand,
        UiEffect, UiEvent,
    };
    use crate::ui::modal::approval::{ApprovalAction, ApprovalSource};
    use crate::ui::screen::statusline::{StatusLine, UiLayout};
    use crate::ui::screen::test_api::ScreenTestExt;
    use crate::ui::transcript::{ActivityDetail, CementedItem, LiveContent};
    use crate::ui::view;
    use pluto_engine::agent::{
        AgentEvent, ApprovalCall, ApprovalDecision, BudgetUsage, CompactionFailure,
        ContextBudgetSource, ContextSnapshot, SteerRejection, ToolBatchCall, ToolStatus,
    };
    use pluto_engine::config::{
        CapabilityEvidence, CompactionMode, ModelCapability, ModelDescriptor, ReasoningEffort,
    };
    use pluto_engine::history::SubagentMode;
    use pluto_engine::history::SubagentTerminalStatus;
    use pluto_engine::history::ToolCallOccurrence;
    use pluto_engine::history::{
        HistoryEntry, IdentifiedHistoryEntry, Message, MessageId, NoticeState, Role,
        SubagentRecord, SubagentRecordStatus, ToolOutcome,
    };
    use pluto_engine::identity::SubagentId;
    use pluto_engine::providers::{ToolCall, ToolCallId};
    use pluto_engine::tools::ApprovalReason;
    use pluto_engine::tools::subagent::{
        ChangedFiles, CleanupEvent, CleanupEventOutcome, OutcomeTruncation, SubagentEvent,
        SubagentOutcome, SubagentSnapshot, SubagentStatus, TerminalStatus,
    };
    use pluto_engine::tools::{PlanItem, PlanReport, PlanStatus};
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
                issuing_message_id: pluto_engine::history::MessageId::from(1),
                request_id: "call-7".to_string(),
                calls: vec![ApprovalCall::new(
                    "call-7",
                    "bash",
                    r#"{"command":"open browser","execution":"host"}"#,
                    ApprovalReason::ExplicitHostRequest,
                )],
            },
        )));

        assert!(state.screen().approval().is_some());
        assert_eq!(state.screen().transcript().live(), &LiveContent::Empty);
        assert!(state.reduce(UiEvent::Key(Key::Char('x'))).is_empty());
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Char('y'))),
            vec![UiEffect::ResolveApproval {
                issuing_message_id: MessageId::from(1),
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
                issuing_message_id: pluto_engine::history::MessageId::from(1),
                request_id: "sandbox-1".to_string(),
                calls: vec![ApprovalCall::new(
                    "sandbox-1",
                    "bash",
                    r#"{"command":"printf retained"}"#,
                    ApprovalReason::SandboxUnavailable,
                )],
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
    /// *both* renders and receives keys, or the terminal shows the approval
    /// prompt while Enter reaches the invisible picker and resumes a session.
    ///
    /// The state is reachable because `ApprovalRequested` arrives asynchronously
    /// and never consults the overlay.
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
                issuing_message_id: pluto_engine::history::MessageId::from(1),
                request_id: "call-9".to_string(),
                calls: vec![ApprovalCall::new(
                    "call-9",
                    "bash",
                    r#"{"command":"rm -rf /","execution":"host"}"#,
                    ApprovalReason::ExplicitHostRequest,
                )],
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
                issuing_message_id: pluto_engine::history::MessageId::from(1),
                request_id: "approval-session".to_string(),
                calls: vec![ApprovalCall::new(
                    "call-session",
                    "bash",
                    r#"{"command":"printf retained"}"#,
                    ApprovalReason::ExplicitHostRequest,
                )],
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
                issuing_message_id: MessageId::from(1),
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
                issuing_message_id: pluto_engine::history::MessageId::from(1),
                request_id: "approval-workspace".to_string(),
                calls: vec![ApprovalCall::new(
                    "call-workspace",
                    "bash",
                    r#"{"command":"printf durable"}"#,
                    ApprovalReason::ExplicitHostRequest,
                )],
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
                issuing_message_id: MessageId::from(1),
                request_id: "approval-workspace".to_string(),
                decision: ApprovalDecision::AllowWorkspace,
            }]
        );
        assert_eq!(state.screen().pending_approval(), None);
    }

    /// The durable option must not displace Reject: a stale row index would turn
    /// a rejection into an approval.
    #[test]
    fn the_new_action_did_not_shift_reject_onto_an_approving_decision() {
        let mut state = UiState::new(test_registry());
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ApprovalRequested {
                issuing_message_id: pluto_engine::history::MessageId::from(1),
                request_id: "approval-reject".to_string(),
                calls: vec![ApprovalCall::new(
                    "call-reject",
                    "bash",
                    r#"{"command":"printf nope"}"#,
                    ApprovalReason::ExplicitHostRequest,
                )],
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
                issuing_message_id: MessageId::from(1),
                request_id: "approval-reject".to_string(),
                decision: ApprovalDecision::Deny,
            }]
        );
    }

    /// Press `keys` at an approval for `reasons` and return the decision sent
    /// by the last one, or `None` when the prompt is still open.
    fn state_asking_for(reasons: &[ApprovalReason], child: bool) -> (UiState, Option<SubagentId>) {
        let request = AgentEvent::ApprovalRequested {
            issuing_message_id: MessageId::from(1),
            request_id: "request".to_string(),
            calls: reasons
                .iter()
                .enumerate()
                .map(|(index, reason)| {
                    ApprovalCall::new(format!("call-{index}"), "probe", "{}", *reason)
                })
                .collect(),
        };
        if child {
            let (mut state, ids) = state_with_live_children(1);
            child_inner(&mut state, &ids[0], request);
            (state, Some(ids[0].clone()))
        } else {
            let mut state = UiState::new(test_registry());
            state.reduce(UiEvent::App(PlutoEvent::Agent(request)));
            (state, None)
        }
    }

    fn approval_answer(
        reasons: &[ApprovalReason],
        child: bool,
        keys: &[Key],
    ) -> Option<ApprovalDecision> {
        let (mut state, _) = state_asking_for(reasons, child);
        let effects = keys
            .iter()
            .fold(Vec::new(), |_, key| state.reduce(UiEvent::Key(*key)));
        match effects.as_slice() {
            [] => {
                assert!(state.screen().approval().is_some(), "the prompt was lost");
                None
            }
            [UiEffect::ResolveApproval { decision, .. }] if !child => Some(*decision),
            [UiEffect::ResolveSubagentApproval { decisions, .. }] if child => {
                assert_eq!(decisions.len(), reasons.len());
                assert!(decisions.iter().all(|(_, each)| *each == decisions[0].1));
                Some(decisions[0].1)
            }
            other => panic!("unexpected effects: {other:?}"),
        }
    }

    #[test]
    fn an_approval_key_answers_only_with_an_offered_choice() {
        use ApprovalDecision::{AllowOnce, AllowSession, AllowWorkspace, Deny};
        let full = [
            ('1', Some(AllowOnce)),
            ('2', Some(AllowSession)),
            ('3', Some(AllowWorkspace)),
            ('4', Some(Deny)),
            ('5', Some(Deny)),
            ('6', None),
        ];
        let short = [
            ('1', Some(AllowOnce)),
            ('2', Some(Deny)),
            ('3', Some(Deny)),
            ('4', None),
            ('5', None),
            ('6', None),
        ];
        for (reasons, digits) in [
            (&[ApprovalReason::ExplicitHostRequest][..], full),
            (&[ApprovalReason::SandboxUnavailable], full),
            (&[ApprovalReason::ExternalNetworkRequest], full),
            (&[ApprovalReason::McpToolCall], short),
            (&[ApprovalReason::ExternalFileRead], short),
            (&[ApprovalReason::ExternalFileWrite], short),
            (
                &[
                    ApprovalReason::SandboxUnavailable,
                    ApprovalReason::ExternalFileRead,
                ],
                short,
            ),
        ] {
            let letters = [('y', Some(AllowOnce)), ('n', Some(Deny))];
            for (key, expected) in digits.into_iter().chain(letters) {
                for child in [false, true] {
                    assert_eq!(
                        approval_answer(reasons, child, &[Key::Char(key)]),
                        expected,
                        "{key:?} at {reasons:?}, child: {child}"
                    );
                }
            }
            assert_eq!(approval_answer(reasons, false, &[Key::Esc]), Some(Deny));
        }
    }

    #[test]
    fn every_mcp_call_of_a_request_gets_an_answer_of_its_own() {
        use ApprovalDecision::{AllowOnce, AllowSession, Deny};
        let mcp = ApprovalReason::McpToolCall;
        let bash = ApprovalReason::SandboxUnavailable;
        // The commands come first, with one answer for all of them.
        let decisions = |answers: &[(&str, ApprovalDecision)]| -> Vec<_> {
            let answers = answers.iter();
            answers.map(|(id, each)| ((*id).into(), *each)).collect()
        };
        for (reasons, keys, expected) in [
            (
                &[mcp, bash, mcp, bash][..],
                &[Key::Char('2'), Key::Enter, Key::Esc][..],
                decisions(&[
                    ("call-1", AllowSession),
                    ("call-3", AllowSession),
                    ("call-0", AllowOnce),
                    ("call-2", Deny),
                ]),
            ),
            (
                &[mcp, mcp],
                &[Key::Char('n'), Key::Char('y')],
                decisions(&[("call-0", Deny), ("call-1", AllowOnce)]),
            ),
        ] {
            for child in [false, true] {
                let (mut state, id) = state_asking_for(reasons, child);
                let (last, earlier) = keys.split_last().unwrap();
                for (index, key) in earlier.iter().enumerate() {
                    assert_eq!(state.reduce(UiEvent::Key(*key)), []);
                    let approval = state.screen().approval().unwrap();
                    assert_eq!(approval.step(), (index + 2, keys.len()));
                    assert_eq!(approval.selected(), 0);
                }
                let effects = state.reduce(UiEvent::Key(*last));
                assert!(state.screen().approval().is_none());
                let effect = match id {
                    Some(id) => UiEffect::ResolveSubagentApproval {
                        id,
                        request_id: "request".into(),
                        decisions: expected.clone(),
                    },
                    None => UiEffect::ResolveApprovalCalls {
                        issuing_message_id: MessageId::from(1),
                        request_id: "request".to_string(),
                        decisions: expected.clone(),
                    },
                };
                assert_eq!(effects, [effect]);
            }
        }
    }

    #[test]
    fn arrow_keys_wrap_within_the_offered_rows() {
        for (reason, rows) in [
            (ApprovalReason::SandboxUnavailable, 5),
            (ApprovalReason::ExternalFileRead, 3),
        ] {
            let mut keys = vec![Key::Down; rows];
            keys.push(Key::Enter);
            assert_eq!(
                approval_answer(&[reason], false, &keys),
                Some(ApprovalDecision::AllowOnce),
                "{reason:?}"
            );
            assert_eq!(
                approval_answer(&[reason], false, &[Key::Up, Key::Enter]),
                Some(ApprovalDecision::Deny),
                "{reason:?}"
            );
        }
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
                issuing_message_id: pluto_engine::history::MessageId::from(1),
                request_id: "approval-feedback".to_string(),
                calls: vec![ApprovalCall::new(
                    "call-feedback",
                    "bash",
                    r#"{"command":"ls -la"}"#,
                    ApprovalReason::ExplicitHostRequest,
                )],
            },
        )));

        assert_eq!(
            state.reduce(UiEvent::Key(Key::Char('4'))),
            vec![UiEffect::ResolveApproval {
                issuing_message_id: MessageId::from(1),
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
    /// cannot be replaced by a later one. The block must survive the reload and
    /// lift only when a model is accepted.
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
    fn child_wait_is_transient_and_steerable_until_the_model_resumes() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("initial task");
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::SubmitPrompt("initial task".into())]
        );
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::TextChunk(
            "The answer is ready while a child finishes.".into(),
        ))));
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ChildrenWaitStarted,
        )));

        assert!(state.screen().turn().is_busy());
        assert_eq!(
            state.screen().transcript().live(),
            &LiveContent::WaitingChildren
        );
        assert!(state.screen().transcript().cemented().iter().any(|item| {
            matches!(&item.content, LiveContent::Markdown(text) if text.contains("The answer is ready"))
        }));
        let quiet_wait = crate::ui::screen::MODEL_UPDATE_QUIET_AFTER
            .as_millis()
            .div_ceil(crate::ui::contract::TICK_INTERVAL.as_millis())
            as usize
            + 1;
        for _ in 0..quiet_wait {
            state.reduce(UiEvent::Tick);
        }
        let waiting = visible_text(&state, 80).join("\n");
        assert!(waiting.contains("Waiting for subagents"), "{waiting}");
        assert!(!waiting.contains("Waiting for model"), "{waiting}");

        state.screen_mut().set_input("keep going");
        assert!(matches!(
            state.reduce(UiEvent::Key(Key::Enter)).as_slice(),
            [UiEffect::SubmitSteer(_)]
        ));
        assert_eq!(
            state.screen().transcript().live(),
            &LiveContent::WaitingChildren
        );

        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Progress(
            "A child posted an update.".into(),
        ))));
        assert_eq!(
            state.screen().transcript().live(),
            &LiveContent::WaitingChildren
        );
        assert!(state.screen().turn().is_busy());

        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ChildrenWaitEnded,
        )));
        assert!(matches!(
            state.screen().transcript().live(),
            LiveContent::Spinner {
                label,
                detail: Some(_),
            } if label == "Thinking"
        ));
        assert_eq!(
            state.screen().turn().model_update_age(),
            Some(std::time::Duration::ZERO),
            "the restarted model request gets a fresh quiet-age clock"
        );
        assert!(state.screen().turn().is_busy());
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::TextChunk(
            "The model resumed.".into(),
        ))));
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::PromptTurnComplete {
                response: "The model resumed.".into(),
            },
        )));

        assert!(!state.screen().turn().is_busy());
        let cemented = state.screen().transcript().cemented();
        assert!(cemented.iter().any(|item| {
            matches!(&item.content, LiveContent::Markdown(text) if text.contains("The answer is ready"))
        }));
        assert!(cemented.iter().any(|item| {
            matches!(&item.content, LiveContent::Markdown(text) if text.contains("The model resumed"))
        }));
        assert!(
            cemented
                .iter()
                .all(|item| !matches!(item.content, LiveContent::WaitingChildren))
        );
        assert_eq!(state.screen().transcript().live(), &LiveContent::Empty);
    }

    #[test]
    fn late_child_wait_events_do_not_replace_the_cancellation_spinner() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("initial task");
        state.reduce(UiEvent::Key(Key::Enter));
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::TextChunk(
            "Partial answer.".into(),
        ))));
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ChildrenWaitStarted,
        )));

        assert_eq!(
            state.reduce(UiEvent::Key(Key::Esc)),
            vec![UiEffect::CancelAgent]
        );
        assert!(state.screen().turn().is_cancelling());
        assert!(matches!(
            state.screen().transcript().live(),
            LiveContent::Spinner { label, .. } if label == "Cancelling"
        ));
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ChildrenWaitStarted,
        )));
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ChildrenWaitEnded,
        )));
        assert!(state.screen().turn().is_cancelling());
        assert!(matches!(
            state.screen().transcript().live(),
            LiveContent::Spinner { label, .. } if label == "Cancelling"
        ));

        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::PromptTurnCancelled,
        )));
        assert!(!state.screen().turn().is_busy());
        assert!(
            state
                .screen()
                .transcript()
                .cemented()
                .iter()
                .all(|item| !matches!(item.content, LiveContent::WaitingChildren))
        );
        assert!(state.screen().transcript().cemented().iter().any(
            |item| matches!(&item.content, LiveContent::Markdown(text) if text == "Partial answer.")
        ));
    }

    fn state_with_live_children(count: u16) -> (UiState, Vec<SubagentId>) {
        state_with_live_children_in(count, ActivityDetail::Verbose)
    }

    fn state_with_live_children_in(
        count: u16,
        detail: ActivityDetail,
    ) -> (UiState, Vec<SubagentId>) {
        let mut state = UiState::new(test_registry());
        state.start_session("root");
        state.screen_mut().set_activity_detail(detail);
        state.screen_mut().set_input("delegate two reviews");
        state.reduce(UiEvent::Key(Key::Enter));
        let ids = (1..=count)
            .map(|ordinal| {
                let id = SubagentId::try_from(format!("sa_{:032x}", 90 + ordinal)).unwrap();
                state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Subagent {
                    id: id.clone(),
                    ordinal,
                    event: Box::new(SubagentEvent::Spawned {
                        snapshot: SubagentSnapshot {
                            id: id.clone(),
                            ordinal,
                            agent: "review".to_string(),
                            title: format!("Review part {ordinal}"),
                            mode: SubagentMode::Spawn,
                            status: SubagentStatus::Working,
                        },
                        occurrence: ToolCallOccurrence {
                            parent_session_id: "root".to_string(),
                            issuing_message_id: MessageId::from(90),
                            call_id: ToolCallId::from(format!("view-delegate-{ordinal}")),
                        },
                        model: "test/model".to_string(),
                        child_session_id: format!("view-child-{ordinal}"),
                    }),
                })));
                id
            })
            .collect();
        (state, ids)
    }

    /// Assert that `effects` is exactly one transcript load for `id`.
    fn transcript_load(effects: Vec<UiEffect>, id: &SubagentId) -> TranscriptRequestId {
        match effects.as_slice() {
            [
                UiEffect::LoadSubagentTranscript {
                    id: loaded,
                    request,
                },
            ] if loaded == id => *request,
            other => panic!("expected one transcript load for {id}, got {other:?}"),
        }
    }

    fn child_session_open(state: &UiState) -> bool {
        state
            .screen()
            .modals()
            .overlay()
            .and_then(crate::ui::overlay::OverlayState::child_session_ref)
            .is_some()
    }

    #[test]
    fn esc_closes_the_child_session_view_without_cancelling_the_viewed_child() {
        let (mut state, ids) = state_with_live_children(1);
        state.reduce(UiEvent::Key(Key::Alt('j')));
        // Esc may cancel only a child whose band row was rendered.
        state.render_frame(&Theme::dark(), 120, 24);

        transcript_load(state.reduce(UiEvent::Key(Key::Alt('o'))), &ids[0]);
        assert!(child_session_open(&state));
        assert!(state.reduce(UiEvent::Key(Key::Esc)).is_empty());
        assert!(!child_session_open(&state));

        state.render_frame(&Theme::dark(), 120, 24);
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Esc)),
            vec![UiEffect::CancelSubagents {
                ids: vec![ids[0].clone()]
            }],
            "with the view closed, the same Esc still cancels the selected child"
        );
    }

    #[test]
    fn escape_from_picker_opened_child_session_returns_to_the_viewed_conversation() {
        let (mut state, _) = state_with_live_children(2);
        state.reduce(UiEvent::Key(Key::Alt('a')));
        let conversations = state.screen().subagent_conversations();
        assert_eq!(conversations.len(), 2);
        let selected_session = state
            .screen()
            .overlay()
            .and_then(crate::ui::overlay::OverlayState::subagent_picker_ref)
            .and_then(crate::ui::subagent_picker::SubagentPickerState::selected_session_id)
            .expect("initial picker selection")
            .to_string();
        let initial = conversations
            .iter()
            .find(|conversation| conversation.session_id == selected_session)
            .expect("initial selected conversation")
            .clone();
        let switched = conversations
            .iter()
            .find(|conversation| conversation.id != initial.id)
            .expect("second conversation")
            .clone();

        let request = transcript_load(state.reduce(UiEvent::Key(Key::Enter)), &initial.id);
        state.reduce(UiEvent::App(PlutoEvent::Command(
            UiCommand::SubagentTranscriptLoaded {
                id: initial.id.clone(),
                request,
                entries: Ok(vec![history_message(
                    701,
                    Role::Assistant,
                    "initial child transcript",
                    None,
                    &[],
                )]),
            },
        )));
        assert!(child_session_open(&state));
        assert!(child_session_rows(&mut state).contains("Esc back"));

        let request = transcript_load(state.reduce(UiEvent::Key(Key::Alt('j'))), &switched.id);
        state.reduce(UiEvent::App(PlutoEvent::Command(
            UiCommand::SubagentTranscriptLoaded {
                id: switched.id.clone(),
                request,
                entries: Ok(vec![history_message(
                    702,
                    Role::Assistant,
                    "switched child transcript",
                    None,
                    &[],
                )]),
            },
        )));
        assert!(child_session_rows(&mut state).contains("switched child transcript"));

        assert!(state.reduce(UiEvent::Key(Key::Esc)).is_empty());
        assert!(!child_session_open(&state));
        let picker = state
            .screen()
            .overlay()
            .and_then(crate::ui::overlay::OverlayState::subagent_picker_ref)
            .expect("Escape returns to the picker");
        assert_eq!(
            picker.selected_session_id(),
            Some(switched.session_id.as_str())
        );
        assert_eq!(state.screen().selected_subagent(), Some(&switched.id));
    }

    #[test]
    fn a_child_approval_stacks_over_the_child_session_view_and_returns_to_it() {
        let (mut state, ids) = state_with_live_children(1);
        state.reduce(UiEvent::Key(Key::Alt('j')));
        state.reduce(UiEvent::Key(Key::Alt('o')));
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Subagent {
            id: ids[0].clone(),
            ordinal: 1,
            event: Box::new(SubagentEvent::Inner(Box::new(
                AgentEvent::ApprovalRequested {
                    issuing_message_id: MessageId::from(91),
                    request_id: "view-child-approval".to_string(),
                    calls: vec![ApprovalCall::new(
                        "view-child-call",
                        "bash",
                        r#"{"command":"cargo test"}"#,
                        ApprovalReason::SandboxUnavailable,
                    )],
                },
            ))),
        })));

        assert!(matches!(
            state.screen().modals().top(),
            Some(crate::ui::modal::Modal::Approval(_))
        ));
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Char('y'))),
            vec![UiEffect::ResolveSubagentApproval {
                id: ids[0].clone(),
                request_id: ToolCallId::from("view-child-approval"),
                decisions: vec![(
                    ToolCallId::from("view-child-call"),
                    ApprovalDecision::AllowOnce,
                )],
            }]
        );
        assert!(child_session_open(&state));
        assert!(matches!(
            state.screen().modals().top(),
            Some(crate::ui::modal::Modal::Overlay(_))
        ));
    }

    #[test]
    fn switching_children_in_the_view_wraps_and_reloads_each_transcript() {
        let (mut state, ids) = state_with_live_children(2);
        state.reduce(UiEvent::Key(Key::Alt('j')));
        state.reduce(UiEvent::Key(Key::Alt('j')));
        state.reduce(UiEvent::Key(Key::Alt('o')));
        assert_eq!(state.screen().selected_subagent(), Some(&ids[1]));

        transcript_load(state.reduce(UiEvent::Key(Key::Alt('j'))), &ids[0]);
        assert_eq!(state.screen().selected_subagent(), Some(&ids[0]));
        transcript_load(state.reduce(UiEvent::Key(Key::Alt('k'))), &ids[1]);
        assert_eq!(state.screen().selected_subagent(), Some(&ids[1]));
        assert!(child_session_open(&state));
    }

    fn child_inner(state: &mut UiState, id: &SubagentId, event: AgentEvent) {
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Subagent {
            id: id.clone(),
            ordinal: 1,
            event: Box::new(SubagentEvent::Inner(Box::new(event))),
        })));
    }

    fn history_message(
        id: i64,
        role: Role,
        content: &str,
        tool_call_id: Option<&str>,
        tool_calls: &[&str],
    ) -> IdentifiedHistoryEntry {
        IdentifiedHistoryEntry {
            id: MessageId::from(id),
            entry: HistoryEntry::Message(Message {
                role,
                content: content.to_string(),
                tool_call_id: tool_call_id.map(str::to_string),
                tool_calls: tool_calls
                    .iter()
                    .map(|call| ToolCall {
                        id: ToolCallId::from(*call),
                        name: "bash".to_string(),
                        args: format!(r#"{{"command":"{call}"}}"#).into(),
                    })
                    .collect(),
                reasoning: None,
                tool_status: tool_call_id.map(|_| ToolOutcome::Ok),
            }),
        }
    }

    /// Open the view on the first child, install `entries` as its durable
    /// history, and return the view's rendered rows.
    fn load_child_session(
        state: &mut UiState,
        id: &SubagentId,
        entries: Vec<IdentifiedHistoryEntry>,
    ) -> String {
        state.reduce(UiEvent::Key(Key::Alt('j')));
        let request = transcript_load(state.reduce(UiEvent::Key(Key::Alt('o'))), id);
        state.reduce(UiEvent::App(PlutoEvent::Command(
            UiCommand::SubagentTranscriptLoaded {
                id: id.clone(),
                request,
                entries: Ok(entries),
            },
        )));
        child_session_rows(state)
    }

    fn child_session_rows(state: &mut UiState) -> String {
        child_session_rows_at(state, 60)
    }

    fn child_session_rows_at(state: &mut UiState, height: u16) -> String {
        state
            .render_frame(&Theme::dark(), 120, height)
            .lines
            .iter()
            .filter(|line| line.region == pluto_tui::render::Region::Palette)
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn child_transcript_has_tool_output(state: &UiState, id: &SubagentId, output: &str) -> bool {
        let child = state.screen().child(id).unwrap();
        let has_output = |content: &LiveContent| match content {
            LiveContent::Activity(activity)
            | LiveContent::ActivityReceipt(activity)
            | LiveContent::ActivityExpanded(activity) => {
                activity.calls.iter().any(|call| call.output == output)
            }
            LiveContent::ToolComplete { output: body, .. }
            | LiveContent::ToolExpanded { output: body, .. } => body == output,
            _ => false,
        };
        has_output(child.transcript().live())
            || child
                .transcript()
                .cemented()
                .iter()
                .any(|item| has_output(&item.content))
    }

    #[test]
    fn a_finished_childs_loaded_history_replaces_its_live_answer() {
        let (mut state, ids) = state_with_live_children(1);
        child_inner(
            &mut state,
            &ids[0],
            AgentEvent::TextChunk("FINAL-ANSWER-PIN".to_string()),
        );
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Subagent {
            id: ids[0].clone(),
            ordinal: 1,
            event: Box::new(SubagentEvent::State(SubagentSnapshot {
                id: ids[0].clone(),
                ordinal: 1,
                agent: "review".to_string(),
                title: "Review part 1".to_string(),
                mode: SubagentMode::Spawn,
                status: SubagentStatus::Finished(TerminalStatus::Completed),
            })),
        })));

        let rows = load_child_session(
            &mut state,
            &ids[0],
            vec![
                history_message(1, Role::User, "review part 1", None, &[]),
                history_message(2, Role::Assistant, "FINAL-ANSWER-PIN", None, &[]),
            ],
        );
        assert_eq!(rows.matches("FINAL-ANSWER-PIN").count(), 1, "{rows}");
    }

    #[test]
    fn a_terminal_state_invalidates_a_child_transcript_load_without_new_text() {
        for detail in [ActivityDetail::Compact, ActivityDetail::Verbose] {
            let (mut state, ids) = state_with_live_children_in(1, detail);
            let id = &ids[0];
            child_inner(
                &mut state,
                id,
                AgentEvent::TextChunk("TERMINAL-ONLY-ANSWER-PIN".to_string()),
            );
            let request = open_child_view(&mut state, id);
            let stale_snapshot = vec![history_message(1, Role::User, "review", None, &[])];

            state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Subagent {
                id: id.clone(),
                ordinal: 1,
                event: Box::new(SubagentEvent::State(SubagentSnapshot {
                    id: id.clone(),
                    ordinal: 1,
                    agent: "review".to_string(),
                    title: "Review part 1".to_string(),
                    mode: SubagentMode::Spawn,
                    status: SubagentStatus::Finished(TerminalStatus::Completed),
                })),
            })));
            let before_load = child_session_rows(&mut state);
            assert!(
                before_load.contains("TERMINAL-ONLY-ANSWER-PIN"),
                "{detail:?}: {before_load}"
            );

            deliver_load(&mut state, id, request, Ok(stale_snapshot));
            let after_load = child_session_rows(&mut state);
            assert!(
                after_load.contains("TERMINAL-ONLY-ANSWER-PIN"),
                "{detail:?}: {after_load}"
            );
        }
    }

    #[test]
    fn a_text_chunk_invalidates_a_child_transcript_load_by_itself() {
        for detail in [ActivityDetail::Compact, ActivityDetail::Verbose] {
            let (mut state, ids) = state_with_live_children_in(1, detail);
            let id = &ids[0];
            let stale_snapshot = vec![
                history_message(1, Role::User, "review", None, &[]),
                history_message(
                    2,
                    Role::Assistant,
                    "OLDER-SAVED-ASSISTANT-PIN",
                    None,
                    &["saved-call"],
                ),
            ];
            let initial_request = open_child_view(&mut state, id);
            deliver_load(&mut state, id, initial_request, Ok(stale_snapshot.clone()));
            let prior_history = child_session_rows(&mut state);
            assert!(
                prior_history.contains("OLDER-SAVED-ASSISTANT-PIN"),
                "{prior_history}"
            );

            assert!(state.reduce(UiEvent::Key(Key::Esc)).is_empty());
            let request = transcript_load(state.reduce(UiEvent::Key(Key::Alt('o'))), id);
            child_inner(
                &mut state,
                id,
                AgentEvent::TextChunk("NEWER-ANSWER-PIN".to_string()),
            );
            let before_load = child_session_rows(&mut state);
            assert!(before_load.contains("NEWER-ANSWER-PIN"), "{before_load}");

            deliver_load(&mut state, id, request, Ok(stale_snapshot));
            let after_load = child_session_rows(&mut state);
            assert!(after_load.contains("NEWER-ANSWER-PIN"), "{after_load}");
        }
    }

    #[test]
    fn a_stale_child_load_preserves_a_newer_tool_result_and_tool_count() {
        for detail in [ActivityDetail::Compact, ActivityDetail::Verbose] {
            let (mut state, ids) = state_with_live_children_in(1, detail);
            let id = &ids[0];
            let request = open_child_view(&mut state, id);
            let stale_snapshot = vec![history_message(1, Role::User, "review", None, &[])];
            child_inner(
                &mut state,
                id,
                AgentEvent::ToolBatch {
                    issuing_message_id: MessageId::from(2),
                    calls: vec![ToolBatchCall {
                        id: "new-call".to_string(),
                        name: "read_file".to_string(),
                    }],
                },
            );
            child_inner(
                &mut state,
                id,
                AgentEvent::ToolStarted {
                    id: "new-call".to_string(),
                    name: "read_file".to_string(),
                    args: r#"{"path":"src/lib.rs"}"#.to_string(),
                },
            );
            child_inner(
                &mut state,
                id,
                AgentEvent::ToolResult {
                    id: "new-call".to_string(),
                    name: "read_file".to_string(),
                    output: "NEWER-TOOL-RESULT-PIN".to_string(),
                    status: ToolStatus::Ok,
                },
            );
            assert_eq!(state.screen().child(id).unwrap().tool_count(), Some(1));
            assert!(child_transcript_has_tool_output(
                &state,
                id,
                "NEWER-TOOL-RESULT-PIN"
            ));

            deliver_load(&mut state, id, request, Ok(stale_snapshot));
            assert_eq!(state.screen().child(id).unwrap().tool_count(), Some(1));
            assert!(child_transcript_has_tool_output(
                &state,
                id,
                "NEWER-TOOL-RESULT-PIN"
            ));
        }
    }

    #[test]
    fn a_steer_invalidates_a_child_transcript_load_without_a_following_event() {
        for detail in [ActivityDetail::Compact, ActivityDetail::Verbose] {
            let (mut state, ids) = state_with_live_children_in(1, detail);
            let id = &ids[0];
            child_inner(
                &mut state,
                id,
                AgentEvent::TextChunk("PRE-STEER-ANSWER-PIN".to_string()),
            );
            let request = open_child_view(&mut state, id);
            let stale_snapshot = vec![
                history_message(1, Role::User, "review", None, &[]),
                history_message(2, Role::Assistant, "", None, &["saved-call"]),
            ];

            child_inner(
                &mut state,
                id,
                AgentEvent::SteerApplied {
                    id: pluto_engine::agent::SteerId::from("after-load-request".to_string()),
                },
            );
            let before_load = child_session_rows(&mut state);
            assert!(
                before_load.contains("PRE-STEER-ANSWER-PIN"),
                "{before_load}"
            );

            deliver_load(&mut state, id, request, Ok(stale_snapshot));
            let after_load = child_session_rows(&mut state);
            assert!(after_load.contains("PRE-STEER-ANSWER-PIN"), "{after_load}");
        }
    }

    #[test]
    fn a_stale_child_transcript_error_is_ignored_and_reopening_loads_fresh_history() {
        let (mut state, ids) = state_with_live_children(1);
        let id = &ids[0];
        let request = open_child_view(&mut state, id);
        child_inner(
            &mut state,
            id,
            AgentEvent::TextChunk("FRESH-ANSWER-PIN".to_string()),
        );

        deliver_load(
            &mut state,
            id,
            request,
            Err("stale read failure".to_string()),
        );
        assert!(
            state
                .screen()
                .child(id)
                .unwrap()
                .transcript_error()
                .is_none()
        );

        assert!(state.reduce(UiEvent::Key(Key::Esc)).is_empty());
        assert!(!child_session_open(&state));
        let fresh_request = transcript_load(state.reduce(UiEvent::Key(Key::Alt('o'))), id);
        deliver_load(
            &mut state,
            id,
            fresh_request,
            Ok(vec![
                history_message(1, Role::User, "review", None, &[]),
                history_message(2, Role::Assistant, "FRESH-ANSWER-PIN", None, &[]),
            ]),
        );
        let rows = child_session_rows(&mut state);
        assert_eq!(rows.matches("FRESH-ANSWER-PIN").count(), 1, "{rows}");
        assert!(
            state
                .screen()
                .child(id)
                .unwrap()
                .transcript_error()
                .is_none()
        );
    }

    #[test]
    fn a_running_childs_loaded_history_keeps_only_unsaved_live_work() {
        for detail in [ActivityDetail::Compact, ActivityDetail::Verbose] {
            let (mut state, ids) = state_with_live_children_in(1, detail);
            let id = &ids[0];
            child_inner(
                &mut state,
                id,
                AgentEvent::ReasoningChunk("SAVED-THOUGHT-PIN checks the diff.\n".to_string()),
            );
            child_inner(
                &mut state,
                id,
                AgentEvent::ToolBatch {
                    issuing_message_id: MessageId::from(2),
                    calls: ["saved-call", "running-call", "third-call"]
                        .into_iter()
                        .map(|call| ToolBatchCall {
                            id: call.to_string(),
                            name: "bash".to_string(),
                        })
                        .collect(),
                },
            );
            for call in ["saved-call", "running-call"] {
                child_inner(
                    &mut state,
                    id,
                    AgentEvent::ToolStarted {
                        id: call.to_string(),
                        name: "bash".to_string(),
                        args: format!(r#"{{"command":"{call}"}}"#),
                    },
                );
            }
            child_inner(
                &mut state,
                id,
                AgentEvent::ToolResult {
                    id: "saved-call".to_string(),
                    name: "bash".to_string(),
                    output: "SAVED-OUTPUT-PIN".to_string(),
                    status: ToolStatus::Ok,
                },
            );

            let mut issuing = history_message(
                2,
                Role::Assistant,
                "",
                None,
                &["saved-call", "running-call", "third-call"],
            );
            if let HistoryEntry::Message(message) = &mut issuing.entry {
                message.reasoning = Some("SAVED-THOUGHT-PIN checks the diff.\n".to_string());
            }
            let rows = load_child_session(
                &mut state,
                id,
                vec![
                    history_message(1, Role::User, "review part 1", None, &[]),
                    issuing,
                    history_message(3, Role::Tool, "SAVED-OUTPUT-PIN", Some("saved-call"), &[]),
                ],
            );
            // Compact captions both the restored receipt and the reopened rail
            // with the heading, so a second copy of the thought shows only on
            // expansion.
            if detail == ActivityDetail::Verbose {
                assert_eq!(
                    rows.matches("SAVED-THOUGHT-PIN").count(),
                    1,
                    "{detail:?}:\n{rows}"
                );
            }
            assert!(
                !matches!(
                    state.screen().child(id).unwrap().transcript().live(),
                    LiveContent::Activity(activity) if activity.has_reasoning()
                ),
                "{detail:?}: the restored receipt owns the thought"
            );
            assert_eq!(rows.matches("saved-call").count(), 1, "{detail:?}:\n{rows}");
            assert!(rows.contains("running-call"), "{detail:?}:\n{rows}");

            for call in ["running-call", "third-call"] {
                if call == "third-call" {
                    child_inner(
                        &mut state,
                        id,
                        AgentEvent::ToolStarted {
                            id: call.to_string(),
                            name: "bash".to_string(),
                            args: format!(r#"{{"command":"{call}"}}"#),
                        },
                    );
                }
                child_inner(
                    &mut state,
                    id,
                    AgentEvent::ToolResult {
                        id: call.to_string(),
                        name: "bash".to_string(),
                        output: "finished".to_string(),
                        status: ToolStatus::Ok,
                    },
                );
            }
            let settled = child_session_rows(&mut state);
            for call in ["saved-call", "running-call", "third-call"] {
                assert_eq!(settled.matches(call).count(), 1, "{detail:?}:\n{settled}");
            }
            assert!(
                !state
                    .screen()
                    .child(id)
                    .unwrap()
                    .transcript()
                    .has_held_results(),
                "{detail:?}: the batch flushes once its remaining calls settle"
            );
        }
    }

    #[test]
    fn a_running_childs_unsaved_reasoning_survives_a_load_after_a_settled_call() {
        for detail in [ActivityDetail::Compact, ActivityDetail::Verbose] {
            let (mut state, ids) = state_with_live_children_in(1, detail);
            let id = &ids[0];
            child_inner(
                &mut state,
                id,
                AgentEvent::ReasoningChunk("Reading the saved file first.\n".to_string()),
            );
            child_inner(
                &mut state,
                id,
                AgentEvent::ToolBatch {
                    issuing_message_id: MessageId::from(2),
                    calls: vec![ToolBatchCall {
                        id: "read-call".to_string(),
                        name: "read_file".to_string(),
                    }],
                },
            );
            child_inner(
                &mut state,
                id,
                AgentEvent::ToolStarted {
                    id: "read-call".to_string(),
                    name: "read_file".to_string(),
                    args: r#"{"path":"src/lib.rs"}"#.to_string(),
                },
            );
            child_inner(
                &mut state,
                id,
                AgentEvent::ToolResult {
                    id: "read-call".to_string(),
                    name: "read_file".to_string(),
                    output: "fn main() {}".to_string(),
                    status: ToolStatus::Ok,
                },
            );
            child_inner(
                &mut state,
                id,
                AgentEvent::ReasoningChunk("UNSAVED-THOUGHT-PIN plans the edit.\n".to_string()),
            );

            let mut issuing = history_message(2, Role::Assistant, "", None, &["read-call"]);
            if let HistoryEntry::Message(message) = &mut issuing.entry {
                message.reasoning = Some("Reading the saved file first.\n".to_string());
            }
            load_child_session(
                &mut state,
                id,
                vec![
                    history_message(1, Role::User, "review part 1", None, &[]),
                    issuing,
                    history_message(3, Role::Tool, "fn main() {}", Some("read-call"), &[]),
                ],
            );
            let live = match state.screen().child(id).unwrap().transcript().live() {
                LiveContent::Activity(activity) => activity.reasoning.text().to_string(),
                LiveContent::Reasoning(reasoning) => reasoning.text().to_string(),
                other => panic!("{detail:?}: unsaved reasoning left the live region: {other:?}"),
            };
            assert!(live.contains("UNSAVED-THOUGHT-PIN"), "{detail:?}: {live:?}");
            assert!(!live.contains("saved file"), "{detail:?}: {live:?}");
        }
    }

    #[test]
    fn a_running_childs_live_answer_yields_to_its_saved_copy_only() {
        for (saved, label) in [(true, "saved"), (false, "still streaming")] {
            let (mut state, ids) = state_with_live_children(1);
            child_inner(
                &mut state,
                &ids[0],
                AgentEvent::TextChunk("LIVE-ANSWER-PIN".to_string()),
            );
            let mut entries = vec![history_message(1, Role::Tool, "earlier", Some("x"), &[])];
            if saved {
                entries.push(history_message(
                    2,
                    Role::Assistant,
                    "LIVE-ANSWER-PIN",
                    None,
                    &[],
                ));
            }
            let rows = load_child_session(&mut state, &ids[0], entries);
            assert_eq!(
                rows.matches("LIVE-ANSWER-PIN").count(),
                1,
                "{label}:\n{rows}"
            );
        }
    }

    #[test]
    fn a_thought_repeated_after_a_cemented_segment_survives_a_load() {
        // A mutation and answer text each close the rail the first thought
        // streamed into.
        for (tool, answer) in [("edit_file", ""), ("read_file", "Looking now.")] {
            let (mut state, ids) = state_with_live_children_in(1, ActivityDetail::Compact);
            let id = &ids[0];
            let thought = "Check the parser first.\n";
            child_inner(
                &mut state,
                id,
                AgentEvent::ReasoningChunk(thought.to_string()),
            );
            if !answer.is_empty() {
                child_inner(&mut state, id, AgentEvent::TextChunk(answer.to_string()));
            }
            child_inner(
                &mut state,
                id,
                AgentEvent::ToolBatch {
                    issuing_message_id: MessageId::from(2),
                    calls: vec![ToolBatchCall {
                        id: "first-call".to_string(),
                        name: tool.to_string(),
                    }],
                },
            );
            child_inner(
                &mut state,
                id,
                AgentEvent::ToolStarted {
                    id: "first-call".to_string(),
                    name: tool.to_string(),
                    args: r#"{"path":"src/lib.rs"}"#.to_string(),
                },
            );
            child_inner(
                &mut state,
                id,
                AgentEvent::ToolResult {
                    id: "first-call".to_string(),
                    name: tool.to_string(),
                    output: "done".to_string(),
                    status: ToolStatus::Ok,
                },
            );
            assert!(
                !matches!(
                    state.screen().child(id).unwrap().transcript().live(),
                    LiveContent::Activity(activity) if activity.has_reasoning()
                ),
                "{tool}: the first segment is cemented"
            );
            child_inner(
                &mut state,
                id,
                AgentEvent::ReasoningChunk(thought.to_string()),
            );

            let mut issuing = history_message(2, Role::Assistant, answer, None, &["first-call"]);
            if let HistoryEntry::Message(message) = &mut issuing.entry {
                message.reasoning = Some(thought.to_string());
            }
            load_child_session(
                &mut state,
                id,
                vec![
                    history_message(1, Role::User, "review part 1", None, &[]),
                    issuing,
                    history_message(3, Role::Tool, "done", Some("first-call"), &[]),
                ],
            );
            let LiveContent::Activity(activity) =
                state.screen().child(id).unwrap().transcript().live()
            else {
                panic!("{tool}: the unsaved thought left the live region");
            };
            assert_eq!(activity.reasoning.text(), thought, "{tool}");
        }
    }

    #[test]
    fn a_steered_childs_saved_answer_is_not_repeated_by_a_load() {
        for detail in [ActivityDetail::Compact, ActivityDetail::Verbose] {
            let (mut state, ids) = state_with_live_children_in(1, detail);
            let id = &ids[0];
            child_inner(
                &mut state,
                id,
                AgentEvent::TextChunk("SAVED-ANSWER-PIN".to_string()),
            );
            child_inner(
                &mut state,
                id,
                AgentEvent::SteerApplied {
                    id: pluto_engine::agent::SteerId::from("steer-1".to_string()),
                },
            );
            child_inner(
                &mut state,
                id,
                AgentEvent::TextChunk("NEW-ANSWER-PIN".to_string()),
            );
            let rows = load_child_session(
                &mut state,
                id,
                vec![
                    history_message(1, Role::User, "review part 1", None, &[]),
                    history_message(2, Role::Assistant, "SAVED-ANSWER-PIN", None, &[]),
                    history_message(3, Role::User, "also check the tests", None, &[]),
                ],
            );
            for pin in ["SAVED-ANSWER-PIN", "NEW-ANSWER-PIN"] {
                assert_eq!(rows.matches(pin).count(), 1, "{detail:?}:\n{rows}");
            }
        }
    }

    #[test]
    fn a_resize_preview_rebases_child_session_scrolling() {
        let (mut state, ids) = state_with_live_children(1);
        for step in 0..60 {
            child_inner(
                &mut state,
                &ids[0],
                AgentEvent::Progress(format!("child step {step}")),
            );
        }
        state.reduce(UiEvent::Key(Key::Alt('j')));
        state.reduce(UiEvent::Key(Key::Alt('o')));
        let first_step = |frame: view::Frame| {
            frame
                .lines
                .iter()
                .filter(|line| line.region == pluto_tui::render::Region::Palette)
                .find_map(|line| {
                    let text = line.plain_text();
                    let (_, step) = text.split_once("child step ")?;
                    step.trim().parse::<usize>().ok()
                })
                .expect("the view shows child steps")
        };
        state.render_frame(&Theme::dark(), 120, 30);
        let shrunk = first_step(state.preview_frame(&Theme::dark(), 120, 14));
        state.reduce(UiEvent::Key(Key::PageUp));
        let scrolled = first_step(state.preview_frame(&Theme::dark(), 120, 14));
        assert_eq!(
            scrolled + crate::ui::child_session::PAGE_ROWS,
            shrunk,
            "PageUp moved from the shrunk view's top row"
        );
    }

    #[test]
    fn ctrl_o_in_the_child_session_view_expands_its_clipped_output() {
        for detail in [ActivityDetail::Compact, ActivityDetail::Verbose] {
            let (mut state, ids) = state_with_live_children_in(1, detail);
            let output = (1..=12)
                .map(|line| format!("OUT-LINE-{line:02}"))
                .collect::<Vec<_>>()
                .join("\n");
            let rows = load_child_session(
                &mut state,
                &ids[0],
                vec![
                    history_message(1, Role::User, "review part 1", None, &[]),
                    history_message(2, Role::Assistant, "", None, &["listing"]),
                    history_message(3, Role::Tool, &output, Some("listing"), &[]),
                ],
            );
            assert!(!rows.contains("OUT-LINE-12"), "{detail:?}:\n{rows}");
            state.reduce(UiEvent::Key(Key::Ctrl('o')));
            let expanded = child_session_rows(&mut state);
            assert!(expanded.contains("OUT-LINE-12"), "{detail:?}:\n{expanded}");
        }
    }

    #[test]
    fn a_bounded_child_replay_keeps_tool_names_declared_before_its_window() {
        for detail in [ActivityDetail::Compact, ActivityDetail::Verbose] {
            let (mut state, ids) = state_with_live_children_in(1, detail);
            let calls = (0..70)
                .map(|call| format!("cmd-{call}"))
                .collect::<Vec<_>>();
            let call_ids = calls.iter().map(String::as_str).collect::<Vec<_>>();
            let mut entries = vec![
                history_message(1, Role::User, "review part 1", None, &[]),
                history_message(2, Role::Assistant, "", None, &call_ids),
            ];
            entries.extend(
                calls
                    .iter()
                    .zip(3..)
                    .map(|(call, id)| history_message(id, Role::Tool, "ok", Some(call), &[])),
            );
            let rows = load_child_session(&mut state, &ids[0], entries);
            assert!(rows.contains("cmd-69"), "{detail:?}:\n{rows}");
            assert!(!rows.contains("✓ tool"), "{detail:?}:\n{rows}");
        }
    }

    #[test]
    fn a_child_replay_reports_omitted_output_only_past_its_block_limit() {
        for (prompts, omitted) in [(64, false), (65, true)] {
            let (mut state, ids) = state_with_live_children(1);
            let entries = (0..prompts)
                .map(|prompt| {
                    history_message(
                        prompt + 1,
                        Role::User,
                        &format!("prompt-{prompt}"),
                        None,
                        &[],
                    )
                })
                .collect();
            load_child_session(&mut state, &ids[0], entries);
            let child = state.screen().child(&ids[0]).unwrap();
            assert_eq!(child.dropped_oldest(), omitted, "{prompts} blocks");
            assert_eq!(
                child.transcript().cemented().iter().any(|item| matches!(
                    &item.content,
                    LiveContent::Echo(text) if text == "prompt-0"
                )),
                !omitted,
                "{prompts} blocks"
            );
        }
    }

    #[test]
    fn ctrl_o_shows_an_expansion_that_a_long_live_answer_follows() {
        for detail in [ActivityDetail::Compact, ActivityDetail::Verbose] {
            let (mut state, ids) = state_with_live_children_in(1, detail);
            let id = &ids[0];
            let output = (0..12)
                .map(|line| format!("EXPAND-OUTPUT-{line:02}"))
                .collect::<Vec<_>>()
                .join("\n");
            child_inner(
                &mut state,
                id,
                AgentEvent::ToolStarted {
                    id: "listing".to_string(),
                    name: "bash".to_string(),
                    args: r#"{"command":"listing"}"#.to_string(),
                },
            );
            child_inner(
                &mut state,
                id,
                AgentEvent::ToolResult {
                    id: "listing".to_string(),
                    name: "bash".to_string(),
                    output: output.clone(),
                    status: ToolStatus::Ok,
                },
            );
            child_inner(
                &mut state,
                id,
                AgentEvent::TextChunk(
                    (0..70)
                        .map(|paragraph| format!("LONG-ANSWER-{paragraph:02}\n\n"))
                        .collect(),
                ),
            );
            load_child_session(
                &mut state,
                id,
                vec![
                    history_message(1, Role::User, "review part 1", None, &[]),
                    history_message(2, Role::Assistant, "", None, &["listing"]),
                    history_message(3, Role::Tool, &output, Some("listing"), &[]),
                ],
            );
            child_session_rows_at(&mut state, 14);
            state.reduce(UiEvent::Key(Key::PageUp));
            assert!(child_session_rows_at(&mut state, 14).contains("newer rows below"));
            state.reduce(UiEvent::Key(Key::Ctrl('o')));
            // Seven body rows cannot hold the expansion, so it shows from its
            // first row; a taller view holds all of it.
            let short = child_session_rows_at(&mut state, 14);
            assert!(
                short.contains("EXPAND-OUTPUT-00") && !short.contains("LONG-ANSWER"),
                "{detail:?}:\n{short}"
            );
            let tall = child_session_rows_at(&mut state, 24);
            assert!(
                tall.contains("EXPAND-OUTPUT-00") && tall.contains("EXPAND-OUTPUT-11"),
                "{detail:?}:\n{tall}"
            );
        }
    }

    #[test]
    fn a_child_that_finishes_without_an_answer_settles_its_live_work() {
        for detail in [ActivityDetail::Compact, ActivityDetail::Verbose] {
            let (mut state, ids) = state_with_live_children_in(1, detail);
            let id = &ids[0];
            load_child_session(
                &mut state,
                id,
                vec![history_message(1, Role::User, "review part 1", None, &[])],
            );
            // The budget stops the child before its second call returns, so
            // the batch never completes on its own.
            child_inner(
                &mut state,
                id,
                AgentEvent::ToolBatch {
                    issuing_message_id: MessageId::from(2),
                    calls: ["last-call", "unreturned-call"]
                        .into_iter()
                        .map(|call| ToolBatchCall {
                            id: call.to_string(),
                            name: "read_file".to_string(),
                        })
                        .collect(),
                },
            );
            for call in ["last-call", "unreturned-call"] {
                child_inner(
                    &mut state,
                    id,
                    AgentEvent::ToolStarted {
                        id: call.to_string(),
                        name: "read_file".to_string(),
                        args: format!(r#"{{"absolute_path":"{call}.rs"}}"#),
                    },
                );
            }
            child_inner(
                &mut state,
                id,
                AgentEvent::ToolResult {
                    id: "last-call".to_string(),
                    name: "read_file".to_string(),
                    output: "LAST-TOOL-OUTPUT-PIN".to_string(),
                    status: ToolStatus::Ok,
                },
            );
            finish_child(&mut state, id, TerminalStatus::BudgetExhausted);
            let child = state.screen().child(id).unwrap();
            assert_eq!(child.transcript().live(), &LiveContent::Empty, "{detail:?}");
            assert!(!child.transcript().has_held_results(), "{detail:?}");
            state.reduce(UiEvent::Key(Key::Ctrl('o')));
            let expanded = child_session_rows(&mut state);
            assert!(
                expanded.contains("LAST-TOOL-OUTPUT-PIN"),
                "{detail:?}:\n{expanded}"
            );
        }
    }

    fn finish_child(state: &mut UiState, id: &SubagentId, status: TerminalStatus) {
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Subagent {
            id: id.clone(),
            ordinal: 1,
            event: Box::new(SubagentEvent::Terminal {
                snapshot: SubagentSnapshot {
                    id: id.clone(),
                    ordinal: 1,
                    agent: "review".to_string(),
                    title: "Review part 1".to_string(),
                    mode: SubagentMode::Spawn,
                    status: SubagentStatus::Finished(status),
                },
                outcome: SubagentOutcome {
                    status,
                    summary: "fixture summary".to_string(),
                    changed_files: ChangedFiles::default(),
                    verification: Vec::new(),
                    unresolved: Vec::new(),
                    truncation: OutcomeTruncation::default(),
                },
                usage: BudgetUsage::default(),
            }),
        })));
    }

    fn open_child_view(state: &mut UiState, id: &SubagentId) -> TranscriptRequestId {
        state.reduce(UiEvent::Key(Key::Alt('j')));
        transcript_load(state.reduce(UiEvent::Key(Key::Alt('o'))), id)
    }

    fn deliver_load(
        state: &mut UiState,
        id: &SubagentId,
        request: TranscriptRequestId,
        entries: Result<Vec<IdentifiedHistoryEntry>, String>,
    ) {
        state.reduce(UiEvent::App(PlutoEvent::Command(
            UiCommand::SubagentTranscriptLoaded {
                id: id.clone(),
                request,
                entries,
            },
        )));
    }

    fn cleanup(state: &mut UiState, id: &SubagentId, outcome: CleanupEventOutcome) {
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Subagent {
            id: id.clone(),
            ordinal: 1,
            event: Box::new(SubagentEvent::Cleanup(vec![CleanupEvent {
                id: id.clone(),
                outcome,
            }])),
        })));
    }

    #[test]
    fn a_reload_keeps_a_scrolled_views_distance_from_the_newest_output() {
        let (mut state, ids) = state_with_live_children(1);
        let id = &ids[0];
        let mut entries = vec![history_message(1, Role::User, "review part 1", None, &[])];
        for call in 0..50 {
            let call_id = format!("cmd-{call:02}");
            let message = 2 + i64::from(call) * 2;
            child_inner(
                &mut state,
                id,
                AgentEvent::ToolBatch {
                    issuing_message_id: MessageId::from(message),
                    calls: vec![ToolBatchCall {
                        id: call_id.clone(),
                        name: "bash".to_string(),
                    }],
                },
            );
            child_inner(
                &mut state,
                id,
                AgentEvent::ToolStarted {
                    id: call_id.clone(),
                    name: "bash".to_string(),
                    args: format!(r#"{{"command":"{call_id}"}}"#),
                },
            );
            child_inner(
                &mut state,
                id,
                AgentEvent::ToolResult {
                    id: call_id.clone(),
                    name: "bash".to_string(),
                    output: "ok".to_string(),
                    status: ToolStatus::Ok,
                },
            );
            entries.push(history_message(
                message,
                Role::Assistant,
                "",
                None,
                &[&call_id],
            ));
            entries.push(history_message(
                message + 1,
                Role::Tool,
                "ok",
                Some(&call_id),
                &[],
            ));
        }
        finish_child(&mut state, id, TerminalStatus::Completed);
        let request = open_child_view(&mut state, id);
        let commands = |rows: String| {
            rows.lines()
                .filter(|line| line.contains("cmd-"))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        child_session_rows_at(&mut state, 14);
        state.reduce(UiEvent::Key(Key::PageUp));
        let before = commands(child_session_rows_at(&mut state, 14));
        assert!(!before.is_empty() && !before.iter().any(|row| row.contains("cmd-49")));
        deliver_load(&mut state, id, request, Ok(entries));
        assert_eq!(commands(child_session_rows_at(&mut state, 14)), before);
    }

    #[test]
    fn a_load_keeps_lifecycle_notices_that_history_does_not_record() {
        let (mut state, ids) = state_with_live_children(1);
        let id = &ids[0];
        cleanup(&mut state, id, CleanupEventOutcome::FinalizationFailed);
        let request = open_child_view(&mut state, id);
        deliver_load(
            &mut state,
            id,
            request,
            Ok(vec![history_message(
                1,
                Role::User,
                "review part 1",
                None,
                &[],
            )]),
        );
        let rows = child_session_rows(&mut state);
        assert!(rows.contains("Child result could not be saved"), "{rows}");
        assert!(rows.contains("review part 1"), "{rows}");

        state.reduce(UiEvent::Key(Key::Esc));
        state.reduce(UiEvent::Key(Key::Ctrl('o')));
        let panel = state
            .render_frame(&Theme::dark(), 120, 40)
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(panel.contains("Child result could not be saved"), "{panel}");
    }

    #[test]
    fn a_restored_recovery_warning_survives_a_load_until_the_child_settles() {
        let mut state = UiState::new(test_registry());
        state.start_session("root");
        let id = SubagentId::try_from(format!("sa_{:032x}", 91)).unwrap();
        state.restore_subagents([SubagentRecord {
            id: id.clone(),
            parent_session_id: "root".to_string(),
            child_session_id: "child-1".to_string(),
            continuation_of: None,
            history_start_message_id: 0.into(),
            ordinal: 1,
            occurrence: ToolCallOccurrence {
                parent_session_id: "root".to_string(),
                issuing_message_id: MessageId::from(52),
                call_id: ToolCallId::from("delegate-1"),
            },
            operation_id: None,
            agent: "review".to_string(),
            model: "test/model".to_string(),
            mode: SubagentMode::Spawn,
            notice: NoticeState::Pending {
                kind: pluto_engine::history::CompletionNoticeKind::Spawn,
                notice_id: pluto_engine::history::NoticeId::for_subagent(&id),
            },
            prompt: "inspect".to_string(),
            title: "Review part 1".to_string(),
            status: SubagentRecordStatus::FinalizationFailed,
            outcome: None,
            input_tokens: None,
            output_tokens: None,
            started_at: std::time::SystemTime::now(),
            ended_at: None,
            retired_at: None,
        }]);
        let request = open_child_view(&mut state, &id);
        deliver_load(
            &mut state,
            &id,
            request,
            Ok(vec![history_message(
                1,
                Role::User,
                "review part 1",
                None,
                &[],
            )]),
        );
        let pending = "still pending recovery";
        let rows = child_session_rows(&mut state);
        assert!(rows.contains(pending), "{rows}");
        cleanup(&mut state, &id, CleanupEventOutcome::Finalized);
        let rows = child_session_rows(&mut state);
        assert!(!rows.contains(pending), "{rows}");
        assert!(rows.contains("Child cleanup finished"), "{rows}");
    }

    #[test]
    fn a_child_that_stops_mid_call_shows_the_call_cancelled() {
        for detail in [ActivityDetail::Compact, ActivityDetail::Verbose] {
            let (mut state, ids) = state_with_live_children_in(1, detail);
            let id = &ids[0];
            child_inner(
                &mut state,
                id,
                AgentEvent::ToolBatch {
                    issuing_message_id: MessageId::from(2),
                    calls: ["done", "read"]
                        .into_iter()
                        .map(|call| ToolBatchCall {
                            id: call.to_string(),
                            name: "read_file".to_string(),
                        })
                        .collect(),
                },
            );
            for (call, path) in [("done", "finished-file.rs"), ("read", "cancelled-file.rs")] {
                child_inner(
                    &mut state,
                    id,
                    AgentEvent::ToolStarted {
                        id: call.to_string(),
                        name: "read_file".to_string(),
                        args: format!(r#"{{"absolute_path":"{path}"}}"#),
                    },
                );
            }
            child_inner(
                &mut state,
                id,
                AgentEvent::ToolResult {
                    id: "done".to_string(),
                    name: "read_file".to_string(),
                    output: "contents".to_string(),
                    status: ToolStatus::Ok,
                },
            );
            finish_child(&mut state, id, TerminalStatus::Cancelled);
            let child = state.screen().child(id).unwrap();
            assert!(child.transcript().running().is_empty(), "{detail:?}");
            open_child_view(&mut state, id);
            let rows = child_session_rows(&mut state);
            let call = rows
                .lines()
                .find(|line| line.contains("cancelled-file.rs"))
                .unwrap_or_else(|| panic!("{detail:?}: the call vanished:\n{rows}"));
            assert!(call.contains('⊘'), "{detail:?}: {call}");
            assert!(
                rows.contains("finished-file.rs"),
                "{detail:?}: the settled call beside it vanished:\n{rows}"
            );
        }
    }

    #[test]
    fn a_superseded_transcript_load_changes_nothing() {
        let (mut state, ids) = state_with_live_children(1);
        let id = &ids[0];
        finish_child(&mut state, id, TerminalStatus::Completed);
        state.reduce(UiEvent::Key(Key::Alt('j')));
        let older = transcript_load(state.reduce(UiEvent::Key(Key::Ctrl('o'))), id);
        let newer = transcript_load(state.reduce(UiEvent::Key(Key::Alt('o'))), id);
        assert_ne!(older, newer);
        deliver_load(
            &mut state,
            id,
            newer,
            Ok(vec![history_message(
                1,
                Role::Assistant,
                "NEWER-PIN",
                None,
                &[],
            )]),
        );
        deliver_load(
            &mut state,
            id,
            older,
            Err("older request failed".to_string()),
        );
        deliver_load(
            &mut state,
            id,
            older,
            Ok(vec![history_message(
                1,
                Role::Assistant,
                "OLDER-PIN",
                None,
                &[],
            )]),
        );
        let rows = child_session_rows(&mut state);
        assert!(rows.contains("NEWER-PIN"), "{rows}");
        assert!(!rows.contains("OLDER-PIN"), "{rows}");
        assert!(!rows.contains("unavailable"), "{rows}");
        deliver_load(&mut state, id, newer, Err("newer retry failed".to_string()));
        let rows = child_session_rows(&mut state);
        assert!(
            rows.contains("NEWER-PIN") && rows.contains("unavailable"),
            "{rows}"
        );
    }

    #[test]
    fn a_childs_model_wait_counts_from_its_last_event_not_its_start() {
        let (mut state, ids) = state_with_live_children(1);
        let id = &ids[0];
        let quiet = std::time::Duration::from_secs(16);
        state.screen_mut().age_subagent_for_test(id, quiet);
        child_inner(
            &mut state,
            id,
            AgentEvent::ReasoningChunk("FRESH-REASONING-PIN\n".to_string()),
        );
        open_child_view(&mut state, id);
        let fresh = child_session_rows(&mut state);
        assert!(fresh.contains("FRESH-REASONING-PIN"), "{fresh}");
        assert!(!fresh.contains("Waiting for model"), "{fresh}");
        let phase = fresh
            .lines()
            .find(|line| line.contains("Thinking"))
            .unwrap_or_else(|| panic!("no reasoning header:\n{fresh}"));
        assert!(
            !phase.contains("16s"),
            "the phase clock counts the child's life: {phase}"
        );
        state.screen_mut().age_subagent_for_test(id, quiet);
        let silent = child_session_rows(&mut state);
        assert!(silent.contains("Waiting for model"), "{silent}");
    }

    #[test]
    fn a_live_child_keeps_animating_after_the_root_turn_ends() {
        let (mut state, ids) = state_with_live_children(1);
        let id = &ids[0];
        child_inner(
            &mut state,
            id,
            AgentEvent::ToolStarted {
                id: "long-call".to_string(),
                name: "bash".to_string(),
                args: r#"{"command":"long detached command"}"#.to_string(),
            },
        );
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::PromptTurnComplete {
                response: "root done".to_string(),
            },
        )));
        assert!(!state.screen().turn().is_busy());
        assert!(state.tick_needs_draw());
        open_child_view(&mut state, id);
        let call_row = |rows: String| {
            rows.lines()
                .find(|line| line.contains("long detached command"))
                .map(str::to_owned)
                .unwrap_or_else(|| panic!("the running call is not shown:\n{rows}"))
        };
        let before = call_row(child_session_rows(&mut state));
        state.reduce(UiEvent::Tick);
        assert_ne!(call_row(child_session_rows(&mut state)), before);
        finish_child(&mut state, id, TerminalStatus::Completed);
        assert!(!state.tick_needs_draw());
    }

    fn progress_steps(state: &mut UiState, id: &SubagentId, steps: std::ops::Range<usize>) {
        for step in steps {
            child_inner(
                state,
                id,
                AgentEvent::Progress(format!("child step {step:02}")),
            );
        }
    }

    fn visible_steps(rows: &str) -> Vec<String> {
        rows.lines()
            .filter(|line| line.contains("child step"))
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn a_reload_of_a_following_view_shows_the_newest_output() {
        let (mut state, ids) = state_with_live_children(1);
        let id = &ids[0];
        progress_steps(&mut state, id, 0..40);
        let request = open_child_view(&mut state, id);
        child_session_rows_at(&mut state, 14);
        let entries = (0..60)
            .map(|step| {
                history_message(
                    step + 1,
                    Role::Assistant,
                    &format!("saved step {step:02}"),
                    None,
                    &[],
                )
            })
            .collect();
        deliver_load(&mut state, id, request, Ok(entries));
        let rows = child_session_rows_at(&mut state, 14);
        assert!(rows.contains("saved step 59"), "{rows}");
    }

    #[test]
    fn view_changes_that_add_no_rows_keep_a_scrolled_view_still() {
        let (mut state, ids) = state_with_live_children(1);
        let id = &ids[0];
        progress_steps(&mut state, id, 0..40);
        open_child_view(&mut state, id);
        child_session_rows_at(&mut state, 14);
        state.reduce(UiEvent::Key(Key::PageUp));
        let scrolled = visible_steps(&child_session_rows_at(&mut state, 14));
        assert!(!scrolled.is_empty());
        state.reduce(UiEvent::Key(Key::Ctrl('o')));
        assert_eq!(
            visible_steps(&child_session_rows_at(&mut state, 14)),
            scrolled,
            "Ctrl+o with nothing to expand"
        );
        finish_child(&mut state, id, TerminalStatus::Completed);
        assert_eq!(
            visible_steps(&child_session_rows_at(&mut state, 14)),
            scrolled,
            "the child finished"
        );
    }

    #[test]
    fn the_inline_panel_does_not_advertise_root_chords_for_a_child() {
        let (mut state, ids) = state_with_live_children(1);
        let id = &ids[0];
        // The panel shows two live rows, so the one-row model wait after a
        // result is the hint it can actually show.
        child_inner(
            &mut state,
            id,
            AgentEvent::ToolStarted {
                id: "listing".to_string(),
                name: "bash".to_string(),
                args: r#"{"command":"listing"}"#.to_string(),
            },
        );
        child_inner(
            &mut state,
            id,
            AgentEvent::ToolResult {
                id: "listing".to_string(),
                name: "bash".to_string(),
                output: "ok".to_string(),
                status: ToolStatus::Ok,
            },
        );
        state
            .screen_mut()
            .age_subagent_for_test(id, std::time::Duration::from_secs(16));
        state.reduce(UiEvent::Key(Key::Alt('j')));
        state.reduce(UiEvent::Key(Key::Ctrl('o')));
        let rows = state
            .render_frame(&Theme::dark(), 120, 40)
            .lines
            .iter()
            .filter(|line| line.region == pluto_tui::render::Region::Live)
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rows.contains("no model update for 16s"), "{rows}");
        assert!(!rows.contains("esc cancels"), "{rows}");
    }

    #[test]
    fn a_load_for_a_child_the_view_left_does_not_disturb_the_shown_child() {
        let (mut state, ids) = state_with_live_children(2);
        progress_steps(&mut state, &ids[1], 0..40);
        let first = open_child_view(&mut state, &ids[0]);
        transcript_load(state.reduce(UiEvent::Key(Key::Alt('j'))), &ids[1]);
        child_session_rows_at(&mut state, 14);
        state.reduce(UiEvent::Key(Key::PageUp));
        let scrolled = visible_steps(&child_session_rows_at(&mut state, 14));
        deliver_load(
            &mut state,
            &ids[0],
            first,
            Ok(vec![history_message(
                1,
                Role::Assistant,
                "FIRST-CHILD-PIN",
                None,
                &[],
            )]),
        );
        let rows = child_session_rows_at(&mut state, 14);
        assert!(!rows.contains("FIRST-CHILD-PIN"), "{rows}");
        assert_eq!(visible_steps(&rows), scrolled);
    }

    #[test]
    fn a_childs_edit_preparation_times_from_its_first_draft() {
        for detail in [ActivityDetail::Compact, ActivityDetail::Verbose] {
            let (mut state, ids) = state_with_live_children_in(1, detail);
            let id = &ids[0];
            open_child_view(&mut state, id);
            let ticks = |state: &mut UiState, count: usize| {
                for _ in 0..count {
                    state.reduce(UiEvent::Tick);
                }
            };
            let draft = |state: &mut UiState, args_bytes: usize| {
                child_inner(
                    state,
                    id,
                    AgentEvent::ToolCallPreparing {
                        name: "edit_file".to_string(),
                        args_bytes,
                    },
                );
            };
            let preparing = |state: &mut UiState| {
                let rows = child_session_rows(state);
                rows.lines()
                    .find(|line| line.contains("Preparing edit"))
                    .map(str::to_owned)
                    .unwrap_or_else(|| panic!("{detail:?}: no preparation row:\n{rows}"))
            };
            ticks(&mut state, 300);
            draft(&mut state, 2048);
            let first = preparing(&mut state);
            assert!(first.ends_with(" 0s"), "{detail:?}: {first}");
            ticks(&mut state, 25);
            draft(&mut state, 4096);
            let updated = preparing(&mut state);
            assert!(updated.ends_with(" 2s"), "{detail:?}: {updated}");

            child_inner(
                &mut state,
                id,
                AgentEvent::ToolStarted {
                    id: "edit".to_string(),
                    name: "edit_file".to_string(),
                    args: r#"{"path":"src/lib.rs"}"#.to_string(),
                },
            );
            child_inner(
                &mut state,
                id,
                AgentEvent::ToolResult {
                    id: "edit".to_string(),
                    name: "edit_file".to_string(),
                    output: "edited".to_string(),
                    status: ToolStatus::Ok,
                },
            );
            ticks(&mut state, 100);
            draft(&mut state, 1024);
            let later = preparing(&mut state);
            assert!(later.ends_with(" 0s"), "{detail:?}: {later}");
        }
    }

    #[test]
    fn a_childs_live_rows_do_not_advertise_root_chords() {
        let (mut state, ids) = state_with_live_children(1);
        child_inner(
            &mut state,
            &ids[0],
            AgentEvent::ReasoningChunk("thought-1\nthought-2\nthought-3\nthought-4\n".to_string()),
        );
        let rows = load_child_session(
            &mut state,
            &ids[0],
            vec![history_message(1, Role::User, "review part 1", None, &[])],
        );
        assert!(rows.contains("thought-4"), "{rows}");
        assert!(!rows.contains("Ctrl+R"), "{rows}");
        assert!(!rows.contains("Esc stop"), "{rows}");
    }

    #[test]
    fn alt_o_without_a_selected_child_opens_nothing() {
        let (mut state, _) = state_with_live_children(1);
        assert!(state.reduce(UiEvent::Key(Key::Alt('o'))).is_empty());
        assert!(!child_session_open(&state));
    }

    #[test]
    fn child_approval_input_keeps_the_root_wait_phase_visible() {
        let mut state = UiState::new(test_registry());
        state.start_session("root");
        state.screen_mut().set_input("initial task");
        state.reduce(UiEvent::Key(Key::Enter));
        let id = SubagentId::try_from(format!("sa_{:032x}", 81)).unwrap();
        let issuing_message_id = MessageId::from(82);
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Subagent {
            id: id.clone(),
            ordinal: 1,
            event: Box::new(SubagentEvent::Spawned {
                snapshot: SubagentSnapshot {
                    id: id.clone(),
                    ordinal: 1,
                    agent: "review".to_string(),
                    title: "Review the change".to_string(),
                    mode: SubagentMode::Spawn,
                    status: SubagentStatus::Working,
                },
                occurrence: ToolCallOccurrence {
                    parent_session_id: "root".to_string(),
                    issuing_message_id,
                    call_id: ToolCallId::from("wait-child-delegate"),
                },
                model: "test/model".to_string(),
                child_session_id: "wait-child-session".to_string(),
            }),
        })));
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::TextChunk(
            "The root answer is ready.".into(),
        ))));
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ChildrenWaitStarted,
        )));
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Subagent {
            id: id.clone(),
            ordinal: 1,
            event: Box::new(SubagentEvent::Inner(Box::new(
                AgentEvent::ApprovalRequested {
                    issuing_message_id,
                    request_id: "wait-child-approval".to_string(),
                    calls: vec![ApprovalCall::new(
                        "wait-child-call",
                        "bash",
                        r#"{"command":"cargo test"}"#,
                        ApprovalReason::SandboxUnavailable,
                    )],
                },
            ))),
        })));

        assert_eq!(state.screen().approval().unwrap().subagent_id(), Some(&id));
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Char('y'))),
            vec![UiEffect::ResolveSubagentApproval {
                id: id.clone(),
                request_id: ToolCallId::from("wait-child-approval"),
                decisions: vec![(
                    ToolCallId::from("wait-child-call"),
                    ApprovalDecision::AllowOnce,
                )],
            }]
        );
        assert_eq!(
            state.screen().transcript().live(),
            &LiveContent::WaitingChildren
        );
        assert!(state.screen().turn().is_busy());

        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ChildrenWaitEnded,
        )));
        assert!(matches!(
            state.screen().transcript().live(),
            LiveContent::Spinner { label, .. } if label == "Thinking"
        ));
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

    /// A progress message settles only a safe paragraph prefix before itself,
    /// keeping the remaining live Markdown below it in order without ending
    /// the turn.
    #[test]
    fn progress_cements_below_the_work_that_preceded_it() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("read the file");
        state.screen_mut().submit_input();
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::TextChunk(
            "before the trim\n\nstill streaming".to_string(),
        ))));
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Progress(
            "elided 2 earlier tool results".to_string(),
        ))));

        let cemented = state.screen().transcript().cemented();
        let answer = cemented
            .iter()
            .position(|item| matches!(&item.content, LiveContent::Markdown(text) if text.trim() == "before the trim"))
            .expect("the completed paragraph must be settled into scrollback");
        let progress = cemented
            .iter()
            .position(|item| matches!(&item.content, LiveContent::Notice(text) if text.contains("elided")))
            .expect("the progress message must reach scrollback");
        assert!(
            answer < progress,
            "the trim notice must follow the text that preceded it: {cemented:#?}"
        );
        assert!(matches!(
            state.screen().transcript().live(),
            LiveContent::Markdown(rest) if rest == "still streaming"
        ));
        assert!(state.screen().turn().is_busy());
    }

    #[test]
    fn idle_progress_leaves_composer_available_and_not_cancelling() {
        let mut state = UiState::new(test_registry());
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Progress(
            "Background command bg_1 finished (exit 0)".to_string(),
        ))));

        assert!(!state.screen().turn().is_busy());
        assert!(!state.screen().turn().is_cancelling());
        assert!(state.screen().transcript().cemented().iter().any(|item| {
            matches!(&item.content, LiveContent::Notice(text) if text.contains("bg_1"))
        }));

        state
            .screen_mut()
            .set_input("follow up after background notice");
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::SubmitPrompt(
                "follow up after background notice".to_string()
            )]
        );
    }

    #[test]
    fn progress_does_not_split_open_code_fence_markdown() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("write a script");
        state.screen_mut().submit_input();
        let prefix = "```rust\nfn main() {\n\n// still writing\n";
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::TextChunk(
            prefix.to_string(),
        ))));
        let cemented_before = state.screen().transcript().cemented().len();

        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Progress(
            "Context summarized: 2 earlier entries replaced, 4 KB reclaimed".to_string(),
        ))));

        let new_items = &state.screen().transcript().cemented()[cemented_before..];
        assert_eq!(new_items.len(), 1);
        assert!(matches!(new_items[0].content, LiveContent::Notice(_)));
        assert!(
            !new_items
                .iter()
                .any(|item| matches!(item.content, LiveContent::Markdown(_))),
            "an unclosed fence prefix must never cement beside a notice"
        );
        assert_eq!(
            state.screen().transcript().live(),
            &LiveContent::Markdown(prefix.to_string())
        );
        assert!(state.screen().turn().is_busy());

        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::TextChunk(
            "}\n```\n".to_string(),
        ))));
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::PromptTurnComplete {
                response: "done".to_string(),
            },
        )));

        let markdowns: Vec<&str> = state
            .screen()
            .transcript()
            .cemented()
            .iter()
            .filter_map(|item| match &item.content {
                LiveContent::Markdown(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            markdowns.concat(),
            "```rust\nfn main() {\n\n// still writing\n}\n```\n"
        );
        assert_eq!(
            markdowns.len(),
            1,
            "the fence was split into pieces: {markdowns:?}"
        );
    }

    #[test]
    fn progress_beside_open_compact_rail_does_not_freeze_unresolved_rows() {
        let mut state = UiState::new(test_registry());
        state
            .screen_mut()
            .set_activity_detail(ActivityDetail::Compact);
        state.screen_mut().set_input("run background jobs");
        state.screen_mut().submit_input();
        for (id, command) in [("bg-call-1", "sleep 1"), ("bg-call-2", "sleep 2")] {
            state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolStarted {
                id: id.to_string(),
                name: "bash".to_string(),
                args: format!(r#"{{"command":"{command}","run_in_background":true}}"#),
            })));
        }
        assert!(state.screen().transcript().has_unresolved_rail());

        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Progress(
            "Background command bg_1 finished (exit 0). Call bash_output with task_id=\"bg_1\" to inspect output."
                .to_string(),
        ))));

        assert!(state.screen().turn().is_busy());
        assert!(!state.screen().turn().is_cancelling());
        match state.screen().transcript().live() {
            LiveContent::Activity(activity) => {
                assert_eq!(activity.calls.len(), 2);
                assert!(activity.calls.iter().all(|call| call.status.is_none()));
            }
            other => panic!("open compact rail was replaced by {other:?}"),
        }
        assert!(
            !state
                .screen()
                .transcript()
                .cemented()
                .iter()
                .any(|item| matches!(item.content, LiveContent::ActivityReceipt(_))),
            "progress cemented an unresolved ActivityReceipt"
        );

        for (id, output) in [
            ("bg-call-1", "first-output"),
            ("bg-call-2", "second-output"),
        ] {
            state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolResult {
                id: id.to_string(),
                name: "bash".to_string(),
                output: output.to_string(),
                status: ToolStatus::Ok,
            })));
        }

        let mut all_calls = Vec::new();
        for item in state.screen().transcript().cemented() {
            if let LiveContent::ActivityReceipt(activity) = &item.content {
                all_calls.extend(activity.calls.iter());
            }
        }
        if let LiveContent::Activity(activity) = state.screen().transcript().live() {
            all_calls.extend(activity.calls.iter());
        }
        for (id, output) in [
            ("bg-call-1", "first-output"),
            ("bg-call-2", "second-output"),
        ] {
            let matching: Vec<_> = all_calls.iter().filter(|call| call.id == id).collect();
            assert_eq!(matching.len(), 1, "{id} rendered {matching:?}");
            assert_eq!(matching[0].status, Some(ToolStatus::Ok));
            assert_eq!(matching[0].output, output);
        }
    }

    #[test]
    fn progress_does_not_close_open_compact_reasoning_window() {
        let mut state = UiState::new(test_registry());
        state
            .screen_mut()
            .set_activity_detail(ActivityDetail::Compact);
        state.screen_mut().set_input("think then work");
        state.screen_mut().submit_input();
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ReasoningChunk(
            "Considering background command output before the next sentence.".to_string(),
        ))));
        let started = state.screen().turn().reasoning_started();
        assert!(started.is_some());

        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Progress(
            "Background task update while reasoning".to_string(),
        ))));

        assert_eq!(state.screen().turn().reasoning_started(), started);
        assert!(state.screen().turn().is_busy());
        assert!(
            state
                .screen()
                .transcript()
                .cemented()
                .iter()
                .all(|item| { !matches!(item.content, LiveContent::ThoughtReceipt { .. }) })
        );
        assert!(matches!(
            state.screen().transcript().live(),
            LiveContent::Activity(activity) if activity.has_reasoning()
        ));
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
            "Context sizing has not been measured for the current model yet.\nCompaction mode: reported with the next sizing snapshot\nPrompt cache: no requests yet"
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
            cached_input_tokens: Some(0),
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
    fn prompt_cache_counts_only_root_requests_and_outlives_a_model_switch() {
        let usage = |input_tokens, cached_input_tokens| AgentEvent::StreamUsage {
            input_tokens,
            output_tokens: 1,
            cached_input_tokens,
            cache_write_tokens: 0,
        };
        let child = |event| AgentEvent::Subagent {
            id: SubagentId::try_from(format!("sa_{:032x}", 7)).unwrap(),
            ordinal: 1,
            event: Box::new(SubagentEvent::Inner(Box::new(event))),
        };
        let auxiliary = AgentEvent::AuxiliaryUsage {
            usage: Some(pluto_engine::providers::TokenUsage {
                input_tokens: 70_000,
                cached_input_tokens: Some(70_000),
                ..Default::default()
            }),
        };
        let mut state = UiState::new(test_registry());
        state.start_session("root");
        for event in [
            usage(100, Some(80)),
            child(usage(50_000, Some(0))),
            child(AgentEvent::RequestUsageUnreported),
            auxiliary,
            usage(1_000, None),
            AgentEvent::RequestUsageUnreported,
        ] {
            state.reduce(UiEvent::App(PlutoEvent::Agent(event)));
        }
        state
            .screen_mut()
            .invalidate_context_for_model_switch(8_192);
        state.reduce(UiEvent::App(PlutoEvent::Agent(usage(100, Some(0)))));

        let report = state.screen().context_report();
        let cache = &report[report.find("Prompt cache").expect("cache lines")..];
        assert_eq!(
            cache,
            "Prompt cache: 40% of 200 input tokens (80 cached)\n\
             Prompt cache coverage: reported by 2 of 4 requests\n\
             Prompt cache, last request: 0%\n\
             Prompt cache scope: main requests this run, across model and agent switches"
        );
    }

    #[test]
    fn child_usage_adds_to_session_spend_without_changing_root_context_or_double_counting_terminal()
    {
        fn event(id: SubagentId, ordinal: u16, event: SubagentEvent) -> AgentEvent {
            AgentEvent::Subagent {
                id,
                ordinal,
                event: Box::new(event),
            }
        }

        fn outcome() -> SubagentOutcome {
            SubagentOutcome {
                status: TerminalStatus::Completed,
                summary: "done".to_string(),
                changed_files: ChangedFiles::default(),
                verification: Vec::new(),
                unresolved: Vec::new(),
                truncation: OutcomeTruncation::default(),
            }
        }

        let mut state = UiState::new(test_registry());
        state.start_session("root");
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::StreamUsage {
            input_tokens: 500,
            output_tokens: 50,
            cached_input_tokens: Some(0),
            cache_write_tokens: 0,
        })));
        let first = SubagentId::try_from(format!("sa_{:032x}", 31)).unwrap();
        let second = SubagentId::try_from(format!("sa_{:032x}", 32)).unwrap();
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolBatch {
            issuing_message_id: MessageId::from(41),
            calls: vec![
                pluto_engine::agent::ToolBatchCall {
                    id: "delegate-one".to_string(),
                    name: "delegate".to_string(),
                },
                pluto_engine::agent::ToolBatchCall {
                    id: "delegate-two".to_string(),
                    name: "delegate".to_string(),
                },
            ],
        })));
        for (ordinal, id, call_id) in [
            (1, first.clone(), "delegate-one"),
            (2, second.clone(), "delegate-two"),
        ] {
            state.reduce(UiEvent::App(PlutoEvent::Agent(event(
                id.clone(),
                ordinal,
                SubagentEvent::Spawned {
                    snapshot: SubagentSnapshot {
                        id: id.clone(),
                        ordinal,
                        agent: "review".to_string(),
                        title: format!("Child {ordinal}"),
                        mode: SubagentMode::Spawn,
                        status: SubagentStatus::Working,
                    },
                    occurrence: ToolCallOccurrence {
                        parent_session_id: "root".to_string(),
                        issuing_message_id: MessageId::from(41),
                        call_id: ToolCallId::from(call_id),
                    },
                    model: "test/model".to_string(),
                    child_session_id: format!("child-{ordinal}"),
                },
            ))));
        }

        state.reduce(UiEvent::App(PlutoEvent::Agent(event(
            first.clone(),
            1,
            SubagentEvent::Inner(Box::new(AgentEvent::StreamUsage {
                input_tokens: 100,
                output_tokens: 10,
                cached_input_tokens: Some(40),
                cache_write_tokens: 3,
            })),
        ))));
        state.reduce(UiEvent::App(PlutoEvent::Agent(event(
            second.clone(),
            2,
            SubagentEvent::Inner(Box::new(AgentEvent::AuxiliaryUsage {
                usage: Some(pluto_engine::providers::TokenUsage {
                    input_tokens: 200,
                    output_tokens: 20,
                    cached_input_tokens: Some(75),
                    cache_write_tokens: 4,
                }),
            })),
        ))));
        let unknown = SubagentId::try_from(format!("sa_{:032x}", 33)).unwrap();
        state.reduce(UiEvent::App(PlutoEvent::Agent(event(
            unknown,
            3,
            SubagentEvent::Inner(Box::new(AgentEvent::StreamUsage {
                input_tokens: 9_000,
                output_tokens: 900,
                cached_input_tokens: Some(0),
                cache_write_tokens: 0,
            })),
        ))));
        state.reduce(UiEvent::App(PlutoEvent::Agent(event(
            first.clone(),
            9,
            SubagentEvent::Inner(Box::new(AgentEvent::StreamUsage {
                input_tokens: 8_000,
                output_tokens: 800,
                cached_input_tokens: Some(0),
                cache_write_tokens: 0,
            })),
        ))));

        let first_terminal = SubagentEvent::Terminal {
            snapshot: SubagentSnapshot {
                id: first.clone(),
                ordinal: 1,
                agent: "review".to_string(),
                title: "Child 1".to_string(),
                mode: SubagentMode::Spawn,
                status: SubagentStatus::Finished(
                    pluto_engine::history::SubagentTerminalStatus::Completed,
                ),
            },
            outcome: outcome(),
            usage: BudgetUsage {
                reported_input_tokens: 140,
                reported_output_tokens: 14,
                cached_input_tokens: 60,
                cache_write_tokens: 4,
                ..BudgetUsage::default()
            },
        };
        state.reduce(UiEvent::App(PlutoEvent::Agent(event(
            first.clone(),
            1,
            first_terminal.clone(),
        ))));
        state.reduce(UiEvent::App(PlutoEvent::Agent(event(
            first,
            1,
            first_terminal,
        ))));
        state.reduce(UiEvent::App(PlutoEvent::Agent(event(
            second.clone(),
            2,
            SubagentEvent::Terminal {
                snapshot: SubagentSnapshot {
                    id: second,
                    ordinal: 2,
                    agent: "review".to_string(),
                    title: "Child 2".to_string(),
                    mode: SubagentMode::Spawn,
                    status: SubagentStatus::Finished(
                        pluto_engine::history::SubagentTerminalStatus::Completed,
                    ),
                },
                outcome: outcome(),
                usage: BudgetUsage {
                    reported_input_tokens: 250,
                    reported_output_tokens: 25,
                    cached_input_tokens: 90,
                    cache_write_tokens: 5,
                    ..BudgetUsage::default()
                },
            },
        ))));

        let meter = state.screen().tokens();
        assert_eq!(meter.context_tokens(), 500);
        assert_eq!(meter.input_tokens(), 890);
        assert_eq!(meter.output_tokens(), 89);
        assert_eq!(
            state
                .screen()
                .child(&SubagentId::try_from(format!("sa_{:032x}", 31)).unwrap())
                .unwrap()
                .token_spend()
                .total(),
            154
        );
        assert_eq!(
            state
                .screen()
                .child(&SubagentId::try_from(format!("sa_{:032x}", 32)).unwrap())
                .unwrap()
                .token_spend()
                .total(),
            275
        );
    }

    #[test]
    fn restored_child_usage_counts_once_and_keeps_root_context_occupancy() {
        fn record(id: SubagentId, ordinal: u16, input: u64, output: u64) -> SubagentRecord {
            SubagentRecord {
                id: id.clone(),
                parent_session_id: "root".to_string(),
                child_session_id: format!("child-{ordinal}"),
                continuation_of: None,
                history_start_message_id: 0.into(),
                ordinal,
                occurrence: ToolCallOccurrence {
                    parent_session_id: "root".to_string(),
                    issuing_message_id: MessageId::from(52),
                    call_id: ToolCallId::from(format!("delegate-{ordinal}")),
                },
                operation_id: None,
                agent: "review".to_string(),
                model: "test/model".to_string(),
                mode: SubagentMode::Spawn,
                notice: NoticeState::Pending {
                    kind: pluto_engine::history::CompletionNoticeKind::Spawn,
                    notice_id: pluto_engine::history::NoticeId::for_subagent(&id),
                },
                prompt: "inspect".to_string(),
                title: format!("Child {ordinal}"),
                status: SubagentRecordStatus::Terminal(
                    pluto_engine::history::SubagentTerminalStatus::Completed,
                ),
                outcome: None,
                input_tokens: Some(input),
                output_tokens: Some(output),
                started_at: std::time::SystemTime::UNIX_EPOCH,
                ended_at: Some(std::time::SystemTime::UNIX_EPOCH),
                retired_at: Some(std::time::SystemTime::UNIX_EPOCH),
            }
        }

        let first = record(
            SubagentId::try_from(format!("sa_{:032x}", 41)).unwrap(),
            1,
            100,
            10,
        );
        let second = record(
            SubagentId::try_from(format!("sa_{:032x}", 42)).unwrap(),
            2,
            200,
            20,
        );
        let foreign = record(
            SubagentId::try_from(format!("sa_{:032x}", 43)).unwrap(),
            3,
            9_000,
            900,
        );
        let mut foreign = foreign;
        foreign.parent_session_id = "another-root".to_string();
        foreign.occurrence.parent_session_id = "another-root".to_string();

        let mut state = UiState::new(test_registry());
        state.start_session("root");
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::StreamUsage {
            input_tokens: 500,
            output_tokens: 50,
            cached_input_tokens: Some(0),
            cache_write_tokens: 0,
        })));
        state.restore_subagents([first.clone(), second.clone()]);
        state.restore_subagents([first, second, foreign]);

        let meter = state.screen().tokens();
        assert_eq!(meter.context_tokens(), 500);
        assert_eq!(meter.input_tokens(), 800);
        assert_eq!(meter.output_tokens(), 80);
    }

    #[test]
    fn child_inspection_restores_tool_count_and_latest_successful_plan_from_full_history() {
        fn identified(id: i64, entry: HistoryEntry) -> IdentifiedHistoryEntry {
            IdentifiedHistoryEntry {
                id: MessageId::from(id),
                entry,
            }
        }

        fn assistant_tool(id: &str, name: &str) -> ToolCall {
            ToolCall {
                id: ToolCallId::from(id),
                name: name.to_string(),
                args: "{}".to_string().into(),
            }
        }

        fn assistant(calls: Vec<ToolCall>) -> HistoryEntry {
            HistoryEntry::Message(Message {
                role: Role::Assistant,
                content: String::new(),
                tool_call_id: None,
                tool_calls: calls,
                reasoning: None,
                tool_status: None,
            })
        }

        fn tool_result(call_id: &str, status: ToolOutcome, content: String) -> HistoryEntry {
            HistoryEntry::Message(Message {
                role: Role::Tool,
                content,
                tool_call_id: Some(call_id.to_string()),
                tool_calls: Vec::new(),
                reasoning: None,
                tool_status: Some(status),
            })
        }

        fn plan(label: &str) -> PlanReport {
            PlanReport {
                items: vec![
                    PlanItem {
                        content: format!("{label} completed"),
                        status: PlanStatus::Done,
                    },
                    PlanItem {
                        content: format!("{label} remaining"),
                        status: PlanStatus::InProgress,
                    },
                ],
                done: 1,
                total: 2,
            }
        }

        let id = SubagentId::try_from(format!("sa_{:032x}", 77)).unwrap();
        let root_message_id = MessageId::from(700);
        let root_call_id = ToolCallId::from("delegate-call");
        let root_entries = [identified(
            root_message_id.as_i64(),
            assistant(vec![ToolCall {
                id: root_call_id.clone(),
                name: "delegate".to_string(),
                args: "{}".to_string().into(),
            }]),
        )];
        let child_record = SubagentRecord {
            id: id.clone(),
            parent_session_id: "root".to_string(),
            child_session_id: "child-77".to_string(),
            continuation_of: None,
            history_start_message_id: 0.into(),
            ordinal: 1,
            occurrence: ToolCallOccurrence {
                parent_session_id: "root".to_string(),
                issuing_message_id: root_message_id,
                call_id: root_call_id,
            },
            operation_id: None,
            agent: "review".to_string(),
            model: "test/model".to_string(),
            mode: SubagentMode::Spawn,
            notice: pluto_engine::history::NoticeState::Pending {
                kind: pluto_engine::history::CompletionNoticeKind::Spawn,
                notice_id: pluto_engine::history::NoticeId::for_subagent(&id),
            },
            prompt: "inspect".to_string(),
            title: "Review the patch".to_string(),
            status: SubagentRecordStatus::Terminal(SubagentTerminalStatus::Completed),
            outcome: None,
            input_tokens: Some(30),
            output_tokens: Some(4),
            started_at: std::time::SystemTime::UNIX_EPOCH,
            ended_at: Some(std::time::SystemTime::UNIX_EPOCH),
            retired_at: Some(std::time::SystemTime::UNIX_EPOCH),
        };
        let root_plan = plan("root");
        let latest_child_plan = plan("latest child");

        let mut state = UiState::new(test_registry());
        state.start_session("root");
        state.screen_mut().accept_task_list(root_plan.clone());
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::StreamUsage {
            input_tokens: 900,
            output_tokens: 90,
            cached_input_tokens: Some(0),
            cache_write_tokens: 0,
        })));
        state.restore_identified_transcript(&root_entries, 20);
        state.restore_subagents([child_record]);
        assert_eq!(state.screen().child(&id).unwrap().tool_count(), None);
        assert!(state.screen().child(&id).unwrap().plan().is_none());

        state.reduce(UiEvent::Key(Key::Alt('j')));
        let initial_frame = state.render_frame(&Theme::dark(), 140, 32);
        let initial_rows = initial_frame
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        let initial_band = initial_frame
            .lines
            .iter()
            .filter(|line| line.region == pluto_tui::render::Region::StateBand)
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            initial_band.contains("#1 review · Finished"),
            "{initial_band}"
        );
        assert!(!initial_band.contains("Ctrl+o inspect"), "{initial_band}");
        assert!(!initial_band.contains("Alt+o open"), "{initial_band}");
        assert!(!initial_band.contains("tools unknown"), "{initial_band}");
        assert!(!initial_band.contains("tokens"), "{initial_band}");
        assert!(!initial_band.contains("elapsed"), "{initial_band}");
        assert!(initial_rows.contains("Review the patch"), "{initial_rows}");
        let request = transcript_load(state.reduce(UiEvent::Key(Key::Ctrl('o'))), &id);

        let mut child_history = vec![
            identified(1, assistant(vec![assistant_tool("reused", "update_plan")])),
            identified(
                2,
                tool_result(
                    "reused",
                    ToolOutcome::Ok,
                    serde_json::to_string(&plan("old child")).unwrap(),
                ),
            ),
            identified(3, assistant(vec![assistant_tool("reused", "update_plan")])),
            identified(
                4,
                tool_result(
                    "reused",
                    ToolOutcome::Ok,
                    serde_json::to_string(&latest_child_plan).unwrap(),
                ),
            ),
        ];
        child_history.extend((0..70).map(|index| {
            identified(
                5 + index,
                HistoryEntry::Message(Message {
                    role: Role::User,
                    content: format!("older transcript row {index}"),
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: None,
                }),
            )
        }));
        child_history.push(identified(
            75,
            assistant(vec![assistant_tool("reused", "update_plan")]),
        ));
        child_history.push(identified(
            76,
            tool_result(
                "reused",
                ToolOutcome::Err,
                "a later failed plan update".to_string(),
            ),
        ));

        let before_load_tokens = state.screen().tokens().clone();
        let before_load_root_plan = state
            .screen()
            .task_list()
            .expect("root plan remains live")
            .report()
            .clone();
        state.reduce(UiEvent::App(PlutoEvent::Command(
            UiCommand::SubagentTranscriptLoaded {
                id: id.clone(),
                request,
                entries: Ok(child_history.clone()),
            },
        )));

        let child = state.screen().child(&id).unwrap();
        assert_eq!(child.tool_count(), Some(3));
        assert_eq!(child.plan(), Some(&latest_child_plan));
        assert_eq!(state.screen().tokens(), &before_load_tokens);
        assert_eq!(
            state.screen().task_list().unwrap().report(),
            &before_load_root_plan
        );
        state.reduce(UiEvent::App(PlutoEvent::Command(
            UiCommand::SubagentTranscriptLoaded {
                id: id.clone(),
                request,
                entries: Ok(child_history),
            },
        )));
        let child = state.screen().child(&id).unwrap();
        assert_eq!(child.tool_count(), Some(3));
        assert_eq!(child.plan(), Some(&latest_child_plan));
        assert_eq!(state.screen().tokens(), &before_load_tokens);
        assert_eq!(
            state.screen().task_list().unwrap().report(),
            &before_load_root_plan
        );
        let loaded_frame = state.render_frame(&Theme::dark(), 140, 32);
        let loaded_inspection = loaded_frame
            .lines
            .iter()
            .filter(|line| line.region == pluto_tui::render::Region::Live)
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(loaded_inspection.contains("3 tools"), "{loaded_inspection}");
        assert!(
            loaded_inspection.contains("plan: 1 of 2 steps complete"),
            "{loaded_inspection}"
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
            cached_input_tokens: Some(0),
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
            cached_input_tokens: Some(0),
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
            cached_input_tokens: Some(0),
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
        // Clearing `busy` immediately would make the UI look ready while the
        // engine is still tearing down, and its FSM silently drops a prompt
        // submitted in that window. Cancel enters an explicit `Cancelling`
        // state that stays busy (composer locked) until
        // `AgentEvent::PromptTurnCancelled` confirms the engine caught up.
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
    fn escape_targets_only_a_child_whose_selected_row_was_rendered() {
        fn state_with_child() -> (UiState, SubagentId) {
            let mut state = UiState::new(test_registry());
            state.start_session("root");
            state.screen_mut().set_input("root work");
            state.screen_mut().submit_input();
            let id = SubagentId::try_from(format!("sa_{:032x}", 7)).unwrap();
            state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolBatch {
                issuing_message_id: MessageId::from(2),
                calls: vec![pluto_engine::agent::ToolBatchCall {
                    id: "provider-call".to_string(),
                    name: "delegate".to_string(),
                }],
            })));
            let spawn_event = AgentEvent::Subagent {
                id: id.clone(),
                ordinal: 3,
                event: Box::new(SubagentEvent::Spawned {
                    snapshot: SubagentSnapshot {
                        id: id.clone(),
                        ordinal: 3,
                        agent: "review".to_string(),
                        title: "Review the patch".to_string(),
                        mode: SubagentMode::Spawn,
                        status: SubagentStatus::Working,
                    },
                    occurrence: ToolCallOccurrence {
                        parent_session_id: "root".to_string(),
                        issuing_message_id: MessageId::from(2),
                        call_id: ToolCallId::from("provider-call"),
                    },
                    model: "test/model".to_string(),
                    child_session_id: "child-session".to_string(),
                }),
            };
            state.reduce(UiEvent::App(PlutoEvent::Agent(spawn_event)));
            state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::TextChunk(
                "Root answer while this child is still running.".into(),
            ))));
            state.reduce(UiEvent::App(PlutoEvent::Agent(
                AgentEvent::ChildrenWaitStarted,
            )));
            state.reduce(UiEvent::Key(Key::Alt('j')));
            (state, id)
        }

        let (mut visible, id) = state_with_child();
        let frame = visible.render_frame(&Theme::dark(), 120, 24);
        let state_band = frame
            .lines
            .iter()
            .filter(|line| line.region == pluto_tui::render::Region::StateBand)
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(state_band.contains("Waiting for subagents"), "{state_band}");
        assert!(state_band.contains("Esc cancel"), "{state_band}");
        assert_eq!(
            visible.reduce(UiEvent::Key(Key::Esc)),
            vec![UiEffect::CancelSubagents { ids: vec![id] }]
        );
        assert_eq!(
            visible.screen().transcript().live(),
            &LiveContent::WaitingChildren
        );

        let (mut clipped, _) = state_with_child();
        let frame = clipped.preview_frame(&Theme::dark(), 120, 2);
        let state_band = frame
            .lines
            .iter()
            .filter(|line| line.region == pluto_tui::render::Region::StateBand)
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!state_band.contains("Esc cancel"), "{state_band}");
        assert!(clipped.reduce(UiEvent::Key(Key::Esc)).is_empty());

        let (mut finished, id) = state_with_child();
        finished.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Subagent {
            id: id.clone(),
            ordinal: 3,
            event: Box::new(SubagentEvent::State(SubagentSnapshot {
                id,
                ordinal: 3,
                agent: "review".to_string(),
                title: "Review the patch".to_string(),
                mode: SubagentMode::Spawn,
                status: SubagentStatus::Finished(SubagentTerminalStatus::Completed),
            })),
        })));
        finished.render_frame(&Theme::dark(), 120, 24);
        assert_eq!(
            finished.reduce(UiEvent::Key(Key::Esc)),
            vec![UiEffect::CancelAgent]
        );
        assert!(finished.screen().turn().is_busy());
        assert!(finished.screen().turn().is_cancelling());
    }

    #[test]
    fn root_completion_keeps_child_approvals_queued_and_cancel_targets_idle_child() {
        let mut state = UiState::new(test_registry());
        state.start_session("root");
        state.screen_mut().set_input("root work");
        state.screen_mut().submit_input();
        let first = SubagentId::try_from(format!("sa_{:032x}", 11)).unwrap();
        let second = SubagentId::try_from(format!("sa_{:032x}", 12)).unwrap();
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolBatch {
            issuing_message_id: MessageId::from(20),
            calls: vec![
                pluto_engine::agent::ToolBatchCall {
                    id: "delegate-first".to_string(),
                    name: "delegate".to_string(),
                },
                pluto_engine::agent::ToolBatchCall {
                    id: "delegate-second".to_string(),
                    name: "delegate".to_string(),
                },
            ],
        })));
        for (ordinal, id, call_id) in [
            (1, first.clone(), "delegate-first"),
            (2, second.clone(), "delegate-second"),
        ] {
            let spawned = AgentEvent::Subagent {
                id: id.clone(),
                ordinal,
                event: Box::new(SubagentEvent::Spawned {
                    snapshot: SubagentSnapshot {
                        id: id.clone(),
                        ordinal,
                        agent: "review".to_string(),
                        title: format!("Review child {ordinal}"),
                        mode: SubagentMode::Spawn,
                        status: SubagentStatus::Working,
                    },
                    occurrence: ToolCallOccurrence {
                        parent_session_id: "root".to_string(),
                        issuing_message_id: MessageId::from(20),
                        call_id: ToolCallId::from(call_id),
                    },
                    model: "test/model".to_string(),
                    child_session_id: format!("child-{ordinal}"),
                }),
            };
            state.reduce(UiEvent::App(PlutoEvent::Agent(spawned)));
        }

        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolBatch {
            issuing_message_id: MessageId::from(30),
            calls: vec![pluto_engine::agent::ToolBatchCall {
                id: "root-host-call".to_string(),
                name: "bash".to_string(),
            }],
        })));
        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::ApprovalRequested {
                issuing_message_id: MessageId::from(30),
                request_id: "root-approval".to_string(),
                calls: vec![ApprovalCall::new(
                    "root-host-call",
                    "bash",
                    "{}",
                    ApprovalReason::ExplicitHostRequest,
                )],
            },
        )));
        for (ordinal, id) in [(1, first.clone()), (2, second.clone())] {
            let issuing_message_id = MessageId::from(40 + i64::from(ordinal));
            state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Subagent {
                id: id.clone(),
                ordinal,
                event: Box::new(SubagentEvent::Inner(Box::new(AgentEvent::ToolBatch {
                    issuing_message_id,
                    calls: vec![pluto_engine::agent::ToolBatchCall {
                        id: format!("child-host-call-{ordinal}"),
                        name: "bash".to_string(),
                    }],
                }))),
            })));
            let child_approval = AgentEvent::Subagent {
                id: id.clone(),
                ordinal,
                event: Box::new(SubagentEvent::Inner(Box::new(
                    AgentEvent::ApprovalRequested {
                        issuing_message_id,
                        request_id: format!("child-approval-{ordinal}"),
                        calls: vec![ApprovalCall::new(
                            format!("child-host-call-{ordinal}"),
                            "bash",
                            "{}",
                            ApprovalReason::SandboxUnavailable,
                        )],
                    },
                ))),
            };
            state.reduce(UiEvent::App(PlutoEvent::Agent(child_approval.clone())));
            if ordinal == 1 {
                state.reduce(UiEvent::App(PlutoEvent::Agent(child_approval)));
            }
        }
        assert_eq!(
            state.screen().approval().unwrap().subagent_id(),
            None,
            "the root approval has priority while the root operation is active"
        );

        state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::PromptTurnComplete {
                response: String::new(),
            },
        )));
        assert!(!state.screen().turn().is_busy());
        let approval = state
            .screen()
            .approval()
            .expect("first child approval promoted");
        assert_eq!(approval.subagent_id(), Some(&first));
        assert_eq!(approval.request_id(), "child-approval-1");
        let effects = state.reduce(UiEvent::Key(Key::Enter));
        assert_eq!(
            effects,
            vec![UiEffect::ResolveSubagentApproval {
                id: first.clone(),
                request_id: ToolCallId::from("child-approval-1"),
                decisions: vec![(
                    ToolCallId::from("child-host-call-1"),
                    ApprovalDecision::AllowOnce,
                )],
            }]
        );
        let approval = state
            .screen()
            .approval()
            .expect("second child approval promoted");
        assert_eq!(approval.subagent_id(), Some(&second));
        assert_eq!(approval.request_id(), "child-approval-2");
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Esc)),
            vec![UiEffect::ResolveSubagentApproval {
                id: second,
                request_id: ToolCallId::from("child-approval-2"),
                decisions: vec![(
                    ToolCallId::from("child-host-call-2"),
                    ApprovalDecision::Deny,
                )],
            }]
        );

        state.reduce(UiEvent::Key(Key::Alt('j')));
        state.render_frame(&Theme::dark(), 120, 24);
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Esc)),
            vec![UiEffect::CancelSubagents { ids: vec![first] }],
            "a child remains cancellable after the root operation returns to idle"
        );
    }

    #[test]
    fn deferred_completion_notice_progress_is_visible_and_nonterminal() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("root work");
        state.screen_mut().submit_input();
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Progress(
            "1 detached completion notice is deferred to a later prompt".to_string(),
        ))));

        assert!(state.screen().turn().is_busy());
        assert!(state.screen().transcript().cemented().iter().any(|item| {
            matches!(&item.content, LiveContent::Notice(message) if message.contains("completion notice is deferred"))
        }));
    }

    #[test]
    fn cancelling_drops_a_submitted_prompt_and_locks_the_composer() {
        // Cancel, then submit immediately. The engine's FSM silently drops a
        // stray `Prompt` mid-cancel, so the submission must never be accepted:
        // the composer stays locked until the engine confirms it is ready.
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
                cached_input_tokens: Some(0),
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

    /// An overlay consumes input ahead of the composer and palette.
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
                issuing_message_id: pluto_engine::history::MessageId::from(1),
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
    fn subagents_command_opens_empty_picker_from_the_palette_while_idle_or_busy() {
        for busy in [false, true] {
            let mut state = UiState::new(test_registry());
            if busy {
                state.screen_mut().set_input("root turn is running");
                assert!(state.screen_mut().submit_input().is_some());
            }
            let command = if busy { "/subagents" } else { "/suba" };
            for character in command.chars() {
                state.reduce(UiEvent::Key(Key::Char(character)));
            }

            let effects = state.reduce(UiEvent::Key(Key::Enter));

            assert!(effects.is_empty(), "busy={busy}: no provider effect");
            let overlay = state.screen().overlay().expect("subagent picker overlay");
            assert!(overlay.subagent_picker_ref().is_some(), "busy={busy}");
            assert!(state.screen().composer().text().is_empty(), "busy={busy}");
            assert_eq!(state.screen().turn().is_busy(), busy, "busy={busy}");
            let rendered = visible_text(&state, 100).join("\n");
            assert!(
                rendered.contains("No subagent conversations yet."),
                "busy={busy}: empty picker message should render:\n{rendered}"
            );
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

    /// Headers are presentation-only. Eight selectable session entries and
    /// nine configure entries precede `/yolo`, so this fixed key sequence
    /// crosses the inserted headers and must dispatch the selected command,
    /// not the row above it.
    #[test]
    fn palette_root_selection_crosses_a_header_and_dispatches_the_selected_command() {
        let mut state = UiState::new(test_registry());
        state.screen_mut().set_input("/");
        for _ in 0..17 {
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
        assert_eq!(selected(&state), 3);
        assert!(matches!(
            state.screen().palette_candidates().get(selected(&state)),
            Some(CompletionItem::Command(id)) if id.as_str() == THEME_SELECT_COMMAND
        ));

        state.reduce(UiEvent::Key(Key::Down));
        assert_eq!(selected(&state), 4);
        assert!(matches!(
            state.screen().palette_candidates().get(selected(&state)),
            Some(CompletionItem::Command(id)) if id.as_str() == AGENT_SELECT_COMMAND
        ));

        state.reduce(UiEvent::Key(Key::Down));
        assert_eq!(selected(&state), 5);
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
        for _ in 0..4 {
            group_state.reduce(UiEvent::Key(Key::Down));
        }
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
    fn statusline_palette_can_persist_the_subagent_segment_preference() {
        let mut state = UiState::new(test_registry());
        for character in "/statusline".chars() {
            state.reduce(UiEvent::Key(Key::Char(character)));
        }
        state.reduce(UiEvent::Key(Key::Enter));
        for _ in 0..(StatusLine::ALL.len() - 1) {
            state.reduce(UiEvent::Key(Key::Down));
        }
        assert!(state.screen().statusline_visible(StatusLine::Subagents));

        assert!(state.reduce(UiEvent::Key(Key::Char(' '))).is_empty());
        assert!(!state.screen().statusline_visible(StatusLine::Subagents));
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::PersistPreferences]
        );
        assert!(!state.screen().statusline_visible(StatusLine::Subagents));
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
                "layout",
                "agent",
                "context",
                "input",
                "output",
                "model",
                "approval",
                "subagents",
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
                "layout",
                "context",
                "agent",
                "input",
                "output",
                "model",
                "approval",
                "subagents",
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

    /// The whole compiled frame as text, cemented rows included.
    ///
    /// `preview_frame` carries only the live regions; a settled tool row has
    /// already cemented by then, which is exactly where it has to be read.
    fn rendered_frame(state: &UiState, width: u16, height: u16) -> String {
        use crate::ui::frame::ScreenCompile;
        use pluto_tui::frame::FrameCompiler;
        use pluto_tui::geometry::Size;

        FrameCompiler::new(Theme::dark())
            .compile(state.screen(), Size::new(width, height))
            .lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.text())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Driven through the reducer because prompt privacy must hold on the live
    /// argument surface, and the completed successful acknowledgement must be
    /// absent from the ordinary transcript.
    #[test]
    fn a_successful_delegate_receipt_is_hidden_without_its_prompt() {
        let prompt = "Review the finalization retry cap in supervisor.rs and confirm the \
                      two-phase enum releases its slot on every arm.";
        let mut state = UiState::new(test_registry());
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolStarted {
            id: "d1".to_string(),
            name: "delegate".to_string(),
            args: serde_json::json!({
                "agent": "reviewer",
                "prompt": prompt,
                "mode": "spawn",
                "title": "supervisor review"
            })
            .to_string(),
        })));
        // In flight first: the title is available from arguments, but the
        // prompt is not a user-facing target.
        let in_flight = rendered_frame(&state, 120, 24);
        assert!(in_flight.contains("supervisor review"), "{in_flight}");
        assert!(!in_flight.contains("Review the"), "{in_flight}");
        assert!(!in_flight.contains("finalization retry cap"), "{in_flight}");

        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolResult {
            id: "d1".to_string(),
            name: "delegate".to_string(),
            output: serde_json::json!({
                "id": "sa_000102030405060708090a0b0c0d0e0f",
                "ordinal": 2,
                "outcome": serde_json::Value::Null
            })
            .to_string(),
            status: ToolStatus::Ok,
        })));

        let rendered = rendered_frame(&state, 120, 24);

        assert!(!rendered.contains("Delegated"), "{rendered}");
        assert!(!rendered.contains("#2 reviewer"), "{rendered}");
        assert!(!rendered.contains("supervisor review"), "{rendered}");
        assert!(!rendered.contains("finalization retry cap"), "{rendered}");
        assert!(!rendered.contains("two-phase enum"), "{rendered}");
        assert!(!rendered.contains("Review the"), "{rendered}");
        assert!(!rendered.contains("sa_00010203"), "{rendered}");
    }

    /// Spawn one child through the reducer, so a row that names it by id has
    /// real records to join against rather than a hand-built index.
    fn spawn_child(state: &mut UiState, ordinal: u16, agent: &str) -> SubagentId {
        let id = SubagentId::try_from(format!("sa_{:032x}", ordinal)).unwrap();
        let call_id = format!("delegate-{ordinal}");
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolBatch {
            issuing_message_id: MessageId::from(41),
            calls: vec![pluto_engine::agent::ToolBatchCall {
                id: call_id.clone(),
                name: "delegate".to_string(),
            }],
        })));
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Subagent {
            id: id.clone(),
            ordinal,
            event: Box::new(SubagentEvent::Spawned {
                snapshot: SubagentSnapshot {
                    id: id.clone(),
                    ordinal,
                    agent: agent.to_string(),
                    title: format!("child {ordinal}"),
                    mode: SubagentMode::Spawn,
                    status: SubagentStatus::Working,
                },
                occurrence: ToolCallOccurrence {
                    parent_session_id: "root".to_string(),
                    issuing_message_id: MessageId::from(41),
                    call_id: ToolCallId::from(call_id.as_str()),
                },
                model: "test/model".to_string(),
                child_session_id: format!("child-{ordinal}"),
            }),
        })));
        id
    }

    /// Settle one subagent call through the reducer and return the frame.
    fn settled_frame(state: &mut UiState, name: &str, args: &str, output: &str) -> String {
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolStarted {
            id: "c1".to_string(),
            name: name.to_string(),
            args: args.to_string(),
        })));
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolResult {
            id: "c1".to_string(),
            name: name.to_string(),
            output: output.to_string(),
            status: ToolStatus::Ok,
        })));
        rendered_frame(state, 120, 32)
    }

    /// Driven through the reducer, not `subagent::row`, because the row is the
    /// easy half: what has to hold is that `Screen` resolves the child the
    /// call names and hands the facts over *before* the transcript cements.
    /// Supplying the index to the renderer would assert the formatting and
    /// leave the resolution untested.
    #[test]
    fn a_send_row_names_the_child_the_reducer_spawned_rather_than_its_id() {
        let mut state = UiState::new(test_registry());
        state.start_session("root");
        let id = spawn_child(&mut state, 2, "reviewer");
        let args =
            serde_json::json!({"id": id.as_ref(), "text": "stop editing the parser"}).to_string();

        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolStarted {
            id: "s1".to_string(),
            name: "subagent_send".to_string(),
            args: args.clone(),
        })));
        // In flight first: the live row reaches its target through
        // `call_target`, which sees only the arguments. A send names its child
        // there, so this surface joins too — and it is the moment the reader
        // is actually watching.
        let in_flight = rendered_frame(&state, 120, 32);
        assert!(in_flight.contains("#2 reviewer"), "{in_flight}");
        // The shortened form, with its ellipsis, is the fallback's signature.
        // The child attachment row above prints the id in full and is not
        // what this asserts about.
        assert!(!in_flight.contains('…'), "{in_flight}");

        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolResult {
            id: "s1".to_string(),
            name: "subagent_send".to_string(),
            output: r#"{"route":"steered"}"#.to_string(),
            status: ToolStatus::Ok,
        })));

        let rendered = rendered_frame(&state, 120, 32);
        assert!(rendered.contains("#2 reviewer"), "{rendered}");
        assert!(!rendered.contains('…'), "{rendered}");
        assert!(!rendered.contains("stop editing"), "{rendered}");
    }

    /// The fallback has to stay reachable, because a child whose records this
    /// process never loaded is the case the shortened id exists for. A `#?`
    /// here would name nothing the reader could look up.
    #[test]
    fn a_send_row_to_an_unknown_child_keeps_the_shortened_id() {
        let mut state = UiState::new(test_registry());
        state.start_session("root");
        let unknown = SubagentId::try_from(format!("sa_{:032x}", 0xfeed)).unwrap();
        let rendered = settled_frame(
            &mut state,
            "subagent_send",
            &serde_json::json!({"id": unknown.as_ref(), "text": "t"}).to_string(),
            r#"{"route":"steered"}"#,
        );

        assert!(rendered.contains("sa_00000000…"), "{rendered}");
        assert!(!rendered.contains("#?"), "{rendered}");
    }

    /// A collected report joins every id it names, and a child the page
    /// reported but this session has no record of keeps the fallback — the two
    /// forms have to coexist on one row.
    #[test]
    fn a_collected_report_names_the_children_it_knows_and_shortens_the_rest() {
        let mut state = UiState::new(test_registry());
        state.start_session("root");
        let first = spawn_child(&mut state, 1, "reviewer");
        let stranger = SubagentId::try_from(format!("sa_{:032x}", 0xbeef)).unwrap();
        let output = serde_json::json!({
            "finished": [[first.as_ref(), {
                "status": "completed",
                "summary": "retry cap is correct",
                "changed_files": {"tracked": [], "shared": [],
                                  "untracked_writes_possible": false, "truncated": false},
                "verification": [], "unresolved": [],
                "truncation": {"summary": false, "verification": false, "unresolved": false}
            }]],
            "pending": [stranger.as_ref()],
            "failed": [],
            "timed_out": false
        })
        .to_string();

        let rendered = settled_frame(&mut state, "subagent_result", r#"{"mode":"all"}"#, &output);

        assert!(rendered.contains("#1 reviewer completed"), "{rendered}");
        assert!(rendered.contains("sa_00000000…"), "{rendered}");
    }

    /// Bootstrap restores the transcript *before* the child records, because a
    /// child attachment needs the root `delegate` call that
    /// `restore_identified_transcript` registers. So every subagent row in a
    /// resumed transcript cements with nothing to join, and the join has to be
    /// re-resolved afterwards.
    ///
    /// Driven through the two `UiState` entry points `runtime/event_loop.rs`
    /// calls, in that order, so the ordering under test is the real one. It is
    /// not a second process: that the database round-trips these records is
    /// the resume tests' boundary, not this one's.
    #[test]
    fn a_restored_send_row_is_rejoined_after_the_child_records_arrive() {
        let id = SubagentId::try_from(format!("sa_{:032x}", 9)).unwrap();
        let root_message_id = MessageId::from(700);
        let delegate_call = ToolCallId::from("delegate-call");
        let send_call = "send-call";
        let send_args = serde_json::json!({"id": id.as_ref(), "text": "stop editing"}).to_string();
        let identified = |message_id: i64, entry: HistoryEntry| IdentifiedHistoryEntry {
            id: MessageId::from(message_id),
            entry,
        };
        let entries = [
            identified(
                root_message_id.as_i64(),
                HistoryEntry::Message(Message {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_call_id: None,
                    tool_calls: vec![
                        ToolCall {
                            id: delegate_call.clone(),
                            name: "delegate".to_string(),
                            args: "{}".to_string().into(),
                        },
                        ToolCall {
                            id: ToolCallId::from(send_call),
                            name: "subagent_send".to_string(),
                            args: send_args.clone().into(),
                        },
                    ],
                    reasoning: None,
                    tool_status: None,
                }),
            ),
            identified(
                701,
                HistoryEntry::Message(Message {
                    role: Role::Tool,
                    content: r#"{"route":"steered"}"#.to_string(),
                    tool_call_id: Some(send_call.to_string()),
                    tool_calls: Vec::new(),
                    reasoning: None,
                    tool_status: Some(ToolOutcome::Ok),
                }),
            ),
        ];
        let record = SubagentRecord {
            id: id.clone(),
            parent_session_id: "root".to_string(),
            child_session_id: "child-9".to_string(),
            continuation_of: None,
            history_start_message_id: 0.into(),
            ordinal: 3,
            occurrence: ToolCallOccurrence {
                parent_session_id: "root".to_string(),
                issuing_message_id: root_message_id,
                call_id: delegate_call,
            },
            operation_id: None,
            agent: "reviewer".to_string(),
            model: "test/model".to_string(),
            mode: SubagentMode::Spawn,
            notice: pluto_engine::history::NoticeState::Pending {
                kind: pluto_engine::history::CompletionNoticeKind::Spawn,
                notice_id: pluto_engine::history::NoticeId::for_subagent(&id),
            },
            prompt: "inspect".to_string(),
            title: "Review the patch".to_string(),
            status: SubagentRecordStatus::Terminal(SubagentTerminalStatus::Completed),
            outcome: None,
            input_tokens: Some(30),
            output_tokens: Some(4),
            started_at: std::time::SystemTime::UNIX_EPOCH,
            ended_at: Some(std::time::SystemTime::UNIX_EPOCH),
            retired_at: None,
        };

        let mut state = UiState::new(test_registry());
        state.start_session("root");
        state.restore_identified_transcript(&entries, 20);
        // The row has cemented and there is nothing to join yet, which is the
        // state the ordering forces and the reason a second pass exists.
        let before = rendered_frame(&state, 120, 32);
        assert!(before.contains("sa_00000000…"), "{before}");
        assert!(!before.contains("#3 reviewer"), "{before}");

        state.restore_subagents([record]);

        let after = rendered_frame(&state, 120, 32);
        assert!(after.contains("#3 reviewer"), "{after}");
        assert!(!after.contains("sa_00000000…"), "{after}");
        assert!(!after.contains("stop editing"), "{after}");
    }

    /// Settle one subagent call, press `ctrl+o`, and return the frame.
    ///
    /// Driven through the reducer: with an empty body the collapsed row still
    /// reads correctly, but `is_expandable_tool` says no, the key does nothing,
    /// and a failure's reason exists in neither form. Only rendering after the
    /// key press catches that.
    ///
    /// Whether the key expands anything is deliberately not asserted here. A
    /// report inside the body budget is already whole in the collapsed row and
    /// `ctrl+o` is correctly a no-op; what must hold either way is that the
    /// reasons are on screen. `expandable` states which case is expected, so
    /// the two are not silently interchangeable.
    fn expand_subagent_row(name: &str, args: &str, output: &str, expandable: bool) -> String {
        let mut state = UiState::new(test_registry());
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolStarted {
            id: "s1".to_string(),
            name: name.to_string(),
            args: args.to_string(),
        })));
        state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolResult {
            id: "s1".to_string(),
            name: name.to_string(),
            output: output.to_string(),
            status: ToolStatus::Ok,
        })));
        let collapsed = state.screen().transcript().cemented().len();
        state.reduce(UiEvent::Key(Key::Ctrl('o')));
        let cemented = state.screen().transcript().cemented().len();
        assert_eq!(
            cemented > collapsed,
            expandable,
            "{name}: expected expandable={expandable}, ctrl+o cemented \
             {cemented} items against {collapsed}"
        );
        rendered_frame(&state, 120, 40)
    }

    #[test]
    fn ctrl_o_expands_a_collected_report_to_its_per_child_outcomes() {
        let output = serde_json::json!({
            "finished": [
                ["sa_000102030405060708090a0b0c0d0e0f", {
                    "status": "completed",
                    "summary": "retry cap is correct",
                    "changed_files": {
                        "tracked": ["supervisor.rs"], "shared": [],
                        "untracked_writes_possible": false, "truncated": false
                    },
                    "verification": [], "unresolved": [],
                    "truncation": {
                        "summary": false, "verification": false, "unresolved": false
                    }
                }]
            ],
            "pending": ["sa_0f0e0d0c0b0a09080706050403020100"],
            "failed": [["sa_0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a",
                        {"code": "HostGone", "message": "supervisor shut down"}]],
            "failed_rows": [{"ordinal": 5,
                             "failure": {"code": "InvalidRow", "message": "id not canonical"}}],
            "timed_out": true
        })
        .to_string();
        // Four report lines over a three-line budget, so this one does expand.
        let rendered = expand_subagent_row("subagent_result", r#"{"mode":"all"}"#, &output, true);

        // The collapsed row counts the unreadable slot; omitting it would make
        // a page of nothing else read `0 of 0 outcomes`.
        assert!(rendered.contains("1 of 4 outcomes"), "{rendered}");
        assert!(
            rendered.contains("1 pending, 1 failed, 1 unreadable, timed out"),
            "{rendered}"
        );
        // And the expansion carries every reason, each of which the collapsed
        // row can only count.
        assert!(rendered.contains("retry cap is correct"), "{rendered}");
        assert!(
            rendered.contains("HostGone: supervisor shut down"),
            "{rendered}"
        );
        assert!(
            rendered.contains("#5 InvalidRow: id not canonical"),
            "{rendered}"
        );
    }

    #[test]
    fn ctrl_o_expands_a_partial_cancellation_to_the_reason_it_failed() {
        let rendered = expand_subagent_row(
            "subagent_cancel",
            &serde_json::json!({
                "ids": [
                    "sa_000102030405060708090a0b0c0d0e0f",
                    "sa_0f0e0d0c0b0a09080706050403020100"
                ]
            })
            .to_string(),
            &serde_json::json!({
                "cancelled": [["sa_000102030405060708090a0b0c0d0e0f", "already_finished"]],
                "failed": [["sa_0f0e0d0c0b0a09080706050403020100",
                            {"code": "CleanupIncomplete", "message": "mutations still running"}]]
            })
            .to_string(),
            // Two ids, two report lines, inside the budget: already whole in
            // the collapsed row, so `ctrl+o` has nothing to hold back.
            false,
        );

        assert!(rendered.contains("1 of 2 failed"), "{rendered}");
        assert!(
            rendered.contains("CleanupIncomplete: mutations still running"),
            "{rendered}"
        );
        // `already_finished` is not `cancelled`, and one count cannot say so.
        assert!(rendered.contains("already finished"), "{rendered}");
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
        // The reducer contract guarantees no empty submission.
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

    fn bg_summary(id: &str, active: bool) -> pluto_engine::tools::BackgroundJobSummary {
        pluto_engine::tools::BackgroundJobSummary {
            task_id: id.to_string(),
            status: if active {
                pluto_engine::tools::BackgroundTaskStatus::Running
            } else {
                pluto_engine::tools::BackgroundTaskStatus::Exited
            },
            owner: "root".to_string(),
            command_preview: format!("sleep {id}"),
            started_at: Instant::now(),
            ended_at: None,
            exit_code: None,
            signal: None,
            is_active: active,
        }
    }

    fn bg_detail(
        summary: pluto_engine::tools::BackgroundJobSummary,
    ) -> pluto_engine::tools::BackgroundJobDetail {
        pluto_engine::tools::BackgroundJobDetail {
            summary,
            command: "sleep 30".to_string(),
            command_truncated: false,
            lines: Vec::new(),
            has_more_lines: false,
            detail: None,
        }
    }

    fn bg_snapshot(
        jobs: Vec<pluto_engine::tools::BackgroundJobSummary>,
        detail: Option<pluto_engine::tools::BackgroundJobDetail>,
    ) -> pluto_engine::tools::BackgroundUiSnapshot {
        pluto_engine::tools::BackgroundUiSnapshot { jobs, detail }
    }

    fn session_bg_state() -> UiState {
        let mut state = UiState::new(test_registry());
        state.start_session("session-a");
        assert_eq!(state.screen().session_id(), "session-a");
        state
    }

    fn bg_command(snapshot: pluto_engine::tools::BackgroundUiSnapshot, open: bool) -> UiEvent {
        UiEvent::App(PlutoEvent::Command(UiCommand::BackgroundJobsSnapshot {
            session_id: "session-a".to_string(),
            snapshot,
            open,
        }))
    }

    fn bg_overlay(state: &UiState) -> Option<&crate::ui::background_jobs::BackgroundJobsState> {
        state
            .screen()
            .modals()
            .overlay()
            .and_then(crate::ui::overlay::OverlayState::background_jobs_ref)
    }

    #[test]
    fn background_slash_and_palette_open_snapshot_preserves_later_composer_text() {
        use crate::ui::background_jobs::BackgroundJobsMode;

        let mut state = session_bg_state();
        state.screen_mut().set_input("/bg");
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::OpenBackgroundJobs]
        );
        assert_eq!(state.screen().composer().text(), "");

        state.screen_mut().set_input("draft");
        assert_eq!(
            state.reduce(bg_command(
                bg_snapshot(
                    vec![bg_summary("bg_a", true), bg_summary("bg_b", true)],
                    None
                ),
                true,
            )),
            Vec::<UiEffect>::new()
        );
        assert_eq!(state.screen().composer().text(), "draft");
        assert_eq!(state.screen().background_active_count(), 2);
        let overlay = bg_overlay(&state).expect("background overlay open");
        assert_eq!(overlay.mode, BackgroundJobsMode::List);

        let mut palette_state = session_bg_state();
        palette_state.screen_mut().set_input("/b");
        assert_eq!(
            palette_state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::OpenBackgroundJobs]
        );
    }

    #[test]
    fn background_list_and_detail_keys_route_effects_and_never_leak_to_composer() {
        use crate::ui::background_jobs::BackgroundJobsMode;

        let mut state = session_bg_state();
        state.screen_mut().set_input("draft");
        state.reduce(bg_command(
            bg_snapshot(
                vec![bg_summary("bg_a", true), bg_summary("bg_b", true)],
                None,
            ),
            true,
        ));

        assert_eq!(state.reduce(UiEvent::Key(Key::Down)), Vec::new());
        assert_eq!(
            bg_overlay(&state).unwrap().selected_task_id.as_deref(),
            Some("bg_b")
        );
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Enter)),
            vec![UiEffect::RefreshBackgroundJobs {
                detail_task_id: Some("bg_b".to_string()),
            }]
        );
        assert_eq!(bg_overlay(&state).unwrap().mode, BackgroundJobsMode::Detail);
        assert!(state.screen().background_detail_active());
        assert!(state.tick_needs_draw());

        state.reduce(bg_command(
            bg_snapshot(
                vec![bg_summary("bg_a", true), bg_summary("bg_b", true)],
                Some(bg_detail(bg_summary("bg_b", true))),
            ),
            false,
        ));
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Char('x'))),
            vec![UiEffect::StopBackgroundJob {
                task_id: "bg_b".to_string(),
                force: false,
                detail_task_id: Some("bg_b".to_string()),
            }]
        );
        assert_eq!(
            state.reduce(UiEvent::Key(Key::Char('X'))),
            vec![UiEffect::StopBackgroundJob {
                task_id: "bg_b".to_string(),
                force: true,
                detail_task_id: Some("bg_b".to_string()),
            }]
        );
        assert_eq!(state.screen().composer().text(), "draft");

        assert_eq!(
            state.reduce(UiEvent::Key(Key::Left)),
            vec![UiEffect::RefreshBackgroundJobs {
                detail_task_id: None
            }]
        );
        assert_eq!(bg_overlay(&state).unwrap().mode, BackgroundJobsMode::List);
        assert!(state.screen().modals().overlay().is_some());
        assert!(!state.screen().background_detail_active());
        assert!(!state.tick_needs_draw());

        for close_key in [Key::Esc, Key::Enter, Key::Char(' ')] {
            state.reduce(bg_command(
                bg_snapshot(
                    vec![bg_summary("bg_a", true), bg_summary("bg_b", true)],
                    None,
                ),
                true,
            ));
            assert!(matches!(
                state.reduce(UiEvent::Key(Key::Enter)).as_slice(),
                [UiEffect::RefreshBackgroundJobs {
                    detail_task_id: Some(_)
                }]
            ));
            assert_eq!(state.reduce(UiEvent::Key(close_key)), Vec::new());
            assert!(state.screen().modals().overlay().is_none());
            assert!(!state.tick_needs_draw());
        }

        assert_eq!(state.reduce(UiEvent::Key(Key::Char('x'))), Vec::new());
        assert_eq!(state.screen().composer().text(), "draftx");
    }

    #[test]
    fn background_snapshots_ignore_stale_sessions_and_never_reopen_closed_overlay() {
        let mut state = session_bg_state();
        state.reduce(bg_command(
            bg_snapshot(
                vec![bg_summary("bg_a", true), bg_summary("bg_b", true)],
                None,
            ),
            true,
        ));

        let wrong_session = UiEvent::App(PlutoEvent::Command(UiCommand::BackgroundJobsSnapshot {
            session_id: "session-old".to_string(),
            snapshot: bg_snapshot(vec![bg_summary("bg_c", true)], None),
            open: false,
        }));
        assert_eq!(state.reduce(wrong_session), Vec::new());
        assert_eq!(state.screen().background_active_count(), 2);
        assert_eq!(bg_overlay(&state).unwrap().jobs.len(), 2);

        assert_eq!(state.reduce(UiEvent::Key(Key::Esc)), Vec::new());
        assert!(state.screen().modals().overlay().is_none());
        state.reduce(bg_command(
            bg_snapshot(vec![bg_summary("bg_c", true)], None),
            false,
        ));
        assert_eq!(state.screen().background_active_count(), 1);
        assert!(
            state.screen().modals().overlay().is_none(),
            "late poll must not reopen"
        );

        let wrong_open = UiEvent::App(PlutoEvent::Command(UiCommand::BackgroundJobsSnapshot {
            session_id: "session-old".to_string(),
            snapshot: bg_snapshot(Vec::new(), None),
            open: true,
        }));
        assert_eq!(state.reduce(wrong_open), Vec::new());
        assert!(state.screen().modals().overlay().is_none());
        assert_eq!(state.screen().background_active_count(), 1);
    }

    #[test]
    fn background_tick_refresh_is_throttled_and_tracks_detail_target() {
        let mut state = session_bg_state();
        assert_eq!(state.background_tick_refresh_effects(), Vec::new());

        state.reduce(bg_command(
            bg_snapshot(vec![bg_summary("bg_a", true)], None),
            true,
        ));
        assert_eq!(
            state.background_tick_refresh_effects(),
            vec![UiEffect::RefreshBackgroundJobs {
                detail_task_id: None
            }]
        );
        assert_eq!(state.background_tick_refresh_effects(), Vec::new());

        state.last_background_refresh = Some(Instant::now() - Duration::from_millis(251));
        assert_eq!(
            state.background_tick_refresh_effects(),
            vec![UiEffect::RefreshBackgroundJobs {
                detail_task_id: None
            }]
        );

        state.reduce(UiEvent::Key(Key::Enter));
        state.last_background_refresh = Some(Instant::now() - Duration::from_millis(251));
        assert_eq!(
            state.background_tick_refresh_effects(),
            vec![UiEffect::RefreshBackgroundJobs {
                detail_task_id: Some("bg_a".to_string()),
            }]
        );

        state.reduce(UiEvent::Key(Key::Esc));
        assert_eq!(state.background_tick_refresh_effects(), Vec::new());
    }

    #[test]
    fn background_reorder_keeps_selection_and_eviction_returns_to_list() {
        use crate::ui::background_jobs::BackgroundJobsMode;

        let mut state = session_bg_state();
        state.reduce(bg_command(
            bg_snapshot(
                vec![
                    bg_summary("bg_a", true),
                    bg_summary("bg_b", true),
                    bg_summary("bg_c", true),
                ],
                None,
            ),
            true,
        ));
        state.reduce(UiEvent::Key(Key::Down));
        state.reduce(bg_command(
            bg_snapshot(
                vec![
                    bg_summary("bg_c", true),
                    bg_summary("bg_b", true),
                    bg_summary("bg_a", true),
                ],
                None,
            ),
            false,
        ));
        assert_eq!(
            bg_overlay(&state).unwrap().selected_task_id.as_deref(),
            Some("bg_b")
        );

        state.reduce(UiEvent::Key(Key::Enter));
        assert!(state.tick_needs_draw());
        state.reduce(bg_command(
            bg_snapshot(
                vec![bg_summary("bg_a", true), bg_summary("bg_c", true)],
                None,
            ),
            false,
        ));
        let overlay = bg_overlay(&state).expect("overlay stays open in list mode");
        assert_eq!(overlay.mode, BackgroundJobsMode::List);
        assert_eq!(overlay.detail_task_id, None);
        assert!(overlay.notice.is_some());
        assert!(!state.tick_needs_draw());
    }

    #[test]
    fn background_overlay_stays_beneath_approval_and_survives_its_close() {
        let mut state = session_bg_state();
        state.reduce(bg_command(
            bg_snapshot(vec![bg_summary("bg_a", true)], None),
            true,
        ));
        state.screen_mut().modals_mut().set_approval(
            crate::ui::modal::approval::ApprovalState::new(
                ApprovalSource::Root {
                    issuing_message_id: MessageId::from(1),
                },
                "req-1".to_string(),
                Vec::new(),
            ),
        );
        assert!(matches!(
            state.screen().modals().top(),
            Some(Modal::Approval(_))
        ));
        assert!(bg_overlay(&state).is_some());

        state.screen_mut().modals_mut().close_approval();
        assert!(bg_overlay(&state).is_some());
        assert!(matches!(
            state.screen().modals().top(),
            Some(Modal::Overlay(OverlayState::BackgroundJobs(_)))
        ));
    }

    #[test]
    fn background_refresh_effects_follow_progress_and_background_bash_results() {
        let refresh = UiEffect::RefreshBackgroundJobs {
            detail_task_id: None,
        };
        let mut state = session_bg_state();
        assert_eq!(
            state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Progress(
                "Background command bg_1 exit code 0 (exited)".to_string(),
            )))),
            vec![refresh.clone()]
        );
        assert_eq!(
            state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::Progress(
                "Context summarized: 2 earlier entries replaced".to_string(),
            )))),
            Vec::<UiEffect>::new()
        );
        assert_eq!(
            state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolResult {
                id: "call-1".to_string(),
                name: "bash".to_string(),
                output: r#"{"task_id":"bg_1","mode":"background"}"#.to_string(),
                status: ToolStatus::Ok,
            }))),
            vec![refresh]
        );
        for (name, output, status) in [
            ("bash", "{\"exit_code\":0}", ToolStatus::Ok),
            ("bash", "{\"mode\":\"background\"}", ToolStatus::Err),
            ("read", "{\"mode\":\"background\"}", ToolStatus::Ok),
        ] {
            assert_eq!(
                state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::ToolResult {
                    id: "call-2".to_string(),
                    name: name.to_string(),
                    output: output.to_string(),
                    status,
                }))),
                Vec::<UiEffect>::new()
            );
        }
    }
}
