//! An in-memory writable transport for tests: serves Feature reports from
//! a map, applies SET_REPORT to it and records every write. Never touches
//! a device.

use core::time::Duration;
use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use crate::descriptor::ReportKind;
use crate::replay::{DeviceIdentity, TransportError};
use crate::transport::HidTransport;

/// One recorded SET_REPORT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Written {
    pub kind: ReportKind,
    pub id: u8,
    /// The data stage as sent, including the report ID byte.
    pub data: Vec<u8>,
}

#[derive(Debug, Default)]
struct State {
    feature: BTreeMap<u8, Vec<u8>>,
    writes: Vec<Written>,
    /// Report served after a write instead of the written bytes.
    after_write: BTreeMap<u8, Vec<u8>>,
    /// SET_REPORT attempts, failed ones included.
    set_attempts: usize,
    /// A write not yet applied: report ID, bytes, GET_REPORTs of that
    /// report still served the old bytes.
    pending: Option<(u8, Vec<u8>, usize)>,
}

/// See the module docs. Reports are stored as GET_REPORT returns them,
/// report ID byte first.
#[derive(Debug, Default)]
pub struct FakeTransport {
    descriptor: Vec<u8>,
    identity: DeviceIdentity,
    state: Mutex<State>,
    /// Accept writes without applying them (a device that ignores them).
    ignore_writes: bool,
    /// Refuse every SET_REPORT with this error.
    fail_set: Option<TransportError>,
    /// Apply a write on this GET_REPORT of its report after it, counted
    /// from 1 (a device that takes a moment to act on a command).
    apply_after_gets: usize,
    /// How long a GET_REPORT and a SET_REPORT take (tokio time).
    get_delay: Duration,
    set_delay: Duration,
}

impl FakeTransport {
    pub fn new(descriptor: Vec<u8>, feature: BTreeMap<u8, Vec<u8>>) -> Self {
        Self {
            descriptor,
            state: Mutex::new(State {
                feature,
                ..State::default()
            }),
            ..Self::default()
        }
    }

    /// Accept writes but leave the stored reports as they are.
    #[must_use]
    pub fn ignoring_writes(mut self) -> Self {
        self.ignore_writes = true;
        self
    }

    /// Apply each write on the `gets`-th GET_REPORT of its report after
    /// it: that read already serves the new bytes, the `gets - 1` before
    /// it the old ones.
    #[must_use]
    pub fn applying_late(mut self, gets: usize) -> Self {
        self.apply_after_gets = gets;
        self
    }

    /// GET_REPORT takes `get`, SET_REPORT takes `set` (tokio time).
    #[must_use]
    pub fn slow(mut self, get: Duration, set: Duration) -> Self {
        self.get_delay = get;
        self.set_delay = set;
        self
    }

    /// Fail every SET_REPORT with `e`.
    #[must_use]
    pub fn failing_set(mut self, e: TransportError) -> Self {
        self.fail_set = Some(e);
        self
    }

    /// After a write to report `id` the device reports `bytes`, not what
    /// was written (a test command shows a result code).
    #[must_use]
    pub fn reading_back(self, id: u8, bytes: Vec<u8>) -> Self {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .after_write
            .insert(id, bytes);
        self
    }

    /// SET_REPORT calls so far, failed ones included.
    pub fn set_attempts(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_attempts
    }

    /// Every SET_REPORT so far, in order.
    pub fn writes(&self) -> Vec<Written> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .writes
            .clone()
    }

    /// The stored Feature report `id`.
    pub fn feature(&self, id: u8) -> Option<Vec<u8>> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .feature
            .get(&id)
            .cloned()
    }
}

impl HidTransport for FakeTransport {
    fn report_descriptor(&self) -> &[u8] {
        &self.descriptor
    }

    async fn get_report(
        &self,
        kind: ReportKind,
        id: u8,
        len: usize,
    ) -> Result<Vec<u8>, TransportError> {
        if !self.get_delay.is_zero() {
            tokio::time::sleep(self.get_delay).await;
        }
        if kind != ReportKind::Feature {
            return Err(TransportError::NoSuchReport { kind, id });
        }
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((pid, bytes, left)) = st.pending.take() {
            if pid != id {
                st.pending = Some((pid, bytes, left));
            } else if left == 0 {
                st.feature.insert(pid, bytes);
            } else {
                st.pending = Some((pid, bytes, left.saturating_sub(1)));
            }
        }
        let r = st
            .feature
            .get(&id)
            .ok_or(TransportError::NoSuchReport { kind, id })?;
        Ok(r.iter().copied().take(len).collect())
    }

    async fn set_report(
        &self,
        kind: ReportKind,
        id: u8,
        data: &[u8],
    ) -> Result<(), TransportError> {
        if !self.set_delay.is_zero() {
            tokio::time::sleep(self.set_delay).await;
        }
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.set_attempts = st.set_attempts.saturating_add(1);
        if let Some(e) = self.fail_set {
            return Err(e);
        }
        st.writes.push(Written {
            kind,
            id,
            data: data.to_vec(),
        });
        if kind == ReportKind::Feature && !self.ignore_writes {
            let stored = st
                .after_write
                .get(&id)
                .cloned()
                .unwrap_or_else(|| data.to_vec());
            if self.apply_after_gets == 0 {
                st.feature.insert(id, stored);
            } else {
                st.pending = Some((id, stored, self.apply_after_gets.saturating_sub(1)));
            }
        }
        Ok(())
    }

    async fn read_interrupt(&self, _timeout: Duration) -> Result<Vec<u8>, TransportError> {
        Err(TransportError::Unsupported)
    }

    fn identity(&self) -> &DeviceIdentity {
        &self.identity
    }
}
