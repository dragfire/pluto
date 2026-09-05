//! Test-only conveniences on [`Screen`]: the bare forms of registry-injected
//! methods (built on [`test_registry`]) and direct private-field accessors for
//! test setup. Production code and profilers use the `_with_registry` twins.

use crate::ui::command::{CompletionItem, test_registry};
use crate::ui::transcript::Transcript;

use super::{ModelSwitchIntent, PromptBlock, Screen};

pub(crate) trait ScreenTestExt {
    fn set_output_tokens(&mut self, tokens: u64);
    fn set_context_tokens(&mut self, tokens: u64);
    /// Mutable access to the transcript, for setup that would otherwise have
    /// to drive a whole turn to reach the state under test.
    fn transcript_mut(&mut self) -> &mut Transcript;
    fn pending_model_switch(&self) -> Option<&ModelSwitchIntent>;

    fn push_char(&mut self, c: char);
    fn pop_char(&mut self);
    /// Replace the whole input buffer and reconcile the palette state.
    fn set_input(&mut self, input: impl Into<String>);
    fn set_prompt_block(&mut self, block: Option<PromptBlock>);
    fn history_entries(&self) -> &[String];
    fn history_position(&self) -> Option<usize>;
    /// The currently matching entries at the active group path, or `[]` when
    /// the palette is dismissed or nothing matches.
    fn palette_candidates(&self) -> Vec<CompletionItem>;
    /// Move the palette selection up (wrap-around). No-op when closed.
    fn palette_up(&mut self);
    /// Move the palette selection down (wrap-around). No-op when closed.
    fn palette_down(&mut self);
    fn palette_enter(&mut self) -> bool;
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
        self.push_char_with_registry(c, &registry);
    }

    fn pop_char(&mut self) {
        let registry = test_registry();
        self.pop_char_with_registry(&registry);
    }

    fn set_input(&mut self, input: impl Into<String>) {
        let registry = test_registry();
        self.set_input_with_registry(input, &registry);
    }

    fn set_prompt_block(&mut self, block: Option<PromptBlock>) {
        self.composer.set_block(block);
    }

    fn history_entries(&self) -> &[String] {
        self.composer.history_entries()
    }

    fn history_position(&self) -> Option<usize> {
        self.composer.history_position()
    }

    fn palette_candidates(&self) -> Vec<CompletionItem> {
        let registry = test_registry();
        self.palette_candidates_with_registry(&registry)
    }

    fn palette_up(&mut self) {
        let registry = test_registry();
        self.palette_up_with_registry(&registry);
    }

    fn palette_down(&mut self) {
        let registry = test_registry();
        self.palette_down_with_registry(&registry);
    }

    fn palette_enter(&mut self) -> bool {
        let registry = test_registry();
        self.palette_enter_with_registry(&registry)
    }
}
