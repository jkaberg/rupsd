//! Async `HidTransport` seam and the pacing/timeout/retry wrapper
//! (settings `hid.transport.*`).

use core::time::Duration;

use rupsd_types::{DriverError, ErrorClass};
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::descriptor::ReportKind;
use crate::replay::{DeviceIdentity, TransportError};

/// A HID device as the driver sees it. Methods return
/// `impl Future + Send`, so the trait is not `dyn`.
pub trait HidTransport: Send + Sync {
    fn report_descriptor(&self) -> &[u8];
    fn get_report(
        &self,
        kind: ReportKind,
        id: u8,
        len: usize,
    ) -> impl Future<Output = Result<Vec<u8>, TransportError>> + Send;
    fn set_report(
        &self,
        kind: ReportKind,
        id: u8,
        data: &[u8],
    ) -> impl Future<Output = Result<(), TransportError>> + Send;
    /// Optional interrupt-in; `Unsupported` when the transport has none.
    fn read_interrupt(
        &self,
        timeout: Duration,
    ) -> impl Future<Output = Result<Vec<u8>, TransportError>> + Send;
    fn identity(&self) -> &DeviceIdentity;
    /// USB reset of the device. `Unsupported` when the transport cannot
    /// (the default). The handle is usually dead afterwards.
    fn reset(&self) -> impl Future<Output = Result<(), TransportError>> + Send {
        async { Err(TransportError::Unsupported) }
    }
    /// A wrapper above cancelled the last request on its timeout. Lets
    /// a recording transport tell that from a caller that went away.
    fn attempt_timed_out(&self) {}
}

/// `hid.transport.pacing`, `.timeout`, `.retries`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacedConfig {
    /// Minimum gap between the end of one request and the start of the next.
    pub pacing: Duration,
    /// Per request attempt.
    pub timeout: Duration,
    /// Retries after the first attempt, on `Timeout` and `Stall` only.
    pub retries: u32,
}

impl Default for PacedConfig {
    fn default() -> Self {
        Self {
            pacing: Duration::ZERO,
            timeout: Duration::from_secs(3),
            retries: 1,
        }
    }
}

/// Wraps any transport with request pacing, a per-attempt timeout and
/// retries. Requests are serialised: one control transfer at a time.
///
/// A timeout drops the inner future. Whether dropping an `nusb` control
/// transfer mid-flight is safe is untested on real hardware.
#[derive(Debug)]
pub struct Paced<T> {
    inner: T,
    cfg: PacedConfig,
    last: Mutex<Option<Instant>>,
}

impl<T: HidTransport> Paced<T> {
    pub fn new(inner: T, cfg: PacedConfig) -> Self {
        Self {
            inner,
            cfg,
            last: Mutex::new(None),
        }
    }

    pub fn inner(&self) -> &T {
        &self.inner
    }

    /// One `get_report` attempt: pacing and timeout, no retry. For
    /// callers that retry on their own schedule.
    pub async fn get_report_once(
        &self,
        kind: ReportKind,
        id: u8,
        len: usize,
    ) -> Result<Vec<u8>, TransportError> {
        self.run_with(0, move || self.inner.get_report(kind, id, len))
            .await
    }

    /// Run `op` with pacing, timeout and retries.
    async fn run<R, F, Fut>(&self, op: F) -> Result<R, TransportError>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<R, TransportError>>,
    {
        self.run_with(self.cfg.retries, op).await
    }

    async fn run_with<R, F, Fut>(&self, retries: u32, op: F) -> Result<R, TransportError>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<R, TransportError>>,
    {
        let mut last = self.last.lock().await;
        let mut attempt = 0u32;
        loop {
            if let Some(at) = *last
                && let Some(due) = at.checked_add(self.cfg.pacing)
            {
                tokio::time::sleep_until(due).await;
            }
            // Stamps `last` when dropped, so a cancelled caller still
            // leaves the pacing gap behind.
            let guard = StampOnDrop(&mut last);
            let res = match tokio::time::timeout(self.cfg.timeout, op()).await {
                Ok(r) => r,
                Err(_) => {
                    self.inner.attempt_timed_out();
                    Err(TransportError::Timeout)
                }
            };
            drop(guard);
            match res {
                Err(TransportError::Timeout | TransportError::Stall) if attempt < retries => {
                    attempt = attempt.saturating_add(1);
                }
                other => return other,
            }
        }
    }
}

struct StampOnDrop<'a, 'b>(&'a mut tokio::sync::MutexGuard<'b, Option<Instant>>);

impl Drop for StampOnDrop<'_, '_> {
    fn drop(&mut self) {
        **self.0 = Some(Instant::now());
    }
}

impl<T: HidTransport> HidTransport for Paced<T> {
    fn report_descriptor(&self) -> &[u8] {
        self.inner.report_descriptor()
    }

    fn get_report(
        &self,
        kind: ReportKind,
        id: u8,
        len: usize,
    ) -> impl Future<Output = Result<Vec<u8>, TransportError>> + Send {
        self.run(move || self.inner.get_report(kind, id, len))
    }

    fn set_report(
        &self,
        kind: ReportKind,
        id: u8,
        data: &[u8],
    ) -> impl Future<Output = Result<(), TransportError>> + Send {
        // Never retried: a write that timed out may have taken effect
        // (a self-test start must not be sent twice).
        self.run_with(0, move || self.inner.set_report(kind, id, data))
    }

    fn read_interrupt(
        &self,
        timeout: Duration,
    ) -> impl Future<Output = Result<Vec<u8>, TransportError>> + Send {
        // The caller's timeout is the wait for an event, not a failure:
        // no pacing, timeout wrapper or retry here.
        self.inner.read_interrupt(timeout)
    }

    fn identity(&self) -> &DeviceIdentity {
        self.inner.identity()
    }

    fn attempt_timed_out(&self) {
        self.inner.attempt_timed_out();
    }

    fn reset(&self) -> impl Future<Output = Result<(), TransportError>> + Send {
        // A reset is not retried: it changes the device's state.
        self.inner.reset()
    }
}

/// Driver error to `ErrorClass` plus a detail string.
impl From<TransportError> for DriverError {
    fn from(e: TransportError) -> Self {
        let (class, detail) = match e {
            TransportError::Gone => (ErrorClass::Gone, "device left the bus".to_owned()),
            TransportError::Busy => (ErrorClass::Busy, "interface busy".to_owned()),
            TransportError::Access => (ErrorClass::Access, "permission denied".to_owned()),
            TransportError::Timeout => (ErrorClass::Timeout, "request timed out".to_owned()),
            TransportError::Stall => (ErrorClass::Protocol, "USB stall".to_owned()),
            TransportError::ShortRead => (ErrorClass::BadData, "short read".to_owned()),
            TransportError::NoSuchReport { .. } => {
                (ErrorClass::Protocol, "unexpected report".to_owned())
            }
            TransportError::Unsupported | TransportError::ReadOnly => {
                (ErrorClass::Config, e.to_string())
            }
        };
        DriverError { class, detail }
    }
}
