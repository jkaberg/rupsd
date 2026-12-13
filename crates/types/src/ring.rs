//! Transaction ring buffer: the last N driver
//! transfers, kept for the dump on `Lost`. Driver-agnostic: `op` and
//! `detail` are short texts the driver writes; the ring never parses them.
use core::fmt;
use core::time::Duration;
use std::collections::VecDeque;

use crate::time::BootTime;

/// How a transfer ended: fine, or a short error class name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RingOutcome {
    Ok,
    Err(&'static str),
}

impl fmt::Display for RingOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ok => f.write_str("ok"),
            Self::Err(class) => f.write_str(class),
        }
    }
}

/// One transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RingEntry {
    /// Start of the transfer, since the connection's epoch.
    pub at: BootTime,
    pub op: String,
    pub detail: String,
    pub outcome: RingOutcome,
    pub duration: Duration,
}

/// A bounded log of the most recent entries, oldest first.
#[derive(Debug, Clone)]
pub struct TransactionRing {
    cap: usize,
    entries: VecDeque<RingEntry>,
}

impl TransactionRing {
    /// `diagnostics.ring_size`; a capacity of zero is read as one.
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            cap,
            entries: VecDeque::with_capacity(cap.min(4096)),
        }
    }

    pub fn push(&mut self, e: RingEntry) {
        while self.entries.len() >= self.cap {
            self.entries.pop_front();
        }
        self.entries.push_back(e);
    }

    /// Change the newest entry's outcome from `from` to `to`.
    pub fn relabel_last(&mut self, from: RingOutcome, to: RingOutcome) {
        if let Some(e) = self.entries.back_mut()
            && e.outcome == from
        {
            e.outcome = to;
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.cap
    }

    pub fn entries(&self) -> impl Iterator<Item = &RingEntry> {
        self.entries.iter()
    }

    /// One line per entry: `+<ms since first> <op> <detail> <outcome>
    /// <duration ms>`.
    pub fn render(&self) -> String {
        use fmt::Write as _;
        let first = self.entries.front().map_or(Duration::ZERO, |e| e.at.0);
        let mut out = String::new();
        for e in &self.entries {
            let _ = writeln!(
                out,
                "+{} {} {} {} {}",
                e.at.0.saturating_sub(first).as_millis(),
                e.op,
                e.detail,
                e.outcome,
                e.duration.as_millis()
            );
        }
        out
    }
}
