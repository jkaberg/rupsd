//! sd_notify without a crate: one datagram to `NOTIFY_SOCKET`.

use std::time::Duration;

/// `WATCHDOG_USEC` as a period; unset, empty, non-numeric or zero is none.
pub fn parse_watchdog_usec(value: Option<&str>) -> Option<Duration> {
    let usec: u64 = value?.trim().parse().ok()?;
    (usec > 0).then(|| Duration::from_micros(usec))
}
