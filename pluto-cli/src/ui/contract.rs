//! UI framework contracts: the event boundary, application effects, and the
//! `Reducer` shape (UI_FRAMEWORK_PLAN.md, Phase 1).
//!
//! The controller owns the boundary. It translates raw terminal/engine events
//! and `control::UiCommand` bridge messages into `UiEvent`, feeds the `Reducer`,
//! then executes the `UiEffect`s the reducer returns. The UI model never names
//! a terminal or engine type directly.

use std::time::Duration;

use pluto_engine::agent::AgentEvent;

use crate::ui::model::UiLayout;

/// A UI-directed command from the bridge (the driver / mock engine).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiCommand {
    /// Submit a prompt. `dispatch` records whether the driver already sent the
    /// prompt to the agent runner (mock engines pre-submit, then forward the
    /// command) or whether the UI's effect executor owns submission. The
    /// executor always acts through the `AgentRunner`, never a store.
    Prompt {
        text: String,
        dispatch: PromptDispatch,
    },
    Cancel,
    Quit,
}

/// Whether the bridge already dispatched a `Prompt` to the agent runner and
/// recorded it. The provenance is explicit and typed (not a controller
/// boolean) so the effect executor can avoid double-submitting when the driver
/// pre-submits — the runner persists an accepted prompt exactly once, whether
/// the actor loop records it or the driver records it via the runner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptDispatch {
    /// The UI owns calling `runner.prompt` (direct user submit). The runner's
    /// actor loop accepts the prompt and records it as the turn begins.
    SubmitToRunner,
    /// The driver already called `runner.prompt` and recorded the prompt; the
    /// effect executor must not submit again. (The mock drivers replace the
    /// actor loop, so the executor still completes the record step through
    /// `AgentRunner::record_prompt`.)
    AlreadySubmitted,
}

/// Everything the outer world can hand the UI. Terminal events, engine events,
/// and timer ticks are normalised into this trusted boundary type.
#[derive(Debug, Clone, PartialEq)]
pub enum UiEvent {
    /// A raw terminal key press.
    Key(Key),
    /// Text pasted by the terminal (already plain). No producer constructs it
    /// yet: the event pump does not subscribe to crossterm's paste bracketing.
    #[allow(dead_code)] // TODO(framework): crossterm Paste-event pump wiring
    Paste(String),
    /// The terminal was resized.
    Resize { width: u16, height: u16 },
    /// The 80 ms progress timer fired.
    Tick,
    /// An event produced by the agent.
    Agent(AgentEvent),
    /// A bridge `run::UiCommand` forwarded from the driver.
    Command(UiCommand),
}

/// A minimal, UI-owned key representation so the rest of the framework never
/// touches `crossterm::event::KeyEvent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Backspace,
    Enter,
    Esc,
    Tab,
    BackTab,
    Up,
    Down,
    ShiftUp,
    ShiftDown,
    Left,
    Right,
    Ctrl(char),
    Alt(char),
    Noop,
}

/// A side effect the UI wants the controller (or application) to perform.
/// These are strictly separate from UI dictionary mutations; the reducer
/// returns them, the controller executes them.
#[derive(Debug, Clone, PartialEq)]
pub enum UiEffect {
    /// Submit the composer text as a user prompt. The executor hands it to the
    /// agent runner — never to a store — and `PromptDispatch` decides which of
    /// submission/record the runner is responsible for.
    SubmitPrompt(String),
    CancelAgent,
    ResolveApproval {
        request_id: String,
        decision: pluto_engine::agent::ApprovalDecision,
    },
    /// Apply a bundled theme slug; the application layer resolves it.
    SetTheme {
        slug: String,
    },
    SetLayout(UiLayout),
    /// Request a live model switch. The engine announces acceptance or
    /// rejection asynchronously; the reducer commits the accepted model and
    /// emits `PersistPreferences` only after that acknowledgement.
    RequestModelSwitch {
        id: String,
        reasoning_effort: Option<pluto_engine::config::ReasoningEffort>,
        persist: bool,
    },
    /// Request a live agent switch. Like the model switch, the reducer commits
    /// nothing until the engine acknowledges — and the engine may answer
    /// "queued" rather than "accepted" when a turn is in flight.
    RequestAgentSwitch {
        name: String,
        persist: bool,
    },
    /// `/clear`: the reducer has already dropped the visible transcript from
    /// the model, keeping only the durable session header (the session's id,
    /// model, and tip stay anchored). The executor re-renders the whole screen
    /// from the cleared model through the purge path — the only mechanism that
    /// removes rows already written to terminal scrollback.
    ClearTranscript,
    PersistPreferences,
    Quit,
}

/// Output of `reduce`: the effects the controller must perform. The default
/// empty vector means "mutated state only, nothing to do externally".
pub type Effects = Vec<UiEffect>;

/// The core reducer contract. UI state is mutated solely through this. A
/// concrete `Reducer` implementor returns the effects the controller performs.
/// Generalised to a trait only because a second real screen now exercises it
/// (`RootScreen`); state mutations live in the implementor, not here.
pub trait Reducer {
    type Event;
    type Effect;

    /// Apply `Self::Event` to `self` and return the side effects produced.
    fn reduce(&mut self, event: Self::Event) -> Vec<Self::Effect>;
}

/// A rate-limit small: how long to debounce a timer-driven intent.
pub const TICK_INTERVAL: Duration = Duration::from_millis(80);
