//! Test-only helpers for the renderer tests. Everything here is
//! `#[cfg(test)]`, so it never ships.

use proptest::prelude::*;
use pluto_engine::agent::{AgentEvent, ToolStatus};

use crate::ui::model::Screen;

/// Whitespace + wide-char-copy normalization. Rows are space-padded and
/// wrapping inserts whitespace; keep wide chars' content so duplicates are not
/// masked.
pub fn norm(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// A random mutation applied to the screen by the repaint sweep.
#[derive(Debug, Clone)]
pub enum Step {
    Push(char),
    Pop,
    Submit,
    Text(String),
    Reason(String),
    ToolOk,
    ToolErr,
    PromptTurnComplete,
    Usage(u32, u32),
    Error(String),
    Tick,
    /// Expand the most recent truncated tool output.
    Expand,
    /// Move the slash-command palette selection (no-op when closed).
    PaletteUp,
    PaletteDown,
}

pub fn step_strategy() -> impl Strategy<Value = Step> {
    // `/` is in the pushable set so `Push('/')` opens the palette naturally and
    // the live-region invariants cover it — no dedicated palette-open step is
    // needed. The wide characters are what catch width accounting that uses
    // `chars().count()` instead of display width.
    let characters = prop_oneof![
        Just('界'),
        Just('a'),
        Just('汉'),
        Just(' '),
        Just('x'),
        Just('/')
    ];
    prop_oneof![
        characters.prop_map(Step::Push).boxed(),
        Just(Step::Pop).boxed(),
        Just(Step::Submit).boxed(),
        proptest::string::string_regex("[a-z ]{0,12}")
            .expect("literal regex")
            .prop_map(Step::Text)
            .boxed(),
        proptest::string::string_regex("[a-z ]{0,12}")
            .expect("literal regex")
            .prop_map(Step::Reason)
            .boxed(),
        Just(Step::ToolOk).boxed(),
        Just(Step::ToolErr).boxed(),
        Just(Step::PromptTurnComplete).boxed(),
        (0u32..500, 0u32..500)
            .prop_map(|(input, output)| Step::Usage(input, output))
            .boxed(),
        Just(Step::Error("boom".to_string())).boxed(),
        Just(Step::Tick).boxed(),
        Just(Step::Expand).boxed(),
        Just(Step::PaletteUp).boxed(),
        Just(Step::PaletteDown).boxed(),
    ]
}

pub fn apply(screen: &mut Screen, step: &Step) {
    match step {
        Step::Push(character) => screen.push_char(*character),
        Step::Pop => screen.pop_char(),
        Step::Submit => {
            screen.submit_input();
        }
        Step::Text(text) => screen.on_event(AgentEvent::TextChunk(text.clone())),
        Step::Reason(text) => screen.on_event(AgentEvent::ReasoningChunk(text.clone())),
        Step::ToolOk => {
            screen.on_event(AgentEvent::ToolStarted {
                id: "t".into(),
                name: "bash".into(),
                args: "ls".into(),
            });
            screen.on_event(AgentEvent::ToolResult {
                id: "t".into(),
                name: "bash".into(),
                output: "file1\nfile2".into(),
                status: ToolStatus::Ok,
            });
        }
        Step::ToolErr => {
            screen.on_event(AgentEvent::ToolStarted {
                id: "t".into(),
                name: "bash".into(),
                args: "ls".into(),
            });
            screen.on_event(AgentEvent::ToolResult {
                id: "t".into(),
                name: "bash".into(),
                output: "boom".into(),
                status: ToolStatus::Err,
            });
        }
        Step::PromptTurnComplete => screen.on_event(AgentEvent::PromptTurnComplete),
        Step::Usage(input_tokens, output_tokens) => screen.on_event(AgentEvent::StreamUsage {
            input_tokens: *input_tokens,
            output_tokens: *output_tokens,
        }),
        Step::Error(message) => screen.on_event(AgentEvent::Error(message.clone())),
        Step::Tick => screen.tick(),
        Step::Expand => {
            screen.expand_latest();
        }
        Step::PaletteUp => screen.palette_up(),
        Step::PaletteDown => screen.palette_down(),
    }
}
