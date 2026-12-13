//! Periodic timers on one process-wide phase.
//!
//! Each 1 s loop of the daemon (discovery, the policy tick, the hook
//! scheduler) used to start its own `interval` whenever it happened to
//! start, so the process woke once per loop every second. Ticks from here
//! fall on whole multiples of their period from one shared origin: loops
//! with the same period fire in the same timer-wheel slot and the process
//! wakes once for all of them.

use core::time::Duration;
use std::sync::OnceLock;

use tokio::time::{Instant, Interval, MissedTickBehavior, interval_at};

static ORIGIN: OnceLock<Instant> = OnceLock::new();

/// A periodic tick on the shared phase. As with `tokio::time::interval`,
/// the first tick completes at once; the next ones fall on the phase. A
/// missed tick is skipped, which keeps the phase.
#[derive(Debug)]
pub struct Phased {
    first: bool,
    inner: Interval,
}

impl Phased {
    pub fn new(period: Duration) -> Phased {
        let period = period.max(Duration::from_millis(1));
        let now = Instant::now();
        let origin = *ORIGIN.get_or_init(|| now);
        // `period` is at least 1 ms: the remainder never divides by zero.
        let into = now
            .saturating_duration_since(origin)
            .as_nanos()
            .checked_rem(period.as_nanos())
            .unwrap_or(0);
        let to_next = period.saturating_sub(Duration::from_nanos(
            u64::try_from(into).unwrap_or(u64::MAX),
        ));
        let start = now.checked_add(to_next).unwrap_or(now);
        let mut inner = interval_at(start, period);
        inner.set_missed_tick_behavior(MissedTickBehavior::Skip);
        Phased { first: true, inner }
    }

    /// Cancel safe, like `Interval::tick`.
    pub async fn tick(&mut self) -> Instant {
        if std::mem::take(&mut self.first) {
            return Instant::now();
        }
        self.inner.tick().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn ticks_share_a_phase() {
        let mut a = Phased::new(Duration::from_secs(1));
        a.tick().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut b = Phased::new(Duration::from_secs(1));
        b.tick().await;
        let (ta, tb) = (a.tick().await, b.tick().await);
        assert_eq!(ta, tb);
        assert_eq!(a.tick().await, ta + Duration::from_secs(1));
    }
}
