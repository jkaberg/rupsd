//! The recording transport wrapper (SimBus/Script only, no USB).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use rupsd_driver_hid::descriptor::ReportKind;
use rupsd_driver_hid::fixture::HidFixture;
use rupsd_driver_hid::record::{Recorded, Recorder};
use rupsd_driver_hid::sim::{Fault, Script, SimBus, SimDevice};
use rupsd_driver_hid::transport::{HidTransport, Paced, PacedConfig};
use rupsd_types::RingOutcome;

fn fixture() -> HidFixture {
    let text = std::fs::read_to_string(format!(
        "{}/../../fixtures/powerwalker/06da-ffff-vi-1200-shl/replay.dump",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    HidFixture::parse(&text).unwrap()
}

async fn open() -> impl HidTransport {
    let bus = SimBus::new();
    bus.add("1-2", SimDevice::new(fixture(), Script::new()));
    bus.open("1-2").unwrap()
}

#[tokio::test(start_paused = true)]
async fn records_a_get_report_with_id_bytes_and_outcome() {
    let rec = Recorder::new(16);
    let t = Recorded::new(open().await, rec.clone());
    let got = t.get_report(ReportKind::Feature, 0x0b, 8).await;
    let bad = t.get_report(ReportKind::Feature, 0x7f, 8).await;
    assert!(bad.is_err());
    let e = rec.entries();
    assert_eq!(e.len(), 2);
    assert_eq!(e[0].op, "get");
    assert!(e[0].detail.contains("Feature id=0x0b"), "{}", e[0].detail);
    let bytes = got.unwrap();
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    assert!(e[0].detail.contains(&hex), "{}", e[0].detail);
    assert_eq!(e[0].outcome, rupsd_types::RingOutcome::Ok);
    assert_ne!(e[1].outcome, rupsd_types::RingOutcome::Ok);
    assert_eq!(rec.dump().lines().count(), 2);
}

#[tokio::test(start_paused = true)]
async fn capacity_comes_from_the_recorder() {
    let rec = Recorder::new(16);
    let t = Recorded::new(open().await, rec.clone());
    for _ in 0..40 {
        let _ = t.get_report(ReportKind::Feature, 0x0b, 8).await;
    }
    assert_eq!(rec.entries().len(), 16);
}

fn wedged() -> impl HidTransport {
    let bus = SimBus::new();
    let script = Script::new().with(Fault::Wedge {
        at: core::time::Duration::ZERO,
    });
    bus.add("1-2", SimDevice::new(fixture(), script));
    bus.open("1-2").unwrap()
}

#[tokio::test(start_paused = true)]
async fn the_paced_attempt_timeout_is_recorded_as_timeout() {
    let rec = Recorder::new(16);
    let p = Paced::new(
        Recorded::new(wedged(), rec.clone()),
        PacedConfig {
            pacing: core::time::Duration::ZERO,
            timeout: core::time::Duration::from_millis(100),
            retries: 1,
        },
    );
    assert!(p.get_report(ReportKind::Feature, 0x0b, 8).await.is_err());
    let e = rec.entries();
    assert_eq!(e.len(), 2, "one entry per attempt");
    assert!(e.iter().all(|e| e.outcome == RingOutcome::Err("timeout")));
}

#[tokio::test(start_paused = true)]
async fn a_dropped_caller_is_cancelled_not_timeout() {
    let rec = Recorder::new(16);
    let t = Recorded::new(wedged(), rec.clone());
    let r = tokio::time::timeout(
        core::time::Duration::from_millis(50),
        t.get_report(ReportKind::Feature, 0x0b, 8),
    )
    .await;
    assert!(r.is_err());
    let e = rec.entries();
    assert_eq!(e.len(), 1);
    assert_eq!(e[0].outcome, RingOutcome::Err("cancelled"));
}

#[tokio::test(start_paused = true)]
async fn idle_interrupt_waits_are_not_recorded() {
    let rec = Recorder::new(16);
    let t = Recorded::new(open().await, rec.clone());
    let _ = t
        .read_interrupt(core::time::Duration::from_millis(10))
        .await;
    // The sim has no interrupt endpoint: Unsupported is an error, kept;
    // a plain Timeout would not be.
    assert!(
        rec.entries()
            .iter()
            .all(|e| e.outcome != RingOutcome::Err("timeout"))
    );
}
