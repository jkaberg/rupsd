//! Async transport trait, pacing/timeout/retry wrapper, replay timing.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use core::time::Duration;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use rupsd_driver_hid::descriptor::{ReportKind, parse};
use rupsd_driver_hid::fixture::HidFixture;
use rupsd_driver_hid::readout::read_all_async;
use rupsd_driver_hid::replay::{DeviceIdentity, ReplayTransport, TransportError};
use rupsd_driver_hid::transport::{HidTransport, Paced, PacedConfig};
use rupsd_types::{BootTime, DriverError, ErrorClass};
use tokio::time::Instant;

const MS: fn(u64) -> Duration = Duration::from_millis;

type Step = Option<Result<Vec<u8>, TransportError>>;

/// Scripted inner transport: pops results; `None` entries never answer.
struct Script {
    results: Mutex<Vec<Step>>,
    calls: AtomicUsize,
    times: Mutex<Vec<Instant>>,
    id: DeviceIdentity,
}

impl Script {
    fn new(results: Vec<Step>) -> Self {
        Self {
            results: Mutex::new(results),
            calls: AtomicUsize::new(0),
            times: Mutex::new(Vec::new()),
            id: DeviceIdentity::default(),
        }
    }
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl HidTransport for Script {
    fn report_descriptor(&self) -> &[u8] {
        &[]
    }
    fn get_report(
        &self,
        _kind: ReportKind,
        _id: u8,
        _len: usize,
    ) -> impl Future<Output = Result<Vec<u8>, TransportError>> + Send {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.times.lock().unwrap().push(Instant::now());
        let next = {
            let mut r = self.results.lock().unwrap();
            if r.is_empty() {
                Some(Ok(vec![1]))
            } else {
                r.remove(0)
            }
        };
        async move {
            match next {
                Some(r) => r,
                None => std::future::pending().await,
            }
        }
    }
    async fn set_report(
        &self,
        _kind: ReportKind,
        _id: u8,
        _data: &[u8],
    ) -> Result<(), TransportError> {
        Ok(())
    }
    async fn read_interrupt(&self, _timeout: Duration) -> Result<Vec<u8>, TransportError> {
        Err(TransportError::Unsupported)
    }
    fn identity(&self) -> &DeviceIdentity {
        &self.id
    }
}

fn cfg(pacing: u64, timeout: u64, retries: u32) -> PacedConfig {
    PacedConfig {
        pacing: MS(pacing),
        timeout: MS(timeout),
        retries,
    }
}

async fn get<T: HidTransport>(t: &T) -> Result<Vec<u8>, TransportError> {
    t.get_report(ReportKind::Feature, 1, 8).await
}

#[tokio::test(start_paused = true)]
async fn pacing_spaces_requests() {
    let p = Paced::new(Script::new(vec![]), cfg(50, 1000, 0));
    let t0 = Instant::now();
    for _ in 0..3 {
        get(&p).await.unwrap();
    }
    let times = p.inner().times.lock().unwrap().clone();
    assert_eq!(times.len(), 3);
    assert!(times[1] - times[0] >= MS(50));
    assert!(times[2] - times[1] >= MS(50));
    assert!(Instant::now() - t0 >= MS(100));
}

#[tokio::test(start_paused = true)]
async fn timeout_is_retried_then_reported() {
    let p = Paced::new(Script::new(vec![None, None, None]), cfg(0, 3000, 2));
    let t0 = Instant::now();
    assert_eq!(get(&p).await, Err(TransportError::Timeout));
    assert_eq!(p.inner().calls(), 3);
    assert_eq!(Instant::now() - t0, MS(9000));
}

#[tokio::test(start_paused = true)]
async fn timeout_total_includes_pacing_between_attempts() {
    let p = Paced::new(Script::new(vec![None, None]), cfg(50, 1000, 1));
    let t0 = Instant::now();
    assert_eq!(get(&p).await, Err(TransportError::Timeout));
    assert_eq!(p.inner().calls(), 2);
    assert_eq!(Instant::now() - t0, MS(1000 * 2 + 50));
}

#[tokio::test(start_paused = true)]
async fn dropped_request_still_paces_the_next() {
    let p = Paced::new(Script::new(vec![None]), cfg(50, 10_000, 0));
    let r = tokio::time::timeout(MS(10), get(&p)).await;
    assert!(r.is_err());
    let dropped_at = Instant::now();
    get(&p).await.unwrap();
    let times = p.inner().times.lock().unwrap().clone();
    assert_eq!(times.len(), 2);
    assert!(
        times[1] - dropped_at >= MS(50),
        "{:?}",
        times[1] - dropped_at
    );
}

#[tokio::test(start_paused = true)]
async fn concurrent_tasks_are_serialised_and_spaced() {
    let p = std::sync::Arc::new(Paced::new(Script::new(vec![]), cfg(50, 1000, 0)));
    let mut hs = Vec::new();
    for _ in 0..3 {
        let p = p.clone();
        hs.push(tokio::spawn(async move { get(&*p).await.unwrap() }));
    }
    for h in hs {
        h.await.unwrap();
    }
    let times = p.inner().times.lock().unwrap().clone();
    assert_eq!(times.len(), 3);
    assert!(times[1] - times[0] >= MS(50));
    assert!(times[2] - times[1] >= MS(50));
}

#[tokio::test(start_paused = true)]
async fn set_report_is_paced() {
    let p = Paced::new(Script::new(vec![]), cfg(50, 1000, 0));
    get(&p).await.unwrap();
    let t0 = Instant::now();
    HidTransport::set_report(&p, ReportKind::Feature, 1, &[1])
        .await
        .unwrap();
    assert!(Instant::now() - t0 >= MS(50));
}

#[tokio::test(start_paused = true)]
async fn retry_recovers_after_timeout_and_stall() {
    let p = Paced::new(
        Script::new(vec![
            None,
            Some(Err(TransportError::Stall)),
            Some(Ok(vec![7])),
        ]),
        cfg(0, 100, 2),
    );
    assert_eq!(get(&p).await, Ok(vec![7]));
    assert_eq!(p.inner().calls(), 3);
}

#[tokio::test(start_paused = true)]
async fn gone_and_access_are_never_retried() {
    for e in [
        TransportError::Gone,
        TransportError::Access,
        TransportError::Busy,
    ] {
        let p = Paced::new(
            Script::new(vec![Some(Err(e)), Some(Ok(vec![1]))]),
            cfg(0, 100, 3),
        );
        assert_eq!(get(&p).await, Err(e));
        assert_eq!(p.inner().calls(), 1, "{e:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn stall_is_retried_up_to_the_limit() {
    let p = Paced::new(
        Script::new(vec![Some(Err(TransportError::Stall)); 5]),
        cfg(0, 100, 1),
    );
    assert_eq!(get(&p).await, Err(TransportError::Stall));
    assert_eq!(p.inner().calls(), 2);
}

async fn get6<T: HidTransport>(t: &T) -> Result<Vec<u8>, TransportError> {
    t.get_report(ReportKind::Feature, 6, 8).await
}

fn timed_fixture() -> HidFixture {
    let mut fx = HidFixture::default();
    fx.feature.insert(6, vec![6, 1, 2]);
    fx.timed.push((0, ReportKind::Feature, 6));
    fx.timed.push((800, ReportKind::Feature, 6));
    fx.timed.push((1600, ReportKind::Feature, 6));
    fx
}

#[tokio::test(start_paused = true)]
async fn replay_time_lines_delay_reads() {
    let t = ReplayTransport::new(timed_fixture());
    let t0 = Instant::now();
    for want in [0, 800, 1600] {
        get6(&t).await.unwrap();
        assert_eq!(Instant::now() - t0, MS(want));
    }
    // Schedule exhausted: no further delay.
    get6(&t).await.unwrap();
    assert_eq!(Instant::now() - t0, MS(1600));
}

#[tokio::test(start_paused = true)]
async fn replay_is_read_only_and_has_no_interrupt() {
    let t = ReplayTransport::new(timed_fixture());
    assert_eq!(
        HidTransport::set_report(&t, ReportKind::Feature, 6, &[1]).await,
        Err(TransportError::ReadOnly)
    );
    assert_eq!(
        HidTransport::read_interrupt(&t, MS(10)).await,
        Err(TransportError::Unsupported)
    );
    assert_eq!(TransportError::ReadOnly.to_string(), "read-only replay");
}

#[test]
fn error_class_mapping_table() {
    let cases = [
        (
            TransportError::Gone,
            ErrorClass::Gone,
            "device left the bus",
        ),
        (TransportError::Busy, ErrorClass::Busy, "interface busy"),
        (
            TransportError::Access,
            ErrorClass::Access,
            "permission denied",
        ),
        (
            TransportError::Timeout,
            ErrorClass::Timeout,
            "request timed out",
        ),
        (TransportError::Stall, ErrorClass::Protocol, "USB stall"),
        (TransportError::ShortRead, ErrorClass::BadData, "short read"),
    ];
    for (e, class, detail) in cases {
        let d = DriverError::from(e);
        assert_eq!((d.class, d.detail.as_str()), (class, detail), "{e:?}");
    }
    let d = DriverError::from(TransportError::NoSuchReport {
        kind: ReportKind::Feature,
        id: 9,
    });
    assert_eq!(d.class, ErrorClass::Protocol);
    assert_eq!(d.detail, "unexpected report");
    for e in [TransportError::Unsupported, TransportError::ReadOnly] {
        assert_eq!(DriverError::from(e).class, ErrorClass::Config, "{e:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn ppc_readout_through_paced_replay_gives_34_values() {
    let text = std::fs::read_to_string(format!(
        "{}/../../fixtures/powerwalker/06da-ffff-vi-1200-shl/replay.dump",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    let fx = HidFixture::parse(&text).unwrap();
    let desc = parse(&fx.descriptor).unwrap();
    let p = Paced::new(ReplayTransport::new(fx), cfg(50, 3000, 1));
    let r = read_all_async(&desc, &p, &[], &[], BootTime(Duration::from_secs(1))).await;
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(r.fields.len(), 34);
    assert!(r.unknown_reports.is_empty());
}

#[tokio::test(start_paused = true)]
async fn probed_undeclared_ids_become_unknown_reports() {
    let desc = parse(&[
        0x06, 0x00, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x85, 0x01, 0x09, 0x02, 0x15, 0x00, 0x26, 0xFF,
        0x00, 0x75, 0x08, 0x95, 0x01, 0xB1, 0x02, 0xC0,
    ])
    .unwrap();
    let mut fx = HidFixture::default();
    fx.feature.insert(1, vec![1, 5]);
    fx.feature.insert(9, vec![9, 1, 2]);
    let t = ReplayTransport::new(fx);
    let at = BootTime(Duration::from_secs(1));
    let none = read_all_async(&desc, &t, &[], &[], at).await;
    assert!(none.unknown_reports.is_empty());
    let probe = [(ReportKind::Feature, 9), (ReportKind::Feature, 77)];
    let r = read_all_async(&desc, &t, &[], &probe, at).await;
    assert_eq!(r.unknown_reports.len(), 1);
    assert_eq!(r.unknown_reports[&(ReportKind::Feature, 9)], vec![9, 1, 2]);
}
