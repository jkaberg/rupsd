//! Detecting a resume from suspend, in one place.
//!
//! `CLOCK_BOOTTIME` counts the sleep, `CLOCK_MONOTONIC` does not, so the
//! gap between them (`ClockSource::suspended`) grows by exactly the time
//! the host slept. Each consumer keeps its own `ResumeWatch` and looks on
//! every pass of its loop; the fake clock scripts the gap.

use std::time::Duration;

use super::ClockSource;

/// A sleep shorter than this is not a resume (clock reads are not atomic).
pub const MIN_SUSPEND: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct ResumeWatch {
    seen: Duration,
}

impl ResumeWatch {
    pub fn new(clock: &dyn ClockSource) -> Self {
        Self {
            seen: clock.suspended(),
        }
    }

    /// How long the host slept since the last look, if that is a resume.
    pub fn poll(&mut self, clock: &dyn ClockSource) -> Option<Duration> {
        let total = clock.suspended();
        let slept = total.saturating_sub(self.seen);
        self.seen = total;
        (slept > MIN_SUSPEND).then_some(slept)
    }
}
