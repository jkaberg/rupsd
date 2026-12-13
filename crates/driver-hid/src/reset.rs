//! Reset rationing: exponential backoff
//! and a cap per sliding hour. Pure bookkeeping; the caller sleeps and
//! resets.

use core::time::Duration;
use std::collections::VecDeque;

use tokio::time::Instant;

const HOUR: Duration = Duration::from_secs(3600);

/// What the budget allows next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetPlan {
    /// No reset: forbidden, cap 0, or the hourly cap is used up.
    Never,
    /// Wait this long, then reset and `record` it.
    Wait(Duration),
}

#[derive(Debug, Clone)]
pub struct ResetBudget {
    enabled: bool,
    backoff: Duration,
    max_per_hour: u32,
    attempts: u32,
    history: VecDeque<Instant>,
}

impl ResetBudget {
    pub fn new(enabled: bool, backoff: Duration, max_per_hour: u32) -> Self {
        Self {
            enabled,
            backoff,
            max_per_hour,
            attempts: 0,
            history: VecDeque::new(),
        }
    }

    /// Next step at `now`. The wait doubles per recorded attempt (capped
    /// at one hour).
    pub fn plan(&mut self, now: Instant) -> ResetPlan {
        while self
            .history
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= HOUR)
        {
            self.history.pop_front();
        }
        let used = u32::try_from(self.history.len()).unwrap_or(u32::MAX);
        if !self.enabled || used >= self.max_per_hour {
            return ResetPlan::Never;
        }
        let factor = 1u32.checked_shl(self.attempts).unwrap_or(u32::MAX);
        ResetPlan::Wait(self.backoff.saturating_mul(factor).min(HOUR))
    }

    /// A reset was done at `now`.
    pub fn record(&mut self, now: Instant) {
        self.history.push_back(now);
        self.attempts = self.attempts.saturating_add(1);
    }

    /// Re-plan at `now` and record the attempt in one step. `false`
    /// when the cap or `never` forbids it. The caller holds the lock
    /// across the call, so two callers cannot both pass the cap.
    pub fn try_take(&mut self, now: Instant) -> bool {
        if self.plan(now) == ResetPlan::Never {
            return false;
        }
        self.record(now);
        true
    }

    /// The device answers again: the backoff restarts, the hour's
    /// history stays.
    pub fn success(&mut self) {
        self.attempts = 0;
    }
}

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)]
mod tests {
    use super::*;

    const S: fn(u64) -> Duration = Duration::from_secs;

    #[tokio::test(start_paused = true)]
    async fn backoff_doubles_per_attempt() {
        let mut b = ResetBudget::new(true, S(30), 12);
        for want in [30, 60, 120, 240] {
            assert_eq!(b.plan(Instant::now()), ResetPlan::Wait(S(want)));
            b.record(Instant::now());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn backoff_is_capped_at_an_hour() {
        let mut b = ResetBudget::new(true, S(1800), 12);
        for _ in 0..3 {
            b.record(Instant::now());
        }
        assert_eq!(b.plan(Instant::now()), ResetPlan::Wait(S(3600)));
    }

    #[tokio::test(start_paused = true)]
    async fn cap_applies_over_a_sliding_hour() {
        let mut b = ResetBudget::new(true, S(30), 2);
        b.record(Instant::now());
        tokio::time::sleep(S(1800)).await;
        b.record(Instant::now());
        assert_eq!(b.plan(Instant::now()), ResetPlan::Never);
        tokio::time::sleep(S(1799)).await; // first is 3599 s old
        assert_eq!(b.plan(Instant::now()), ResetPlan::Never);
        tokio::time::sleep(S(1)).await; // first leaves the window
        assert!(matches!(b.plan(Instant::now()), ResetPlan::Wait(_)));
    }

    #[tokio::test(start_paused = true)]
    async fn never_and_cap_zero_allow_nothing() {
        assert_eq!(
            ResetBudget::new(false, S(30), 3).plan(Instant::now()),
            ResetPlan::Never
        );
        assert_eq!(
            ResetBudget::new(true, S(30), 0).plan(Instant::now()),
            ResetPlan::Never
        );
    }

    #[tokio::test(start_paused = true)]
    async fn try_take_stops_at_the_cap() {
        let mut b = ResetBudget::new(true, S(30), 2);
        assert!(b.try_take(Instant::now()));
        assert!(b.try_take(Instant::now()));
        assert!(!b.try_take(Instant::now()));
    }

    #[tokio::test(start_paused = true)]
    async fn success_restarts_backoff_but_keeps_history() {
        let mut b = ResetBudget::new(true, S(30), 2);
        b.record(Instant::now());
        b.success();
        assert_eq!(b.plan(Instant::now()), ResetPlan::Wait(S(30)));
        b.record(Instant::now());
        assert_eq!(b.plan(Instant::now()), ResetPlan::Never);
    }
}
