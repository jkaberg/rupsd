//! `dump` over the control socket: routes a device name to its worker
//!. The worker reads the device between its
//! status reads; this side keeps one dump per device at a time and adds
//! the redacted host summary.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rupsd_driver_hid::dump::{HostSummary, host_comments};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::control::ErrorCode;
use crate::worker::DumpRequest;

/// What the worker may spend on one dump; under the socket's 30 s so the
/// worker's own `Timeout` answer arrives before the server gives up.
pub const WORKER_BUDGET: Duration = Duration::from_secs(25);

struct Entry {
    tx: mpsc::Sender<DumpRequest>,
    /// Set while a dump of this device is in flight.
    busy: Arc<AtomicBool>,
    profile: Option<String>,
}

/// The workers' request channels by device name.
pub struct DumpHub {
    host: HostSummary,
    entries: Mutex<BTreeMap<String, Entry>>,
}

/// Clears the in-flight flag when the dump ends or is dropped.
struct InFlight(Arc<AtomicBool>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl DumpHub {
    /// `host` is what every dump reports about this machine; its
    /// `node_id` stands in for the hostname.
    pub fn new(host: HostSummary) -> Arc<Self> {
        Arc::new(Self {
            host,
            entries: Mutex::default(),
        })
    }

    /// A worker named `name` takes requests on `tx`. A new worker of the
    /// same name replaces the old one; a stopped worker's entry stays
    /// and answers with a device error.
    pub fn register(&self, name: &str, tx: mpsc::Sender<DumpRequest>, profile: Option<String>) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                name.to_owned(),
                Entry {
                    tx,
                    busy: Arc::default(),
                    profile,
                },
            );
    }

    /// The device is gone (removed): `dump` of `name` is `no_such_device`.
    pub fn remove(&self, name: &str) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(name);
    }

    /// The result of the `dump` op: `fixture`, the
    /// redacted `host` summary and the matched `profile`.
    pub async fn dump(&self, name: &str) -> Result<Value, (ErrorCode, String)> {
        let (tx, busy, profile) = {
            let g = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(e) = g.get(name) else {
                return Err((ErrorCode::NoSuchDevice, format!("no device named {name}")));
            };
            (e.tx.clone(), e.busy.clone(), e.profile.clone())
        };
        if busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err((
                ErrorCode::Busy,
                format!("a dump of {name} is already running"),
            ));
        }
        let _in_flight = InFlight(busy);
        let (reply, answer) = oneshot::channel();
        match tx.try_send(DumpRequest {
            budget: WORKER_BUDGET,
            reply,
        }) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                return Err((ErrorCode::Busy, format!("{name} is busy with a dump")));
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                return Err((
                    ErrorCode::Internal,
                    format!("device error: {name} has no running worker"),
                ));
            }
        }
        let text = match answer.await {
            Ok(Ok(t)) => t,
            Ok(Err(e)) => return Err((ErrorCode::Internal, format!("device error: {e}"))),
            Err(_) => {
                return Err((
                    ErrorCode::Internal,
                    format!("device error: the worker of {name} stopped before it answered"),
                ));
            }
        };
        Ok(json!({
            "fixture": with_host_comments(&text, &self.host, profile.as_deref()),
            "host": {
                "node_id": self.host.node_id,
                "kernel": self.host.kernel,
                "distro": self.host.distro,
                "rupsd_version": self.host.rupsd_version,
            },
            "profile": profile,
        }))
    }
}

/// The fixture with the `# host` comment lines after its two header
/// lines, as `rupsd dump` writes them.
fn with_host_comments(text: &str, host: &HostSummary, profile: Option<&str>) -> String {
    let at = text
        .match_indices('\n')
        .nth(1)
        .map_or(text.len(), |(i, _)| i + 1);
    let mut out = String::with_capacity(text.len() + 160);
    out.push_str(&text[..at]);
    for c in host_comments(host, profile) {
        out.push_str(&c);
        out.push('\n');
    }
    out.push_str(&text[at..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rupsd_driver_hid::fixture::HidFixture;
    use rupsd_types::{DriverError, ErrorClass};

    fn host() -> HostSummary {
        HostSummary {
            kernel: "6.8.0-test".into(),
            distro: "debian".into(),
            rupsd_version: "0.1.0".into(),
            node_id: "node".into(),
        }
    }

    const TEXT: &str = "rupsd-dump v1\ndriver hid\nusb 06da:ffff\nDESC 1 bytes\n05\n";

    fn hub_with(name: &str) -> (Arc<DumpHub>, mpsc::Receiver<DumpRequest>) {
        let hub = DumpHub::new(host());
        let (tx, rx) = mpsc::channel(1);
        hub.register(name, tx, Some("ppc".into()));
        (hub, rx)
    }

    /// The next request; a test that never gets one fails, not hangs.
    async fn recv(rx: &mut mpsc::Receiver<DumpRequest>) -> DumpRequest {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("no request reached the worker")
            .expect("hub dropped")
    }

    fn code(r: Result<Value, (ErrorCode, String)>) -> (ErrorCode, String) {
        r.unwrap_err()
    }

    #[tokio::test]
    async fn an_unknown_device_is_no_such_device() {
        let (hub, _rx) = hub_with("ups");
        let (c, m) = code(hub.dump("other").await);
        assert_eq!(c, ErrorCode::NoSuchDevice);
        assert!(m.contains("other"), "{m}");
    }

    #[tokio::test]
    async fn the_result_has_the_fixture_with_host_comments_and_the_summary() {
        let (hub, mut rx) = hub_with("ups");
        let asked = tokio::spawn({
            let hub = hub.clone();
            async move { hub.dump("ups").await }
        });
        let req = recv(&mut rx).await;
        assert_eq!(req.budget, WORKER_BUDGET);
        req.reply.send(Ok(TEXT.into())).unwrap();
        let v = asked.await.unwrap().unwrap();
        let text = v["fixture"].as_str().unwrap();
        assert!(
            text.starts_with("rupsd-dump v1\ndriver hid\n# host node node\n"),
            "{text}"
        );
        assert!(text.contains("# host kernel 6.8.0-test\n"), "{text}");
        assert!(text.contains("# host profile ppc\n"), "{text}");
        assert!(text.contains("usb 06da:ffff\n"));
        assert_eq!(v["host"]["kernel"], json!("6.8.0-test"));
        assert_eq!(v["host"]["node_id"], json!("node"));
        assert_eq!(v["profile"], json!("ppc"));
        // The host summary keeps the redaction: no hostname field.
        assert!(v["host"].get("hostname").is_none());
        // A real fixture still parses with the comments in.
        let real = TEXT.replace("DESC 1 bytes\n05\n", "");
        assert!(HidFixture::parse(&real).is_ok());
    }

    #[tokio::test]
    async fn a_second_dump_of_one_device_is_busy_until_the_first_ends() {
        let (hub, mut rx) = hub_with("ups");
        let first = tokio::spawn({
            let hub = hub.clone();
            async move { hub.dump("ups").await }
        });
        let req = recv(&mut rx).await;
        let (c, _) = code(hub.dump("ups").await);
        assert_eq!(c, ErrorCode::Busy);
        req.reply.send(Ok(TEXT.into())).unwrap();
        first.await.unwrap().unwrap();
        let again = tokio::spawn({
            let hub = hub.clone();
            async move { hub.dump("ups").await }
        });
        recv(&mut rx).await.reply.send(Ok(TEXT.into())).unwrap();
        again.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn another_device_is_not_blocked_by_a_running_dump() {
        let (hub, mut rx) = hub_with("ups");
        let (tx2, mut rx2) = mpsc::channel(1);
        hub.register("ups2", tx2, None);
        let first = tokio::spawn({
            let hub = hub.clone();
            async move { hub.dump("ups").await }
        });
        recv(&mut rx).await;
        let second = tokio::spawn({
            let hub = hub.clone();
            async move { hub.dump("ups2").await }
        });
        rx2.recv()
            .await
            .unwrap()
            .reply
            .send(Ok(TEXT.into()))
            .unwrap();
        let v = second.await.unwrap().unwrap();
        assert_eq!(v["profile"], Value::Null);
        first.abort();
    }

    #[tokio::test]
    async fn a_dropped_dump_frees_the_device() {
        let (hub, mut rx) = hub_with("ups");
        let first = tokio::spawn({
            let hub = hub.clone();
            async move { hub.dump("ups").await }
        });
        let req = recv(&mut rx).await;
        first.abort();
        let _ = first.await;
        drop(req);
        let again = tokio::spawn({
            let hub = hub.clone();
            async move { hub.dump("ups").await }
        });
        recv(&mut rx).await.reply.send(Ok(TEXT.into())).unwrap();
        again.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_device_error_is_internal_with_the_driver_detail() {
        let (hub, mut rx) = hub_with("ups");
        let asked = tokio::spawn({
            let hub = hub.clone();
            async move { hub.dump("ups").await }
        });
        recv(&mut rx)
            .await
            .reply
            .send(Err(DriverError {
                class: ErrorClass::Busy,
                detail: "the device is recovering, not readable".into(),
            }))
            .unwrap();
        let (c, m) = code(asked.await.unwrap());
        assert_eq!(c, ErrorCode::Internal);
        assert!(m.starts_with("device error: "), "{m}");
        assert!(m.contains("recovering"), "{m}");
    }

    #[tokio::test]
    async fn a_removed_device_is_no_such_device() {
        let (hub, _rx) = hub_with("ups");
        hub.remove("ups");
        let (c, _) = code(hub.dump("ups").await);
        assert_eq!(c, ErrorCode::NoSuchDevice);
        // Removing twice, or a name never there, is harmless.
        hub.remove("ups");
        hub.remove("other");
    }

    #[tokio::test]
    async fn a_stopped_worker_is_a_device_error() {
        let (hub, rx) = hub_with("ups");
        drop(rx);
        let (c, m) = code(hub.dump("ups").await);
        assert_eq!(c, ErrorCode::Internal);
        assert!(m.starts_with("device error: "), "{m}");
    }
}
