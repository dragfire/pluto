//! Test-only conveniences on [`Screen`]: registry-injected composer fixtures
//! and direct private-field accessors for test setup. Production code passes
//! the same registry and turn facts to `Composer` directly.

use crate::ui::command::availability::AvailabilityFacts;
use crate::ui::command::{CommandRegistry, CompletionItem, test_registry};
use crate::ui::contract::UiEffect;
use crate::ui::transcript::Transcript;
use pluto_engine::history::{HistoryEntry, Message as StoredMessage};

use super::Screen;
use super::composer::PromptBlock;
use super::selection::ModelSwitchIntent;

pub(crate) trait ScreenTestExt {
    fn set_output_tokens(&mut self, tokens: u64);
    fn set_context_tokens(&mut self, tokens: u64);
    /// Mutable access to the transcript, for setup that would otherwise have
    /// to drive a whole turn to reach the state under test.
    fn transcript_mut(&mut self) -> &mut Transcript;
    fn pending_model_switch(&self) -> Option<&ModelSwitchIntent>;

    fn push_char(&mut self, c: char);
    fn pop_char(&mut self);
    fn push_char_with_registry(&mut self, c: char, registry: &CommandRegistry);
    fn pop_char_with_registry(&mut self, registry: &CommandRegistry);
    /// Replace the whole input buffer and reconcile the palette state.
    fn set_input(&mut self, input: impl Into<String>);
    fn set_input_with_registry(&mut self, input: impl Into<String>, registry: &CommandRegistry);
    fn set_prompt_block(&mut self, block: Option<PromptBlock>);
    fn set_agent_catalog(&mut self, agents: Vec<crate::ui::agent_picker::AgentChoice>);
    fn set_provider_catalog(&mut self, providers: Vec<crate::ui::provider_setup::ProviderOption>);
    fn move_approval(&mut self, delta: isize);
    fn select_approval(&mut self, index: usize) -> bool;
    fn statusline_toggle(&mut self);
    fn cycle_agent(&mut self) -> Option<UiEffect>;
    fn prompt_block(&self) -> Option<PromptBlock>;
    fn restore(&mut self, messages: &[StoredMessage], limit: usize);
    fn cement_task_list_on_exit(&mut self);
    fn cancel(&mut self);
    fn on_usage(&mut self, input_tokens: u64, output_tokens: u64);
    fn request_model_switch(
        &mut self,
        id: String,
        reasoning_effort: Option<pluto_engine::config::ReasoningEffort>,
        persist: bool,
    ) -> Option<UiEffect>;
    fn statusline_visible(&self, status: crate::ui::screen::statusline::StatusLine) -> bool;
    fn clear_input_and_dismiss(&mut self);
    /// Read modal state directly in tests without restoring a production
    /// forwarding method on [`Screen`].
    fn overlay(&self) -> Option<&crate::ui::overlay::OverlayState>;
    fn model_picker(&self) -> Option<&crate::ui::model_picker::ModelPickerState>;
    fn provider_setup(&self) -> Option<&crate::ui::provider_setup::ProviderSetupState>;
    fn session_picker(&self) -> Option<&crate::ui::session_picker::SessionPickerState>;
    fn permissions_picker(&self) -> Option<&crate::ui::permissions_picker::PermissionsPickerState>;
    fn plan_handoff(&self) -> Option<&crate::ui::plan::PlanHandoffState>;
    fn approval(&self) -> Option<&crate::ui::modal::approval::ApprovalState>;
    fn pending_approval(&self) -> Option<&str>;
    fn history_entries(&self) -> &[String];
    fn history_position(&self) -> Option<usize>;
    /// The currently matching entries at the active group path, or `[]` when
    /// the palette is dismissed or nothing matches.
    fn palette_candidates(&self) -> Vec<CompletionItem>;
    fn palette_candidates_with_registry(&self, registry: &CommandRegistry) -> Vec<CompletionItem>;
    /// Move the palette selection up (wrap-around). No-op when closed.
    fn palette_up(&mut self);
    /// Move the palette selection down (wrap-around). No-op when closed.
    fn palette_down(&mut self);
    fn palette_up_with_registry(&mut self, registry: &CommandRegistry);
    fn palette_down_with_registry(&mut self, registry: &CommandRegistry);
    fn palette_enter(&mut self) -> bool;
    fn palette_left_with_registry(&mut self, registry: &CommandRegistry) -> bool;
    fn history_previous_with_registry(&mut self, registry: &CommandRegistry);
    fn history_next_with_registry(&mut self, registry: &CommandRegistry);
}

impl ScreenTestExt for Screen {
    fn set_output_tokens(&mut self, tokens: u64) {
        self.tokens.set_output_tokens(tokens);
    }

    fn set_context_tokens(&mut self, tokens: u64) {
        self.tokens.set_context_tokens(tokens);
    }

    fn transcript_mut(&mut self) -> &mut Transcript {
        &mut self.transcript
    }

    fn pending_model_switch(&self) -> Option<&ModelSwitchIntent> {
        self.selection.pending_model_switch()
    }

    fn push_char(&mut self, c: char) {
        let registry = test_registry();
        ScreenTestExt::push_char_with_registry(self, c, &registry);
    }

    fn pop_char(&mut self) {
        let registry = test_registry();
        ScreenTestExt::pop_char_with_registry(self, &registry);
    }

    fn push_char_with_registry(&mut self, c: char, registry: &CommandRegistry) {
        let facts = AvailabilityFacts::new(self.turn().is_busy(), self.turn().is_cancelling());
        self.composer_mut()
            .push_char_with_registry(c, registry, facts);
    }

    fn pop_char_with_registry(&mut self, registry: &CommandRegistry) {
        let facts = AvailabilityFacts::new(self.turn().is_busy(), self.turn().is_cancelling());
        self.composer_mut().pop_char_with_registry(registry, facts);
    }

    fn set_input(&mut self, input: impl Into<String>) {
        let registry = test_registry();
        ScreenTestExt::set_input_with_registry(self, input, &registry);
    }

    fn set_input_with_registry(&mut self, input: impl Into<String>, registry: &CommandRegistry) {
        let facts = AvailabilityFacts::new(self.turn().is_busy(), self.turn().is_cancelling());
        self.composer_mut()
            .set_input_with_registry(input, registry, facts);
    }

    fn set_prompt_block(&mut self, block: Option<PromptBlock>) {
        self.composer.set_block(block);
    }

    fn set_agent_catalog(&mut self, agents: Vec<crate::ui::agent_picker::AgentChoice>) {
        self.selection_mut().set_agent_catalog(agents);
    }

    fn set_provider_catalog(&mut self, providers: Vec<crate::ui::provider_setup::ProviderOption>) {
        self.selection_mut().set_provider_catalog(providers);
    }

    fn move_approval(&mut self, delta: isize) {
        if let Some(approval) = self.modals_mut().approval_mut() {
            approval.move_selection(delta);
        }
    }

    fn select_approval(&mut self, index: usize) -> bool {
        self.modals_mut()
            .approval_mut()
            .is_some_and(|approval| approval.select_row(index))
    }

    fn statusline_toggle(&mut self) {
        let selected = self
            .composer()
            .palette()
            .map_or(0, |palette| palette.selected);
        self.statusline_state_mut().toggle_at(selected);
    }

    fn cycle_agent(&mut self) -> Option<UiEffect> {
        let name = self.selection().next_agent()?;
        self.prepare_overlay_effect(UiEffect::RequestAgentSwitch {
            name,
            persist: true,
        })
    }

    fn prompt_block(&self) -> Option<PromptBlock> {
        self.composer().block()
    }

    fn restore(&mut self, messages: &[StoredMessage], limit: usize) {
        let entries = messages
            .iter()
            .cloned()
            .map(HistoryEntry::Message)
            .collect::<Vec<_>>();
        self.restore_entries(&entries, limit);
    }

    fn cement_task_list_on_exit(&mut self) {
        self.cement_task_list();
    }

    fn cancel(&mut self) {
        self.on_prompt_turn_cancelled();
    }

    fn on_usage(&mut self, input_tokens: u64, output_tokens: u64) {
        self.tokens_mut().record_usage(input_tokens, output_tokens);
    }

    fn request_model_switch(
        &mut self,
        id: String,
        reasoning_effort: Option<pluto_engine::config::ReasoningEffort>,
        persist: bool,
    ) -> Option<UiEffect> {
        self.prepare_overlay_effect(UiEffect::RequestModelSwitch {
            id,
            reasoning_effort,
            persist,
        })
    }

    fn statusline_visible(&self, status: crate::ui::screen::statusline::StatusLine) -> bool {
        self.statusline_state()
            .is_visible(status, self.auto_approve)
    }

    fn clear_input_and_dismiss(&mut self) {
        self.composer_mut().clear_input_and_dismiss();
    }

    fn overlay(&self) -> Option<&crate::ui::overlay::OverlayState> {
        self.modals().overlay()
    }

    fn model_picker(&self) -> Option<&crate::ui::model_picker::ModelPickerState> {
        self.modals()
            .overlay()
            .and_then(crate::ui::overlay::OverlayState::model_picker_ref)
    }

    fn provider_setup(&self) -> Option<&crate::ui::provider_setup::ProviderSetupState> {
        self.modals()
            .overlay()
            .and_then(crate::ui::overlay::OverlayState::provider_setup_ref)
    }

    fn session_picker(&self) -> Option<&crate::ui::session_picker::SessionPickerState> {
        self.modals()
            .overlay()
            .and_then(crate::ui::overlay::OverlayState::session_picker_ref)
    }

    fn permissions_picker(&self) -> Option<&crate::ui::permissions_picker::PermissionsPickerState> {
        self.modals()
            .overlay()
            .and_then(crate::ui::overlay::OverlayState::permissions_picker_ref)
    }

    fn plan_handoff(&self) -> Option<&crate::ui::plan::PlanHandoffState> {
        self.modals()
            .overlay()
            .and_then(crate::ui::overlay::OverlayState::plan_handoff_ref)
    }

    fn approval(&self) -> Option<&crate::ui::modal::approval::ApprovalState> {
        self.modals().approval()
    }

    fn pending_approval(&self) -> Option<&str> {
        self.approval()
            .map(crate::ui::modal::approval::ApprovalState::request_id)
    }

    fn history_entries(&self) -> &[String] {
        self.composer.history_entries()
    }

    fn history_position(&self) -> Option<usize> {
        self.composer.history_position()
    }

    fn palette_candidates(&self) -> Vec<CompletionItem> {
        let registry = test_registry();
        ScreenTestExt::palette_candidates_with_registry(self, &registry)
    }

    fn palette_candidates_with_registry(&self, registry: &CommandRegistry) -> Vec<CompletionItem> {
        self.composer().palette_candidates(registry)
    }

    fn palette_up(&mut self) {
        let registry = test_registry();
        ScreenTestExt::palette_up_with_registry(self, &registry);
    }

    fn palette_down(&mut self) {
        let registry = test_registry();
        ScreenTestExt::palette_down_with_registry(self, &registry);
    }

    fn palette_enter(&mut self) -> bool {
        let registry = test_registry();
        self.palette_enter_with_registry(&registry)
    }

    fn palette_up_with_registry(&mut self, registry: &CommandRegistry) {
        self.composer_mut().palette_step(registry, -1);
    }

    fn palette_down_with_registry(&mut self, registry: &CommandRegistry) {
        self.composer_mut().palette_step(registry, 1);
    }

    fn palette_left_with_registry(&mut self, registry: &CommandRegistry) -> bool {
        let facts = AvailabilityFacts::new(self.turn().is_busy(), self.turn().is_cancelling());
        self.composer_mut().palette_left(registry, facts)
    }

    fn history_previous_with_registry(&mut self, registry: &CommandRegistry) {
        if let Some(entry) = self.composer_mut().history_up() {
            let facts = AvailabilityFacts::new(self.turn().is_busy(), self.turn().is_cancelling());
            self.composer_mut()
                .set_input_with_registry(entry, registry, facts);
        }
    }

    fn history_next_with_registry(&mut self, registry: &CommandRegistry) {
        if let Some(entry) = self.composer_mut().history_down() {
            let facts = AvailabilityFacts::new(self.turn().is_busy(), self.turn().is_cancelling());
            self.composer_mut()
                .set_input_with_registry(entry, registry, facts);
        }
    }
}
