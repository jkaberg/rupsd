//! Recording wrapper for any `HidTransport`:
//! every transfer lands in a shared `TransactionRing`. Reports are device
//! data and are kept in hex; the serial string is never read here.
//!
//! Sits under `Paced`, so each attempt is one entry and a transfer the
//! timeout cancels is recorded as `cancelled`.

use core::fmt::Write as _;
use core::time::Duration;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rupsd_types::{BootTime, RingEntry, RingOutcome, TransactionRing};
use tokio::time::Instant;

use crate::descriptor::ReportKind;
use crate::replay::{DeviceIdentity, TransportError};
use crate::transport::HidTransport;

/// The ring plus the epoch its timestamps count from. Shared by the
/// connection and its transports, so it survives a reopen.
#[derive(Debug)]
pub struct Recorder {
    ring: Mutex<TransactionRing>,
    epoch: Instant,
}

impl Recorder {
    pub fn new(capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            ring: Mutex::new(TransactionRing::new(capacity)),
            epoch: Instant::now(),
        })
    }

    fn ring(&self) -> MutexGuard<'_, TransactionRing> {
        self.ring.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn entries(&self) -> Vec<RingEntry> {
        self.ring().entries().cloned().collect()
    }

    /// The text form (`TransactionRing::render`).
    pub fn dump(&self) -> String {
        self.ring().render()
    }

    /// Time `fut` and record it as one transfer.
    pub async fn record<R>(
        self: &Arc<Self>,
        op: &'static str,
        detail: String,
        fut: impl Future<Output = Result<R, TransportError>>,
    ) -> Result<R, TransportError> {
        let p = self.begin(op, detail);
        let r = fut.await;
        p.finish("", outcome(&r));
        r
    }

    /// The Paced timeout dropped the last transfer: relabel it.
    fn relabel_cancelled(&self) {
        self.ring()
            .relabel_last(RingOutcome::Err("cancelled"), RingOutcome::Err("timeout"));
    }

    fn begin(self: &Arc<Self>, op: &'static str, detail: String) -> Pending {
        Pending {
            rec: Arc::clone(self),
            op,
            detail,
            start: Instant::now(),
            done: false,
        }
    }
}

/// An open transfer; recorded as `cancelled` if dropped unfinished.
struct Pending {
    rec: Arc<Recorder>,
    op: &'static str,
    detail: String,
    start: Instant,
    done: bool,
}

impl Pending {
    fn finish(mut self, extra: &str, outcome: RingOutcome) {
        self.done = true;
        self.detail.push_str(extra);
        self.push(outcome);
    }

    fn push(&self, outcome: RingOutcome) {
        let now = Instant::now();
        self.rec.ring().push(RingEntry {
            at: BootTime(self.start.saturating_duration_since(self.rec.epoch)),
            op: self.op.to_owned(),
            detail: self.detail.clone(),
            outcome,
            duration: now.saturating_duration_since(self.start),
        });
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if !self.done {
            self.push(RingOutcome::Err("cancelled"));
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len().saturating_mul(2));
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn class(e: &TransportError) -> &'static str {
    match e {
        TransportError::Stall => "stall",
        TransportError::Timeout => "timeout",
        TransportError::Gone => "gone",
        TransportError::Busy => "busy",
        TransportError::Access => "access",
        TransportError::ShortRead => "short_read",
        TransportError::Unsupported => "unsupported",
        TransportError::ReadOnly => "read_only",
        TransportError::NoSuchReport { .. } => "no_such_report",
    }
}

fn outcome<R>(r: &Result<R, TransportError>) -> RingOutcome {
    match r {
        Ok(_) => RingOutcome::Ok,
        Err(e) => RingOutcome::Err(class(e)),
    }
}

/// `inner` plus a recorder.
#[derive(Debug)]
pub struct Recorded<T> {
    inner: T,
    rec: Arc<Recorder>,
}

impl<T> Recorded<T> {
    pub fn new(inner: T, rec: Arc<Recorder>) -> Self {
        Self { inner, rec }
    }

    pub fn inner(&self) -> &T {
        &self.inner
    }
}

impl<T: HidTransport> HidTransport for Recorded<T> {
    fn report_descriptor(&self) -> &[u8] {
        self.inner.report_descriptor()
    }

    async fn get_report(
        &self,
        kind: ReportKind,
        id: u8,
        len: usize,
    ) -> Result<Vec<u8>, TransportError> {
        let p = self
            .rec
            .begin("get", format!("{kind:?} id={id:#04x} len={len}"));
        let r = self.inner.get_report(kind, id, len).await;
        let data = r.as_deref().map(hex).unwrap_or_default();
        p.finish(&format!(" data={data}"), outcome(&r));
        r
    }

    async fn set_report(
        &self,
        kind: ReportKind,
        id: u8,
        data: &[u8],
    ) -> Result<(), TransportError> {
        let p = self.rec.begin(
            "set",
            format!(
                "{kind:?} id={id:#04x} len={} data={}",
                data.len(),
                hex(data)
            ),
        );
        let r = self.inner.set_report(kind, id, data).await;
        p.finish("", outcome(&r));
        r
    }

    async fn read_interrupt(&self, timeout: Duration) -> Result<Vec<u8>, TransportError> {
        // Recorded only once data or an error arrives: an idle wait, or
        // a caller that stops waiting, leaves no entry.
        let start = Instant::now();
        let r = self.inner.read_interrupt(timeout).await;
        if matches!(r, Err(TransportError::Timeout)) {
            return r;
        }
        let mut p = self
            .rec
            .begin("int", format!("wait={}ms", timeout.as_millis()));
        p.start = start;
        let data = r.as_deref().map(hex).unwrap_or_default();
        p.finish(&format!(" data={data}"), outcome(&r));
        r
    }

    fn identity(&self) -> &DeviceIdentity {
        self.inner.identity()
    }

    fn attempt_timed_out(&self) {
        self.rec.relabel_cancelled();
    }

    async fn reset(&self) -> Result<(), TransportError> {
        let p = self.rec.begin("reset", String::new());
        let r = self.inner.reset().await;
        p.finish("", outcome(&r));
        r
    }
}
