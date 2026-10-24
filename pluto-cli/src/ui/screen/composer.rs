//! `Composer` — the input buffer, its readline-style recall history, the
//! steers typed mid-turn, and the prompt block that gates submission.

use crate::ui::command::availability::{self, AvailabilityFacts};
use crate::ui::command::{
    ArgumentSchema, CommandAvailability, CommandDescriptor, CommandId, CommandParseError,
    CommandPath, CommandRegistry, CompletionItem,
};
use pluto_engine::agent::{
    MAX_PENDING_STEER_BYTES, MAX_PENDING_STEERS, SteerId, SteerRejection, SteerRequest,
};

mod palette;

pub(crate) use palette::Palette;
pub use palette::PaletteState;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PaletteEnter {
    Opened,
    Command(CommandId),
}

/// What a session is missing before it can answer anything.
///
/// Two states rather than one flag because they have different remedies, and
/// the message that names the wrong one is worse than no message: a user with
/// a working provider and no selected model does not need to add a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptBlock {
    /// Nothing is registered: no provider, or none that could be built.
    NoProvider,
    /// Providers are registered and the active selection names none of them.
    NoModel,
}

impl PromptBlock {
    /// What the transcript says when a prompt is refused in this state.
    pub(crate) fn refusal(self) -> &'static str {
        match self {
            Self::NoProvider => ONBOARDING_PROMPT_REFUSED,
            Self::NoModel => MODEL_PROMPT_REFUSED,
        }
    }
}

/// Shown when a prompt is submitted while unconfigured. It says the message
/// was not sent: the composer keeps the text, and a prompt that merely
/// produced nothing reads as a dropped keystroke.
pub(crate) const ONBOARDING_PROMPT_REFUSED: &str =
    "Not sent — no model provider is configured yet. Run /provider add to set one up.";

/// Shown when a prompt is submitted in that state.
pub(crate) const MODEL_PROMPT_REFUSED: &str =
    "Not sent — no model is selected. Run /model to pick one.";

pub(crate) const MAX_PROMPT_HISTORY: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingSteer {
    pub(crate) id: SteerId,
    pub(crate) text: String,
}

/// Session-scoped recall of submitted prompts, readline-style: Up walks
/// toward older entries, Down walks back toward the live draft.
///
/// Owned by the composer rather than in a component because it is
/// single-model state with a lifecycle tied to the two submission funnels
/// (`submit_input` / `submit_steer`). Never persisted; a fresh run starts
/// with empty recall.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct PromptHistory {
    /// Oldest → newest. Each entry is a finished submission, deduplicated
    /// against the immediately previous one (bash's `ignoredups`).
    entries: Vec<String>,
    /// `Some(index)` while the user is browsing recalled entries; `None` means
    /// the composer is live and `draft` holds nothing.
    position: Option<usize>,
    /// The composer contents saved when browsing began, restored once Down
    /// walks past the newest entry.
    draft: String,
}

impl PromptHistory {
    /// End an in-progress browse without changing the remembered entries.
    ///
    /// Clearing or handing the composer to another UI flow must not leave a
    /// cursor pointing into the old input session: the next Up should start at
    /// the newest entry, and Down must not resurrect the discarded draft.
    fn reset_browsing(&mut self) {
        self.position = None;
        self.draft.clear();
    }

    /// Remember a finished submission. Whitespace-only text and a repeat of
    /// the immediately previous entry are skipped; a submission always ends
    /// browsing, so any saved draft is discarded.
    fn record(&mut self, text: &str) {
        self.reset_browsing();
        if text.trim().is_empty() {
            return;
        }
        if self.entries.last().is_some_and(|last| last == text) {
            return;
        }
        self.entries.push(text.to_string());
        if self.entries.len() > MAX_PROMPT_HISTORY {
            self.entries.remove(0);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Composer {
    input: String,
    palette: Palette,
    steers: Vec<PendingSteer>,
    steer_notice: Option<String>,
    restored_steer_prefix_bytes: usize,
    block: Option<PromptBlock>,
    history: PromptHistory,
    exit_confirmation_deadline: Option<std::time::Instant>,
}

impl Composer {
    pub(crate) fn new() -> Self {
        Self {
            input: String::new(),
            palette: Palette::new(),
            steers: Vec::new(),
            steer_notice: None,
            restored_steer_prefix_bytes: 0,
            block: None,
            history: PromptHistory::default(),
            exit_confirmation_deadline: None,
        }
    }

    // --- exit confirmation ---

    pub(crate) fn arm_exit_confirmation(&mut self, deadline: std::time::Instant) {
        self.exit_confirmation_deadline = Some(deadline);
    }

    pub(crate) fn exit_confirmation_active(&self, now: std::time::Instant) -> bool {
        self.exit_confirmation_deadline
            .is_some_and(|deadline| now < deadline)
    }

    pub(crate) fn exit_confirmation_visible(&self) -> bool {
        self.exit_confirmation_deadline.is_some()
    }

    pub(crate) fn clear_exit_confirmation(&mut self) -> bool {
        self.exit_confirmation_deadline.take().is_some()
    }

    pub(crate) fn expire_exit_confirmation(&mut self, now: std::time::Instant) -> bool {
        if self
            .exit_confirmation_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            return self.clear_exit_confirmation();
        }
        false
    }

    // --- input buffer ---

    pub(crate) fn text(&self) -> &str {
        &self.input
    }

    fn set_input(&mut self, text: impl Into<String>) {
        self.input = text.into();
    }

    pub(crate) fn set_input_with_registry(
        &mut self,
        text: impl Into<String>,
        registry: &CommandRegistry,
        facts: AvailabilityFacts,
    ) {
        self.set_input(text);
        self.refresh_palette(registry, facts);
    }

    // Screen coordinates raw clearing with modal and palette transitions.
    // Other callers must use the operation that also reconciles the palette.
    pub(super) fn clear(&mut self) {
        self.input.clear();
    }

    fn push_char(&mut self, c: char) {
        self.input.push(c);
    }

    fn pop_char(&mut self) {
        self.input.pop();
    }

    pub(crate) fn push_char_with_registry(
        &mut self,
        c: char,
        registry: &CommandRegistry,
        facts: AvailabilityFacts,
    ) {
        self.push_char(c);
        self.refresh_palette(registry, facts);
    }

    pub(crate) fn pop_char_with_registry(
        &mut self,
        registry: &CommandRegistry,
        facts: AvailabilityFacts,
    ) {
        self.pop_char();
        self.refresh_palette(registry, facts);
    }

    fn take(&mut self) -> String {
        std::mem::take(&mut self.input)
    }

    // --- recall history ---

    pub(crate) fn reset_browsing(&mut self) {
        self.history.reset_browsing();
    }

    /// Read-only views for tests; the walk itself goes through `history_up` /
    /// `history_down` so the draft and position invariants stay enforced.
    #[cfg(test)]
    pub(crate) fn history_entries(&self) -> &[String] {
        &self.history.entries
    }

    #[cfg(test)]
    pub(crate) fn history_position(&self) -> Option<usize> {
        self.history.position
    }

    /// Up at the composer: recall the previous submitted prompt, or `None`
    /// when there is nothing to recall. The first press saves the live draft;
    /// repeated presses walk toward the oldest entry, clamped so the walk
    /// never falls off the top. The caller installs the returned entry, which
    /// keeps the "palette open iff input starts with `/`" invariant even when
    /// a recalled entry is a slash command.
    pub(crate) fn history_up(&mut self) -> Option<String> {
        if self.history.entries.is_empty() {
            return None;
        }
        match self.history.position {
            None => {
                self.history.draft = self.input.clone();
                self.history.position = Some(self.history.entries.len() - 1);
            }
            Some(position) => {
                self.history.position = Some(position.saturating_sub(1));
            }
        }
        let position = self.history.position?;
        let Some(entry) = self.history.entries.get(position).cloned() else {
            self.history.reset_browsing();
            return None;
        };
        Some(entry)
    }

    /// Down from a recalled entry: walk toward the newest. Past the newest,
    /// the saved draft is restored and browsing ends; on a live composer
    /// (nothing was recalled) this is `None`, so multi-row cursor movement is
    /// unaffected.
    pub(crate) fn history_down(&mut self) -> Option<String> {
        let position = self.history.position?;
        let next = position.saturating_add(1);
        if next >= self.history.entries.len() {
            let draft = std::mem::take(&mut self.history.draft);
            self.history.position = None;
            Some(draft)
        } else {
            self.history.position = Some(next);
            Some(self.history.entries[next].clone())
        }
    }

    // --- submission ---

    /// Empty the composer for a submitted prompt: nothing to submit on an
    /// empty buffer, and only a prompt that actually left the composer is
    /// worth recalling.
    pub(crate) fn take_submitted(&mut self) -> Option<String> {
        if self.input.is_empty() {
            return None;
        }
        let input = self.take();
        self.history.record(&input);
        self.restored_steer_prefix_bytes = 0;
        self.steer_notice = None;
        Some(input)
    }

    // --- slash palette ---

    pub(crate) fn clear_input_and_dismiss(&mut self) {
        self.reset_browsing();
        self.clear();
        self.palette.close();
        self.palette.clear_error();
    }

    pub(crate) fn close_palette(&mut self) {
        self.palette.close();
    }

    pub(crate) fn palette(&self) -> Option<PaletteState> {
        self.palette.state().cloned()
    }

    pub(crate) fn palette_visible(&self) -> bool {
        self.palette.is_visible()
    }

    pub(crate) fn statusline_editor(&self) -> bool {
        self.palette.is_statusline_editor()
    }

    pub(crate) fn palette_selected_mut(&mut self) -> Option<&mut usize> {
        self.palette
            .state_mut()
            .map(|palette| &mut palette.selected)
    }

    pub(crate) fn open_statusline_palette(&mut self) {
        self.reset_browsing();
        self.set_input("/statusline ");
        self.palette.open(PaletteState {
            path: CommandPath::root(),
            selected: 0,
            selected_key: None,
            argument_command: None,
            dismissed: false,
            statusline_editor: true,
        });
    }

    pub(crate) fn palette_candidates(&self, registry: &CommandRegistry) -> Vec<CompletionItem> {
        self.palette.candidates(registry, self.text())
    }

    pub(crate) fn palette_prefix(&self) -> &str {
        self.palette.prefix(self.text())
    }

    pub(crate) fn palette_root_no_match(&self, registry: &CommandRegistry) -> bool {
        self.palette.root_no_match(registry, self.text())
    }

    pub(crate) fn palette_selected_item(
        &self,
        registry: &CommandRegistry,
    ) -> Option<CompletionItem> {
        self.palette.selected_item(registry, self.text())
    }

    pub(crate) fn palette_step(&mut self, registry: &CommandRegistry, delta: isize) {
        let input = &self.input;
        self.palette.step(registry, input, delta);
    }

    pub(crate) fn dismiss_palette(&mut self) {
        self.palette.dismiss();
    }

    pub(crate) fn set_command_error(&mut self, error: CommandParseError) {
        self.palette.set_error(error);
    }

    pub(crate) fn command_error(&self) -> Option<&CommandParseError> {
        self.palette.error()
    }

    pub(crate) fn clear_command_error(&mut self) {
        self.palette.clear_error();
    }

    pub(crate) fn palette_item_availability(
        &self,
        registry: &CommandRegistry,
        item: &CompletionItem,
        facts: AvailabilityFacts,
    ) -> CommandAvailability {
        match item {
            CompletionItem::Command(command) => registry
                .command(command)
                .map_or(CommandAvailability::Available, |descriptor| {
                    self.command_availability(descriptor, facts)
                }),
            CompletionItem::ArgumentValue { command, .. } => registry
                .command(command)
                .map_or(CommandAvailability::Available, |descriptor| {
                    self.command_availability(descriptor, facts)
                }),
            CompletionItem::Group(_) => CommandAvailability::Available,
        }
    }

    fn command_availability(
        &self,
        command: &CommandDescriptor,
        facts: AvailabilityFacts,
    ) -> CommandAvailability {
        availability::classify(command.id().as_str(), facts)
    }

    pub(crate) fn enter_palette(&mut self, registry: &CommandRegistry) -> Option<PaletteEnter> {
        let item = self.palette_selected_item(registry)?;
        match item {
            CompletionItem::Group(group) => {
                let descriptor = registry.group(&group)?;
                self.reset_browsing();
                self.set_input(format!("{} ", descriptor.path().display()));
                self.palette.open(PaletteState {
                    path: descriptor.path().clone(),
                    selected: 0,
                    selected_key: None,
                    argument_command: None,
                    dismissed: false,
                    statusline_editor: false,
                });
                Some(PaletteEnter::Opened)
            }
            CompletionItem::Command(command) => Some(PaletteEnter::Command(command)),
            CompletionItem::ArgumentValue { .. } => None,
        }
    }

    /// Open the argument list for an ordinary enum command after the screen
    /// has had the opportunity to activate commands with dedicated pickers.
    /// Picker ownership belongs to `Screen`; this method only owns the generic
    /// palette transition for commands that have no cross-owner behavior.
    pub(crate) fn open_argument_palette(
        &mut self,
        registry: &CommandRegistry,
        command: CommandId,
    ) -> bool {
        let Some(descriptor) = registry.command(&command) else {
            return false;
        };
        if !matches!(
            descriptor.schema(),
            ArgumentSchema::Enum(_) | ArgumentSchema::OptionalEnum(_)
        ) {
            return false;
        }
        self.reset_browsing();
        self.set_input(format!("{} ", descriptor.path().display()));
        self.palette.open(PaletteState {
            path: descriptor.path().clone(),
            selected: 0,
            selected_key: None,
            argument_command: Some(command),
            dismissed: false,
            statusline_editor: false,
        });
        true
    }

    pub(crate) fn palette_left(
        &mut self,
        registry: &CommandRegistry,
        facts: AvailabilityFacts,
    ) -> bool {
        let input = {
            let Some(palette) = self.palette.state_mut() else {
                return false;
            };
            if palette.path.is_root() {
                return false;
            }
            let old = palette.path.clone();
            let Some(parent) = old.parent() else {
                return false;
            };
            palette.path = parent;
            palette.argument_command = None;
            palette.selected = 0;
            palette.selected_key = None;
            palette.dismissed = false;
            if palette.path.is_root() {
                "/".to_string()
            } else {
                format!("{} ", palette.path.display())
            }
        };
        self.reset_browsing();
        self.set_input(input);
        self.refresh_palette(registry, facts);
        true
    }

    /// Reconcile the palette after every input mutation. Candidate selection
    /// is preserved by stable row identity when possible, then clamped to the
    /// first available entry under the current turn policy.
    pub(crate) fn refresh_palette(&mut self, registry: &CommandRegistry, facts: AvailabilityFacts) {
        self.palette.clear_error();
        if !self.text().starts_with('/') {
            self.palette.close();
            return;
        }
        let words = self.text()[1..].split_whitespace().collect::<Vec<_>>();
        let trailing_space = self.text().chars().last().is_some_and(char::is_whitespace);
        let mut desired_path = CommandPath::root();
        let mut argument_command = None;
        for length in (1..=words.len()).rev() {
            if let Some(command) = registry.commands().iter().find(|command| {
                command.path().starts_with(&words[..length])
                    && command.path().segment_count() == length
            }) {
                if matches!(
                    command.schema(),
                    ArgumentSchema::Enum(_) | ArgumentSchema::OptionalEnum(_)
                ) && (trailing_space || words.len() > length)
                {
                    desired_path = command.path().clone();
                    argument_command = Some(command.id().clone());
                }
                break;
            }
            if let Some(group) = registry.groups().iter().find(|group| {
                group.path().starts_with(&words[..length]) && group.path().segment_count() == length
            }) {
                if trailing_space {
                    desired_path = group.path().clone();
                }
                break;
            }
        }
        let old_selected = self
            .palette
            .state()
            .and_then(|palette| palette.selected_key.clone());
        let should_open = self.palette.state().is_none();
        if should_open {
            self.palette.open(PaletteState {
                path: desired_path.clone(),
                selected: 0,
                selected_key: None,
                argument_command: argument_command.clone(),
                dismissed: false,
                statusline_editor: false,
            });
        } else if let Some(palette) = self.palette.state_mut()
            && palette.path != desired_path
        {
            palette.path = desired_path;
            palette.argument_command = argument_command.clone();
            palette.selected = 0;
            palette.selected_key = None;
        }
        if let Some(palette) = self.palette.state_mut() {
            palette.argument_command = argument_command;
            palette.dismissed = false;
        }
        let candidates = self.palette_candidates(registry);
        let selected = old_selected
            .and_then(|key| candidates.iter().position(|candidate| candidate == &key))
            .unwrap_or_else(|| self.palette_initial_selection(registry, &candidates, facts));
        let selected_key = candidates.get(selected).cloned();
        if let Some(palette) = self.palette.state_mut() {
            palette.selected = selected;
            palette.selected_key = selected_key;
        }
    }

    fn palette_initial_selection(
        &self,
        registry: &CommandRegistry,
        candidates: &[CompletionItem],
        facts: AvailabilityFacts,
    ) -> usize {
        if candidates.is_empty() {
            return 0;
        }
        let preferred = self
            .palette
            .state()
            .filter(|palette| palette.argument_command.is_none())
            .and_then(|palette| registry.palette_best_match(&palette.path, self.palette_prefix()))
            .and_then(|best| candidates.iter().position(|candidate| candidate == &best))
            .unwrap_or(0);
        if matches!(
            self.palette_item_availability(registry, &candidates[preferred], facts),
            CommandAvailability::Available
        ) {
            return preferred;
        }
        candidates
            .iter()
            .position(|candidate| {
                matches!(
                    self.palette_item_availability(registry, candidate, facts),
                    CommandAvailability::Available
                )
            })
            .unwrap_or(preferred)
    }

    /// Empty the composer for a steer typed mid-turn, honoring the pending
    /// count and byte limits — a refusal lands in `steer_notice`, not in the
    /// transcript, because the turn is still running. Only accepted steers
    /// are recalled: every refusal path returns before the history write.
    pub(crate) fn accept_steer(&mut self) -> Option<SteerRequest> {
        if self.input.is_empty() {
            return None;
        }
        if self.steers.len() >= MAX_PENDING_STEERS {
            self.steer_notice = Some(format!("At most {MAX_PENDING_STEERS} pending steers"));
            return None;
        }
        let pending_bytes = self
            .steers
            .iter()
            .map(|steer| steer.text.len())
            .sum::<usize>();
        if pending_bytes.saturating_add(self.input.len()) > MAX_PENDING_STEER_BYTES {
            self.steer_notice = Some("Pending steers exceed the 32 KiB limit".to_string());
            return None;
        }
        let text = self.take();
        self.history.record(&text);
        self.restored_steer_prefix_bytes = 0;
        let id = SteerId::from(uuid::Uuid::new_v4().to_string());
        self.steers.push(PendingSteer {
            id: id.clone(),
            text: text.clone(),
        });
        self.steer_notice = None;
        Some(SteerRequest::new(id, text))
    }

    // --- pending steers ---

    pub(crate) fn steers(&self) -> impl Iterator<Item = &PendingSteer> {
        self.steers.iter()
    }

    pub(crate) fn steer_notice(&self) -> Option<&str> {
        self.steer_notice.as_deref()
    }

    /// Remove the applied steer and hand its text back for the echo the
    /// caller cements.
    pub(crate) fn settle_steer(&mut self, id: &SteerId) -> Option<String> {
        let index = self.steers.iter().position(|steer| &steer.id == id)?;
        let steer = self.steers.remove(index);
        self.steer_notice = None;
        Some(steer.text)
    }

    /// A rejected steer is restored to the composer rather than dropped: the
    /// user typed it mid-turn and must be able to resubmit it. The insertion
    /// lands after whatever earlier restored steers left at the front, so
    /// rejects replay in their original order.
    pub(crate) fn reject_steer(&mut self, id: &SteerId, reason: SteerRejection) {
        let Some(index) = self.steers.iter().position(|steer| &steer.id == id) else {
            return;
        };
        let steer = self.steers.remove(index);
        let insertion = if self.restored_steer_prefix_bytes == 0 {
            if self.input.is_empty() {
                steer.text
            } else {
                format!("{}\n\n", steer.text)
            }
        } else if self.restored_steer_prefix_bytes == self.input.len() {
            format!("\n\n{}", steer.text)
        } else {
            format!("{}\n\n", steer.text)
        };
        let offset = self.restored_steer_prefix_bytes.min(self.input.len());
        self.input.insert_str(offset, &insertion);
        self.restored_steer_prefix_bytes = offset + insertion.len();
        self.steer_notice = Some(steer_rejection_message(reason).to_string());
    }

    // --- prompt block ---

    pub(crate) fn block(&self) -> Option<PromptBlock> {
        self.block
    }

    pub(crate) fn set_block(&mut self, block: Option<PromptBlock>) {
        self.block = block;
    }
}

fn steer_rejection_message(reason: SteerRejection) -> &'static str {
    match reason {
        SteerRejection::NoActivePromptTurn => {
            "The prompt turn ended before this steer was accepted"
        }
        SteerRejection::OperationMismatch => {
            "The prompt operation ended before this steer was accepted"
        }
        SteerRejection::DuplicateId => "This steer was already submitted",
        SteerRejection::QueueLimit => "The pending steer limit was reached",
        SteerRejection::ByteLimit => "The pending steer byte limit was reached",
        SteerRejection::PromptTurnCancelled => "Pending steer restored after cancellation",
        SteerRejection::PromptTurnTerminated => {
            "Pending steer restored because the prompt turn ended"
        }
        SteerRejection::PersistenceFailed => "Pending steer restored after a history write failed",
    }
}
