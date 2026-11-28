// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 Oxagen, Inc. Commercial licensing: licensing@oxagen.sh

//! How long the next step needs, from what this turn already spent.
//!
//! The engine stops a turn early when the clock left is less than one more
//! step needs. A step is the model call plus the tools the call asked for.
//! A reserve taken from the call alone keeps 8 seconds for a step that
//! thought for 8 seconds and then ran `bash` for 4 minutes. The turn then
//! starts a step it cannot finish.
//!
//! [`StepPace`] keeps three durations. `model` is the last successful call.
//! [`StepPace::model`] returns that call for a length continuation. `step`
//! is the whole step with a finished park taken out. `retry_cost` is a model
//! call that failed and sent the step back to run again.
//! [`StepPace::reserve`] is the largest of the three.
//! [`crate::driver::settlement`] consults that reserve.
//!
//! There is no mean and no safety margin. The caller owns the deadline. A
//! weight on older samples would be a margin picked by taste. It would also
//! read low right after the slow step this reserve exists to catch.
//!
//! `step` already holds the successful call. On a step that ran to the
//! boundary, `step` wins. `model` is the floor when a step ends with no tool
//! time. `retry_cost` is in the deadline check and out of
//! [`StepPace::model`]. A failed call is not what the next success costs.
//!
//! The driver reads the clock and hands the durations in.

use std::time::Duration;

/// The pace of this turn's steps. `model` is the last successful call.
/// `step` is the last whole step with a finished park removed.
/// `retry_cost` is a failed call that sent the step back to run again.
/// Lives on [`crate::step::TurnState`] and dies with the turn.
///
/// Not part of a checkpoint, for the reason the other turn latches are not:
/// a turn that resumes has a new caller with a new deadline, so it times its
/// own first step and forecasts from that.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct StepPace {
    model: Option<Duration>,
    step: Option<Duration>,
    retry_cost: Option<Duration>,
}

impl StepPace {
    /// Record how long one successful model call took, retries and all.
    /// That is what the same call would cost again. Clears a failed call,
    /// because this success replaces it.
    pub(crate) fn observe_model(&mut self, took: Duration) {
        self.model = Some(took);
        self.retry_cost = None;
    }

    /// Record a model call that failed and sent the step back to run again.
    ///
    /// The deadline reserve sees this duration. [`Self::model`] does not.
    pub(crate) fn observe_failure(&mut self, took: Duration) {
        self.retry_cost = Some(took);
    }

    /// Record one whole step, minus `park`.
    ///
    /// `took` runs from the step start through its tools. `park` is a wait
    /// that already finished inside that span. A zero `park` stores `took`.
    /// A step that reaches this boundary succeeded, so a failed-call cost
    /// is cleared.
    pub(crate) fn observe_step(&mut self, took: Duration, park: Duration) {
        self.step = Some(took.saturating_sub(park));
        self.retry_cost = None;
    }

    /// The last successful model call, or `None` before the first one.
    ///
    /// Read by one caller only:
    /// [`ContinuationBudget`](crate::driver::truncation::ContinuationBudget).
    /// A length continuation re-runs a step that made no tool call, so tool
    /// time is not part of what it will cost. A failed call is not part of
    /// it either.
    pub(crate) fn model(&self) -> Option<Duration> {
        self.model
    }

    /// How much clock to keep for one more step.
    ///
    /// The largest of the last successful call, the last whole step, and a
    /// failed call that has to run again. Zero until one of those is timed.
    pub(crate) fn reserve(&self) -> Duration {
        self.model
            .unwrap_or_default()
            .max(self.step.unwrap_or_default())
            .max(self.retry_cost.unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use stella_protocol::BudgetMode;

    use super::*;
    use crate::budget::{BudgetGuard, DeadlineOutcome};

    /// [`BudgetGuard::check_deadline_with_reserve`] is the deadline decision
    /// settlement makes from [`StepPace::reserve`]. The instant is only the
    /// origin that decision needs.
    fn deadline_with(reserve: Duration, remaining: Duration) -> DeadlineOutcome {
        let now = Instant::now();
        let mut guard = BudgetGuard::new(BudgetMode::Off, None, None);
        guard.set_task_deadline(Some(now + remaining));
        guard.check_deadline_with_reserve(now, reserve)
    }

    /// Tool time with no park stays in the reserve.
    #[test]
    fn tool_time_without_a_park_stays_in_the_reserve() {
        let mut pace = StepPace::default();
        pace.observe_model(Duration::from_secs(8));
        pace.observe_step(Duration::from_secs(248), Duration::ZERO);

        assert_eq!(
            pace.reserve(),
            Duration::from_secs(248),
            "a step that thought for 8s and then ran a tool for 4 minutes \
             must not reserve 8s"
        );
    }

    /// A step that ends before its tools run leaves the model time as the
    /// floor, so the reserve never drops to zero after a real call.
    #[test]
    fn a_step_that_never_dispatched_keeps_the_model_time() {
        let mut pace = StepPace::default();
        pace.observe_model(Duration::from_secs(30));

        assert_eq!(pace.reserve(), Duration::from_secs(30));
        assert_eq!(
            pace.model(),
            Some(Duration::from_secs(30)),
            "and the continuation forecast is that same call"
        );
    }

    /// Nothing timed yet means no forecast. The deadline check then has
    /// nothing to hold back.
    #[test]
    fn an_untimed_turn_reserves_nothing() {
        let pace = StepPace::default();

        assert_eq!(pace.reserve(), Duration::ZERO);
        assert_eq!(pace.model(), None);
    }

    /// The continuation forecast stays the model call alone even after a
    /// slow step. A continuation re-runs a step that called no tool.
    #[test]
    fn the_continuation_forecast_leaves_tool_time_out() {
        let mut pace = StepPace::default();
        pace.observe_model(Duration::from_secs(5));
        pace.observe_step(Duration::from_secs(200), Duration::ZERO);

        assert_eq!(pace.model(), Some(Duration::from_secs(5)));
    }

    /// Each step replaces the last. A fast step after a slow one lowers the
    /// reserve, so one long tool call cannot hold the turn back all turn.
    #[test]
    fn the_newest_step_is_the_one_that_counts() {
        let mut pace = StepPace::default();
        pace.observe_model(Duration::from_secs(1));
        pace.observe_step(Duration::from_secs(240), Duration::ZERO);
        pace.observe_model(Duration::from_secs(1));
        pace.observe_step(Duration::from_secs(2), Duration::ZERO);

        assert_eq!(pace.reserve(), Duration::from_secs(2));
    }

    /// A failed call raises the reserve and leaves the continuation forecast.
    #[test]
    fn a_failed_call_raises_the_reserve_without_changing_the_continuation_forecast() {
        let mut pace = StepPace::default();
        pace.observe_model(Duration::from_secs(5));
        pace.observe_failure(Duration::from_secs(40));

        assert_eq!(pace.reserve(), Duration::from_secs(40));
        assert_eq!(pace.model(), Some(Duration::from_secs(5)));
    }

    /// A success after a failure drops the failed call. The reserve is the
    /// new call.
    #[test]
    fn a_success_after_a_failure_drops_the_retry_cost() {
        let mut pace = StepPace::default();
        pace.observe_model(Duration::from_secs(5));
        pace.observe_failure(Duration::from_secs(40));
        pace.observe_model(Duration::from_secs(2));

        assert_eq!(pace.reserve(), Duration::from_secs(2));
        assert_eq!(pace.model(), Some(Duration::from_secs(2)));
    }

    /// A finished park is not the next step.
    #[test]
    fn a_finished_park_is_not_the_next_step() {
        let mut pace = StepPace::default();
        pace.observe_model(Duration::from_secs(8));
        pace.observe_step(Duration::from_secs(608), Duration::from_secs(600));

        assert_eq!(pace.reserve(), Duration::from_secs(8));
    }

    /// A step that reaches the boundary succeeded, so the failed call is gone.
    #[test]
    fn a_finished_step_drops_the_retry_cost() {
        let mut pace = StepPace::default();
        pace.observe_model(Duration::from_secs(5));
        pace.observe_failure(Duration::from_secs(40));
        pace.observe_step(Duration::from_secs(12), Duration::ZERO);

        assert_eq!(pace.reserve(), Duration::from_secs(12));
        assert_eq!(pace.model(), Some(Duration::from_secs(5)));
    }

    /// [`BudgetGuard::check_deadline_with_reserve`] with a 40s failure and
    /// 10s left does not continue. Omit the failure and 5s reserved still
    /// fits in 10s.
    #[test]
    fn a_failed_call_closes_a_deadline_the_last_success_would_fit() {
        let mut pace = StepPace::default();
        pace.observe_model(Duration::from_secs(5));
        assert_eq!(pace.reserve(), Duration::from_secs(5));
        assert_eq!(
            deadline_with(pace.reserve(), Duration::from_secs(10)),
            DeadlineOutcome::Continue
        );

        pace.observe_failure(Duration::from_secs(40));
        assert_eq!(pace.reserve(), Duration::from_secs(40));
        assert_eq!(
            deadline_with(pace.reserve(), Duration::from_secs(10)),
            DeadlineOutcome::Closing {
                remaining: Duration::from_secs(10),
            }
        );
    }

    /// [`BudgetGuard::check_deadline_with_reserve`] after
    /// [`StepPace::observe_step`]. 608s with a 600s park leaves 30s open.
    /// The same step with no park closes it.
    #[test]
    fn a_finished_park_leaves_open_a_deadline_the_raw_step_would_close() {
        let mut parked = StepPace::default();
        parked.observe_step(Duration::from_secs(608), Duration::from_secs(600));
        assert_eq!(parked.reserve(), Duration::from_secs(8));
        assert_eq!(
            deadline_with(parked.reserve(), Duration::from_secs(30)),
            DeadlineOutcome::Continue
        );

        let mut raw = StepPace::default();
        raw.observe_step(Duration::from_secs(608), Duration::ZERO);
        assert_eq!(raw.reserve(), Duration::from_secs(608));
        assert_eq!(
            deadline_with(raw.reserve(), Duration::from_secs(30)),
            DeadlineOutcome::Closing {
                remaining: Duration::from_secs(30),
            }
        );
    }
}
