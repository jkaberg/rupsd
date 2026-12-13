//! In-process watchdog: a hang becomes an exit in every runtime.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The policy loop ticks this once per iteration.
#[derive(Debug, Clone, Default)]
pub struct Heartbeat(Arc<AtomicU64>);

impl Heartbeat {
    pub fn tick(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }

    /// Ticks so far (the daemon tests read it).
    #[cfg(test)]
    pub fn count(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum WatchdogError {
    #[error("the watchdog period must not be zero")]
    ZeroPeriod,
}

/// Production `on_hang`: log, then abort so the supervisor restarts us.
pub fn abort_on_hang() {
    tracing::error!("the policy loop stopped ticking, aborting");
    std::process::abort();
}

/// Stops and joins the watchdog thread when dropped.
#[derive(Debug)]
#[must_use = "dropping the watchdog stops it"]
pub struct Watchdog {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Watchdog {
    /// Calls `on_hang` once when no tick came for 3 x `period`
    /// (production: log, then `std::process::abort`).
    #[must_use = "dropping the watchdog stops it"]
    pub fn spawn(
        period: Duration,
        heartbeat: &Heartbeat,
        on_hang: impl Fn() + Send + 'static,
    ) -> Result<Self, WatchdogError> {
        if period.is_zero() {
            return Err(WatchdogError::ZeroPeriod);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (flag, beat) = (stop.clone(), heartbeat.0.clone());
        let limit = period * 3;
        let poll = (period / 4).max(Duration::from_millis(1));
        let thread = std::thread::spawn(move || {
            let mut seen = beat.load(Ordering::Relaxed);
            let mut since = Instant::now();
            loop {
                std::thread::park_timeout(poll);
                if flag.load(Ordering::SeqCst) {
                    return;
                }
                let now = beat.load(Ordering::Relaxed);
                if now != seen {
                    seen = now;
                    since = Instant::now();
                } else if since.elapsed() >= limit {
                    on_hang();
                    since = Instant::now();
                }
            }
        });
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            let _ = t.join();
        }
    }
}
