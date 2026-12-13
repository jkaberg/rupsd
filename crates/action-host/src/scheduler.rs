//! When to run the action check.
//!
//! Pure: the caller passes the time in. Retry 1 s doubling to 60 s until
//! the first pass, then every 6 h.
use core::time::Duration;
use rupsd_types::BootTime;

const FIRST_RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY: Duration = Duration::from_secs(60);
const STEADY: Duration = Duration::from_secs(6 * 3600);

/// Schedules `check()` runs.
#[derive(Debug, Clone)]
pub struct CheckScheduler {
    next_due: BootTime,
    backoff: Duration,
    passed: bool,
    last_ok: bool,
}

impl CheckScheduler {
    /// The first check is due at `start`.
    pub fn new(start: BootTime) -> Self {
        Self {
            next_due: start,
            backoff: FIRST_RETRY,
            passed: false,
            last_ok: false,
        }
    }

    pub fn is_due(&self, now: BootTime) -> bool {
        now >= self.next_due
    }

    pub fn next_due(&self) -> BootTime {
        self.next_due
    }

    /// True once any check has passed; this is what leaves dry-run. A
    /// later failure only alerts (see [`Self::last_ok`]).
    pub fn passed(&self) -> bool {
        self.passed
    }

    /// Result of the most recent check.
    pub fn last_ok(&self) -> bool {
        self.last_ok
    }

    /// Record a check made at `now` and schedule the next one.
    pub fn record(&mut self, now: BootTime, ok: bool) {
        self.last_ok = ok;
        let gap = if ok || self.passed {
            self.passed |= ok;
            self.backoff = FIRST_RETRY;
            STEADY
        } else {
            let gap = self.backoff;
            self.backoff = (self.backoff * 2).min(MAX_RETRY);
            gap
        };
        self.next_due = now.checked_add(gap).unwrap_or(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::time::Duration;
    use rupsd_types::BootTime;

    fn t(s: u64) -> BootTime {
        BootTime(Duration::from_secs(s))
    }

    #[test]
    fn first_check_is_due_at_start() {
        let s = CheckScheduler::new(t(5));
        assert!(!s.passed());
        assert!(!s.is_due(t(4)));
        assert!(s.is_due(t(5)));
    }

    #[test]
    fn failures_back_off_1_2_4_to_60_s() {
        let mut s = CheckScheduler::new(t(0));
        let mut now = t(0);
        let mut gaps = Vec::new();
        for _ in 0..9 {
            s.record(now, false);
            let due = s.next_due();
            gaps.push(due.saturating_duration_since(now).as_secs());
            now = due;
        }
        assert_eq!(gaps, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
        assert!(!s.passed());
    }

    #[test]
    fn first_pass_latches_and_checks_every_6_h() {
        let mut s = CheckScheduler::new(t(0));
        s.record(t(0), false);
        s.record(t(1), true);
        assert!(s.passed());
        assert_eq!(s.next_due(), t(1 + 6 * 3600));
        // A later failure alerts but does not re-enter dry-run or speed up.
        s.record(t(1 + 6 * 3600), false);
        assert!(s.passed());
        assert!(!s.last_ok());
        assert_eq!(s.next_due(), t(1 + 12 * 3600));
    }
}
