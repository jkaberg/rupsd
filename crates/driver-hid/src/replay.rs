//! `ReplayTransport`: serves a [`HidFixture`].
//!
//! The inherent methods are synchronous and ignore `TIME` lines (tests,
//! the sync readout). The [`HidTransport`] impl is async and sleeps until
//! the scheduled offset: the n-th read of a `(kind, id)` waits until the
//! n-th `TIME` offset of that report, counted from transport creation.
//! Each attempt, including a `Paced` retry, consumes one `TIME` slot.
//! Once a report's schedule is used up, reads are immediate.

use core::time::Duration;
use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use thiserror::Error;
use tokio::time::Instant;

use crate::descriptor::ReportKind;
use crate::fixture::{ErrKind, HidFixture};
use crate::transport::HidTransport;

/// Who the replayed device claims to be.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeviceIdentity {
    pub usb: Option<(u16, u16)>,
    pub bcd_device: Option<u16>,
    pub strings: BTreeMap<String, String>,
    pub port: Option<String>,
    /// USB device number on the bus.
    pub devnum: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum TransportError {
    #[error("endpoint stalled")]
    Stall,
    #[error("request timed out")]
    Timeout,
    #[error("device left the bus")]
    Gone,
    #[error("interface busy")]
    Busy,
    #[error("permission denied")]
    Access,
    #[error("short read")]
    ShortRead,
    #[error("not supported by this transport")]
    Unsupported,
    #[error("read-only replay")]
    ReadOnly,
    #[error("no recorded {kind:?} report {id:#04x}")]
    NoSuchReport { kind: ReportKind, id: u8 },
}

#[derive(Debug)]
pub struct ReplayTransport {
    fixture: HidFixture,
    identity: DeviceIdentity,
    start: Instant,
    reads: Mutex<BTreeMap<(ReportKind, u8), usize>>,
}

impl Clone for ReplayTransport {
    /// A clone restarts the clock and the per-report schedule.
    fn clone(&self) -> Self {
        Self::new(self.fixture.clone())
    }
}

impl ReplayTransport {
    pub fn new(fixture: HidFixture) -> Self {
        let identity = DeviceIdentity {
            usb: fixture.usb,
            bcd_device: fixture.bcd_device,
            strings: fixture.strings.clone(),
            port: fixture.port.clone(),
            devnum: None,
        };
        Self {
            fixture,
            identity,
            start: Instant::now(),
            reads: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn report_descriptor(&self) -> &[u8] {
        &self.fixture.descriptor
    }

    pub fn identity(&self) -> &DeviceIdentity {
        &self.identity
    }

    /// Scheduled read offsets `(ms, kind, id)` from the `TIME` lines.
    pub fn timed(&self) -> &[(u64, ReportKind, u8)] {
        &self.fixture.timed
    }

    /// The recorded report, cut to `len` bytes like a short control
    /// transfer. A recorded `ERR` wins over recorded data.
    pub fn get_report(
        &self,
        kind: ReportKind,
        id: u8,
        len: usize,
    ) -> Result<Vec<u8>, TransportError> {
        match self.fixture.errors.get(&(kind, id)) {
            Some(ErrKind::Stall) => return Err(TransportError::Stall),
            Some(ErrKind::Timeout) => return Err(TransportError::Timeout),
            None => {}
        }
        let map = match kind {
            ReportKind::Feature => &self.fixture.feature,
            ReportKind::Input => &self.fixture.input,
            ReportKind::Output => return Err(TransportError::NoSuchReport { kind, id }),
        };
        let r = map
            .get(&id)
            .ok_or(TransportError::NoSuchReport { kind, id })?;
        Ok(r.iter().copied().take(len).collect())
    }
}

impl ReplayTransport {
    /// Report ids with recorded data of `kind` (not `ERR`-only ids).
    pub fn recorded_ids(&self, kind: ReportKind) -> Vec<u8> {
        match kind {
            ReportKind::Feature => self.fixture.feature.keys().copied().collect(),
            ReportKind::Input => self.fixture.input.keys().copied().collect(),
            ReportKind::Output => Vec::new(),
        }
    }
}

impl ReplayTransport {
    /// Offset of the next scheduled read of `(kind, id)`, advancing the count.
    fn next_offset(&self, kind: ReportKind, id: u8) -> Option<Duration> {
        let mut reads = self.reads.lock().unwrap_or_else(PoisonError::into_inner);
        let n = reads.entry((kind, id)).or_insert(0);
        let ms = self
            .fixture
            .timed
            .iter()
            .filter(|(_, k, i)| (*k, *i) == (kind, id))
            .nth(*n)
            .map(|(ms, _, _)| *ms);
        if ms.is_some() {
            *n = n.saturating_add(1);
        }
        ms.map(Duration::from_millis)
    }
}

impl HidTransport for ReplayTransport {
    fn report_descriptor(&self) -> &[u8] {
        ReplayTransport::report_descriptor(self)
    }

    fn get_report(
        &self,
        kind: ReportKind,
        id: u8,
        len: usize,
    ) -> impl Future<Output = Result<Vec<u8>, TransportError>> + Send {
        let due = self
            .next_offset(kind, id)
            .and_then(|off| self.start.checked_add(off));
        let result = ReplayTransport::get_report(self, kind, id, len);
        async move {
            if let Some(due) = due {
                tokio::time::sleep_until(due).await;
            }
            result
        }
    }

    async fn set_report(
        &self,
        _kind: ReportKind,
        _id: u8,
        _data: &[u8],
    ) -> Result<(), TransportError> {
        Err(TransportError::ReadOnly)
    }

    async fn read_interrupt(&self, _timeout: Duration) -> Result<Vec<u8>, TransportError> {
        Err(TransportError::Unsupported)
    }

    fn identity(&self) -> &DeviceIdentity {
        &self.identity
    }

    async fn reset(&self) -> Result<(), TransportError> {
        Err(TransportError::Unsupported)
    }
}
