//! Turn phase and deterministic activity clocks.

use std::time::Duration;

use crate::ui::contract::TICK_INTERVAL;

/// The composer's availability. A plain `bool` would let "accepting a
/// submission while a cancel is outstanding" compile silently; this makes the
/// three real states explicit so transitions can match them exhaustively.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusyState {
    /// No turn in progress; the composer accepts a submission.
    Idle,
    /// A turn is running; the composer is locked.
    Busy,
    /// Escape was pressed and the engine has been asked to stop, but it has
    /// not yet confirmed (`AgentEvent::PromptTurnCancelled`). The old task may
    /// still emit events, so the composer remains locked.
    Cancelling,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TurnOutcome {
    Idle,
    Done,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TurnState {
    tick: usize,
    /// Turn-relative tick at which the current reasoning window opened. It is
    /// separate from `tick` because a provider may connect and run tools for a
    /// long time before emitting the first reasoning chunk.
    reasoning_started_tick: Option<usize>,
    busy: BusyState,
    outcome: TurnOutcome,
    /// Turn-relative tick of the latest provider chunk or model-request start.
    /// A request restart after child waiting refreshes this clock; tools and
    /// child lifecycle events do not, so a quiet model wait remains visible.
    model_updated_tick: Option<usize>,
}

impl TurnState {
    pub(crate) fn new() -> Self {
        Self {
            tick: 0,
            reasoning_started_tick: None,
            busy: BusyState::Idle,
            outcome: TurnOutcome::Idle,
            model_updated_tick: None,
        }
    }

    pub(crate) fn set_tick(&mut self, tick: usize) {
        self.tick = tick;
    }

    pub(crate) fn tick(&self) -> usize {
        self.tick
    }

    pub(crate) fn advance(&mut self) {
        if !matches!(self.busy, BusyState::Idle) {
            self.tick = self.tick.wrapping_add(1);
        }
    }

    pub(crate) fn busy(&self) -> BusyState {
        self.busy
    }

    pub(crate) fn outcome(&self) -> TurnOutcome {
        self.outcome
    }

    #[cfg(test)]
    pub(crate) fn set_busy(&mut self, busy: BusyState) {
        self.busy = busy;
    }

    pub(crate) fn is_busy(&self) -> bool {
        !matches!(self.busy, BusyState::Idle)
    }

    pub(crate) fn is_cancelling(&self) -> bool {
        matches!(self.busy, BusyState::Cancelling)
    }

    pub(crate) fn mark_busy(&mut self) {
        if !self.is_cancelling() {
            self.busy = BusyState::Busy;
        }
    }

    pub(crate) fn begin_turn(&mut self) {
        self.outcome = TurnOutcome::Idle;
        self.tick = 0;
        self.reasoning_started_tick = None;
        self.model_updated_tick = None;
        self.busy = BusyState::Busy;
    }

    pub(crate) fn finish_turn(&mut self, outcome: TurnOutcome) {
        self.outcome = outcome;
        self.reasoning_started_tick = None;
        self.model_updated_tick = None;
        self.busy = BusyState::Idle;
    }

    pub(crate) fn begin_cancelling(&mut self) {
        self.busy = BusyState::Cancelling;
    }

    pub(crate) fn reasoning_started(&self) -> Option<usize> {
        self.reasoning_started_tick
    }

    pub(crate) fn set_reasoning_started(&mut self) {
        self.reasoning_started_tick = Some(self.tick);
    }

    pub(crate) fn clear_reasoning_started(&mut self) {
        self.reasoning_started_tick = None;
    }

    pub(crate) fn note_model_update(&mut self) {
        self.model_updated_tick = Some(self.tick);
    }

    pub(crate) fn begin_model_request(&mut self) {
        self.model_updated_tick = Some(self.tick);
    }

    pub(crate) fn model_update_age(&self) -> Option<Duration> {
        self.model_updated_tick
            .map(|updated| Self::elapsed_for_tick(self.tick.saturating_sub(updated)))
    }

    pub(crate) fn elapsed(&self) -> Duration {
        Self::elapsed_for_tick(self.tick)
    }

    pub(crate) fn reasoning_elapsed(&self) -> Duration {
        let start = self.reasoning_started_tick.unwrap_or(self.tick);
        Self::elapsed_for_tick(self.tick.saturating_sub(start))
    }

    pub(crate) fn elapsed_for_tick(tick: usize) -> Duration {
        TICK_INTERVAL.saturating_mul(u32::try_from(tick).unwrap_or(u32::MAX))
    }
}

use super::Screen;

impl Screen {
    pub fn tick(&mut self) {
        self.turn.advance();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{BusyState, TurnOutcome, TurnState};
    use crate::ui::contract::TICK_INTERVAL;

    #[test]
    fn idle_ticks_do_not_age_a_turn() {
        let mut turn = TurnState::new();
        turn.set_tick(7);

        turn.advance();

        assert_eq!(turn.tick(), 7);
        assert_eq!(turn.elapsed(), TICK_INTERVAL.saturating_mul(7));
    }

    #[test]
    fn active_ticks_wrap_without_panicking() {
        let mut turn = TurnState::new();
        turn.set_busy(BusyState::Busy);
        turn.set_tick(usize::MAX);

        turn.advance();

        assert_eq!(turn.tick(), 0);
    }

    #[test]
    fn reasoning_and_model_clocks_measure_different_events() {
        let mut turn = TurnState::new();
        turn.begin_turn();
        turn.advance();
        turn.set_reasoning_started();
        turn.advance();
        turn.note_model_update();
        turn.advance();

        assert_eq!(turn.reasoning_elapsed(), TICK_INTERVAL.saturating_mul(2));
        assert_eq!(turn.model_update_age(), Some(TICK_INTERVAL));

        turn.clear_reasoning_started();
        assert_eq!(turn.reasoning_elapsed(), Duration::ZERO);
    }

    #[test]
    fn finishing_a_turn_clears_activity_clocks_but_cancellation_keeps_it_busy() {
        let mut turn = TurnState::new();
        turn.begin_turn();
        turn.set_reasoning_started();
        turn.note_model_update();
        turn.begin_cancelling();
        turn.advance();

        assert_eq!(turn.busy(), BusyState::Cancelling);
        assert_eq!(turn.tick(), 1);

        turn.finish_turn(TurnOutcome::Idle);

        assert_eq!(turn.busy(), BusyState::Idle);
        assert_eq!(turn.reasoning_started(), None);
        assert_eq!(turn.model_update_age(), None);
    }
}
