//! The `hid` driver and connection on SimBus (no real USB).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::sync::Arc;

use futures_core::Stream;
use rupsd_driver_hid::descriptor::ReportKind;
use rupsd_driver_hid::discover::UsbBus;
use rupsd_driver_hid::driver::{HidDriver, HidSettings};
use rupsd_driver_hid::fixture::HidFixture;
use rupsd_driver_hid::replay::TransportError;
use rupsd_driver_hid::sim::{Fault, Listing, Script, SimBus, SimDevice, SimTransport};
use rupsd_types::{
    Connection, DeviceKey, DiscoverEvent, Driver, DriverError, DumpStep, ErrorClass, FieldPath,
    RAW_IDENTITY_MANUFACTURER, RAW_IDENTITY_PRODUCT, RAW_IDENTITY_SERIAL, RawValue, Recovery,
};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep};

const S: fn(u64) -> Duration = Duration::from_secs;
const PORT: &str = "1-5";

fn ppc(faults: &[Fault]) -> SimDevice {
    let text = std::fs::read_to_string(format!(
        "{}/../../fixtures/powerwalker/06da-ffff-vi-1200-shl/replay.dump",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    let mut script = Script::new();
    for f in faults {
        script = script.with(*f);
    }
    SimDevice::new(HidFixture::parse(&text).unwrap(), script)
}

fn key() -> DeviceKey {
    DeviceKey(format!("hid:06da:ffff@{PORT}"))
}

fn rig(faults: &[Fault]) -> (SimBus, HidDriver<SimBus>) {
    let bus = SimBus::new();
    bus.add(PORT, ppc(faults));
    let driver = HidDriver::new(bus.clone(), HidSettings::default(), |_, _| true);
    (bus, driver)
}

#[tokio::test(start_paused = true)]
async fn discover_reports_the_add_with_the_hid_key() {
    let bus = SimBus::new();
    let driver = HidDriver::new(bus.clone(), HidSettings::default(), |_, _| true);
    let mut ev = Box::pin(driver.discover());
    sleep(S(1)).await;
    bus.add(PORT, ppc(&[]));
    let first = core::future::poll_fn(|cx| ev.as_mut().poll_next(cx)).await;
    assert!(matches!(first, Some(DiscoverEvent::Added { key: k, .. }) if k == key()));
}

#[tokio::test(start_paused = true)]
async fn claim_reads_status_once_within_the_deadline_and_beats_q2() {
    let (bus, driver) = rig(&[Fault::DropUnlessRead {
        after: Duration::from_millis(13_700),
    }]);
    let t0 = Instant::now();
    let _conn = driver.open(&key()).await.unwrap();
    assert!(t0.elapsed() <= S(2));
    assert_eq!(bus.reads(PORT), 1, "exactly one status read");
    sleep(S(60)).await;
    assert_eq!(bus.enumerations(PORT), 1, "no second drop");
}

#[tokio::test(start_paused = true)]
async fn identity_status_and_full_read() {
    let (_bus, driver) = rig(&[]);
    let mut conn = driver.open(&key()).await.unwrap();
    let id = conn.identity().clone();
    assert_eq!(id.physical_key, key());
    assert_eq!(&*id.auto_name, "ups_1_5");
    let m = |k: &str| id.matching_keys.get(k).cloned();
    assert_eq!(m("hid.vid").as_deref(), Some("1754"));
    assert_eq!(m("hid.pid").as_deref(), Some("65535"));
    assert_eq!(m("hid.port").as_deref(), Some(PORT));
    assert!(m("hid.descriptor_sha256").is_some());

    let ac = FieldPath("UPS.PowerSummary.PresentStatus.ACPresent".into());
    let status = conn.read_status(S(2)).await.unwrap();
    assert!(status.fields.contains_key(&ac));
    let all = conn.read_all(S(10)).await.unwrap();
    assert!(all.fields.len() > status.fields.len());
    assert!(!conn.catalogue().fields.is_empty());

    let w = conn.write(&ac, RawValue::Int(0)).await.unwrap_err();
    assert_eq!(w.class, ErrorClass::Config);
}

#[tokio::test(start_paused = true)]
async fn each_error_class_has_its_own_detail() {
    // Gone: nothing on the port.
    let (bus, driver) = rig(&[]);
    bus.remove(PORT);
    let e = driver.open(&key()).await.err().unwrap();
    assert_eq!(
        (e.class, e.detail.as_str()),
        (ErrorClass::Gone, "device left the bus")
    );

    // Timeout: a hung claim names the deadline.
    let (_b, driver) = rig(&[Fault::Timeouts {
        at: Duration::ZERO,
        count: 99,
    }]);
    let e = driver.open(&key()).await.err().unwrap();
    assert_eq!(e.class, ErrorClass::Timeout);
    assert!(e.detail.contains("claim deadline"), "{}", e.detail);

    // Stall -> Protocol (retries off so the stall surfaces).
    let bus = SimBus::new();
    bus.add(
        PORT,
        ppc(&[Fault::Stall {
            at: Duration::ZERO,
            count: 99,
        }]),
    );
    let s = HidSettings {
        retries: 0,
        ..HidSettings::default()
    };
    let e = HidDriver::new(bus, s, |_, _| true)
        .open(&key())
        .await
        .err()
        .unwrap();
    assert_eq!(
        (e.class, e.detail.as_str()),
        (ErrorClass::Protocol, "USB stall")
    );

    // Busy and Access.
    for (err, class, detail) in [
        (TransportError::Busy, ErrorClass::Busy, "interface busy"),
        (
            TransportError::Access,
            ErrorClass::Access,
            "permission denied",
        ),
    ] {
        let bus = SimBus::new();
        bus.add(PORT, ppc(&[]));
        let d = HidDriver::new(FailBus(bus, err), HidSettings::default(), |_, _| true);
        let e = d.open(&key()).await.err().unwrap();
        assert_eq!((e.class, e.detail.as_str()), (class, detail));
    }
}

#[derive(Clone)]
struct FailBus(SimBus, TransportError);

impl UsbBus for FailBus {
    type Transport = SimTransport;

    async fn list(&self) -> Option<Vec<Listing>> {
        UsbBus::list(&self.0).await
    }

    fn hotplug(&self) -> mpsc::Receiver<()> {
        self.0.hotplug()
    }

    async fn open(
        &self,
        _port: &str,
        _usb: (u16, u16),
        _timeout: Duration,
    ) -> Result<SimTransport, TransportError> {
        Err(self.1)
    }

    async fn reset(&self, port: &str, _usb: (u16, u16)) -> Result<(), TransportError> {
        self.0.reset(port)
    }
}

/// A bus whose `open` and `list` can be made to fail from the test.
#[derive(Clone, Default)]
struct Gate {
    sim: SimBus,
    open_fails: Arc<AtomicBool>,
    list_fails: Arc<AtomicBool>,
}

impl UsbBus for Gate {
    type Transport = SimTransport;

    async fn list(&self) -> Option<Vec<Listing>> {
        if self.list_fails.load(Ordering::SeqCst) {
            None
        } else {
            Some(self.sim.list())
        }
    }

    fn hotplug(&self) -> mpsc::Receiver<()> {
        self.sim.hotplug()
    }

    async fn open(
        &self,
        port: &str,
        _usb: (u16, u16),
        _timeout: Duration,
    ) -> Result<SimTransport, TransportError> {
        if self.open_fails.load(Ordering::SeqCst) {
            Err(TransportError::Timeout)
        } else {
            self.sim.open(port)
        }
    }

    async fn reset(&self, port: &str, _usb: (u16, u16)) -> Result<(), TransportError> {
        self.sim.reset(port)
    }
}

fn gate_rig(settings: HidSettings) -> (Gate, HidDriver<Gate>) {
    let g = Gate::default();
    g.sim.add(PORT, ppc(&[]));
    let d = HidDriver::new(g.clone(), settings, |_, _| true);
    (g, d)
}

#[tokio::test(start_paused = true)]
async fn the_reset_cap_survives_dropping_and_reopening_the_connection() {
    let (g, driver) = gate_rig(HidSettings::default());
    let mut conn = driver.open(&key()).await.unwrap();
    g.open_fails.store(true, Ordering::SeqCst);
    assert!(matches!(
        conn.recover().await,
        Recovery::NeedsIntervention { .. }
    ));
    assert_eq!(g.sim.resets(PORT), 3);
    drop(conn);
    sleep(S(5)).await; // the last reset's re-enumeration
    g.open_fails.store(false, Ordering::SeqCst);
    let mut conn = driver.open(&key()).await.unwrap();
    g.open_fails.store(true, Ordering::SeqCst);
    assert!(matches!(
        conn.recover().await,
        Recovery::NeedsIntervention { .. }
    ));
    assert_eq!(g.sim.resets(PORT), 3, "the hourly cap still holds");
}

#[tokio::test(start_paused = true)]
async fn recover_on_a_healthy_device_releases_the_old_handle_and_reopens() {
    let (bus, driver) = rig(&[]);
    let mut conn = driver.open(&key()).await.unwrap();
    assert_eq!(conn.recover().await, Recovery::Reopened);
    assert_eq!(bus.resets(PORT), 0);
    assert!(conn.read_status(S(2)).await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn recover_resets_the_current_instance_not_the_dead_handle() {
    let (g, driver) = gate_rig(HidSettings::default());
    let mut conn = driver.open(&key()).await.unwrap();
    g.sim.replug(PORT); // our handle is now dead
    g.open_fails.store(true, Ordering::SeqCst);
    let task = tokio::spawn(async move { conn.recover().await });
    sleep(S(40)).await;
    assert_eq!(g.sim.resets(PORT), 1, "reset reached the live instance");
    g.open_fails.store(false, Ordering::SeqCst);
    assert_eq!(task.await.unwrap(), Recovery::Reopened);
}

#[tokio::test(start_paused = true)]
async fn a_failed_listing_never_triggers_a_reset() {
    let (g, driver) = gate_rig(HidSettings::default());
    let mut conn = driver.open(&key()).await.unwrap();
    g.open_fails.store(true, Ordering::SeqCst);
    g.list_fails.store(true, Ordering::SeqCst);
    let task = tokio::spawn(async move { conn.recover().await });
    sleep(S(300)).await;
    assert_eq!(g.sim.reset_attempts(PORT), 0, "no reset while blind");
    assert!(!task.is_finished());
    g.list_fails.store(false, Ordering::SeqCst);
    sleep(S(300)).await;
    assert!(g.sim.resets(PORT) >= 1, "resets resume once listing works");
    g.open_fails.store(false, Ordering::SeqCst);
    // The cap (3 resets) is used up by then.
    assert!(matches!(
        task.await.unwrap(),
        Recovery::NeedsIntervention { .. }
    ));
}

#[tokio::test(start_paused = true)]
async fn matching_keys_follow_the_documented_rule() {
    let (_bus, driver) = rig(&[]);
    let conn = driver.open(&key()).await.unwrap();
    let k = &conn.identity().matching_keys;
    let m = |n: &str| k.get(n).map(String::as_str);
    assert_eq!(m("hid.vid"), Some("1754"));
    assert_eq!(m("hid.pid"), Some("65535"));
    assert_eq!(m("hid.bcd_device"), Some("3"));
    assert_eq!(m("hid.port"), Some(PORT));
    assert_eq!(m("hid.manufacturer"), Some("PPC"));
    assert_eq!(m("hid.product"), Some("Offline UPS"));
    assert_eq!(m("hid.serial"), Some("000000000   "));
    let sha = m("hid.descriptor_sha256").unwrap();
    assert_eq!(sha.len(), 64);
    assert!(sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    assert_eq!(conn.hid_identity().vid, 0x06da);
}

fn apc_driver() -> HidDriver<SimBus> {
    let text = std::fs::read_to_string(format!(
        "{}/../../fixtures/apc/051d-0002-bx2200mi/replay.dump",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    let bus = SimBus::new();
    bus.add(
        PORT,
        SimDevice::new(HidFixture::parse(&text).unwrap(), Script::new()),
    );
    HidDriver::new(bus, HidSettings::default(), |_, _| true)
}

#[tokio::test(start_paused = true)]
async fn read_status_covers_every_present_status_field() {
    let driver = apc_driver();
    let mut conn = driver
        .open(&DeviceKey(format!("hid:051d:0002@{PORT}")))
        .await
        .unwrap();
    let status = conn.read_status(S(2)).await.unwrap();
    let all = conn.read_all(S(10)).await.unwrap();
    let is_status =
        |p: &FieldPath| p.0.contains("PowerSummary.") && p.0.contains(".PresentStatus.");
    let want: Vec<_> = all.fields.keys().filter(|p| is_status(p)).collect();
    assert!(!want.is_empty());
    for p in want {
        assert!(status.fields.contains_key(p), "missing {}", p.0);
    }
}

#[tokio::test(start_paused = true)]
async fn the_claim_deadline_counts_from_the_add_event() {
    let slow = [Fault::SlowAnswers {
        from: Duration::ZERO,
        delay: Duration::from_millis(1500),
    }];
    // Opened at once, the 1.5 s read fits the 2 s deadline.
    let (_b, driver) = rig(&slow);
    assert!(driver.open(&key()).await.is_ok());
    // The add event came 1 s ago: only 1 s is left.
    let (_b, driver) = rig(&slow);
    let since = Instant::now();
    sleep(S(1)).await;
    let e = driver.open_since(&key(), since).await.err().unwrap();
    assert_eq!(e.class, ErrorClass::Timeout);
    // Long past the deadline: no attempt can pass.
    let (_b, driver) = rig(&[]);
    let since = Instant::now();
    sleep(S(3)).await;
    let e = driver.open_since(&key(), since).await.err().unwrap();
    assert_eq!(e.class, ErrorClass::Timeout);
}

#[tokio::test(start_paused = true)]
async fn off_bus_recover_is_gone_with_no_reset() {
    let (bus, driver) = rig(&[]);
    let mut conn = driver.open(&key()).await.unwrap();
    bus.remove(PORT);
    assert_eq!(conn.recover().await, Recovery::Gone);
    assert_eq!(bus.resets(PORT), 0);
}

fn wedged_rig(settings: HidSettings) -> (SimBus, HidDriver<SimBus>) {
    let bus = SimBus::new();
    bus.add(PORT, ppc(&[Fault::Wedge { at: S(10) }]));
    (bus.clone(), HidDriver::new(bus, settings, |_, _| true))
}

#[tokio::test(start_paused = true)]
async fn wedged_device_resets_are_backed_off_capped_then_intervention() {
    let (bus, driver) = wedged_rig(HidSettings::default());
    let mut conn = driver.open(&key()).await.unwrap();
    sleep(S(20)).await; // now wedged
    let b = bus.clone();
    let task = tokio::spawn(async move {
        let r = conn.recover().await;
        (conn, r)
    });
    let mut times = Vec::new();
    let t0 = Instant::now();
    while !task.is_finished() {
        sleep(Duration::from_millis(100)).await;
        while (times.len() as u64) < b.resets(PORT) {
            times.push(t0.elapsed());
        }
    }
    let (mut conn, r) = task.await.unwrap();
    assert_eq!(
        r,
        Recovery::NeedsIntervention {
            hint: "needs physical replug".into()
        }
    );
    assert_eq!(times.len(), 3, "hourly cap of 3");
    assert!(times[0] >= S(30));
    assert!(times[1] - times[0] >= S(60));
    assert!(times[2] - times[1] >= S(120));
    // Still wedged, budget used: no more resets.
    assert!(matches!(
        conn.recover().await,
        Recovery::NeedsIntervention { .. }
    ));
    assert_eq!(bus.resets(PORT), 3);
    // A physical replug clears it.
    bus.replug(PORT);
    assert_eq!(conn.recover().await, Recovery::Reopened);
    assert!(conn.read_status(S(2)).await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn reset_never_and_cap_zero_do_no_resets() {
    for s in [
        HidSettings {
            reset_enabled: false,
            ..HidSettings::default()
        },
        HidSettings {
            reset_max_per_hour: 0,
            ..HidSettings::default()
        },
    ] {
        let (bus, driver) = wedged_rig(s);
        let mut conn = driver.open(&key()).await.unwrap();
        sleep(S(20)).await;
        assert!(matches!(
            conn.recover().await,
            Recovery::NeedsIntervention { .. }
        ));
        assert_eq!(bus.resets(PORT), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn registered_keys_enforce_bounds() {
    use rupsd_model::settings::{KeyRegistry, Scope};
    let mut reg = KeyRegistry::core();
    reg.add_driver("hid", rupsd_driver_hid::driver::key_specs())
        .unwrap();
    let spec = |k: &str| reg.get(Scope::Device, k).unwrap();
    let err = spec("hid.claim_deadline")
        .parse(&serde_json::json!("30s"))
        .unwrap_err();
    assert!(err.contains("maximum"), "{err}");
    assert!(
        spec("hid.claim_deadline")
            .parse(&serde_json::json!("2s"))
            .is_ok()
    );
    assert!(
        spec("hid.reset_max_per_hour")
            .parse(&serde_json::json!(13))
            .is_err()
    );
    assert!(spec("hid.reset").parse(&serde_json::json!("never")).is_ok());
    assert!(reg.get(Scope::Host, "drivers.hid.rescan").is_some());
}

fn apc_device() -> SimDevice {
    let text = std::fs::read_to_string(format!(
        "{}/../../fixtures/apc/051d-0002-bx2200mi/replay.dump",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    SimDevice::new(HidFixture::parse(&text).unwrap(), Script::new())
}

#[tokio::test(start_paused = true)]
async fn concurrent_recovers_on_one_key_never_exceed_the_cap() {
    let (g, driver) = gate_rig(HidSettings {
        reset_max_per_hour: 1,
        ..HidSettings::default()
    });
    let mut a = driver.open(&key()).await.unwrap();
    g.sim.replug(PORT); // frees the port for a second handle
    sleep(S(5)).await;
    let mut b = driver.open(&key()).await.unwrap();
    g.open_fails.store(true, Ordering::SeqCst);
    // The loser may see the winner's reset gap (Gone) or the spent
    // budget (NeedsIntervention); either way no second reset.
    let _ = tokio::join!(a.recover(), b.recover());
    assert_eq!(g.sim.resets(PORT), 1, "cap of 1 shared by both");
}

#[tokio::test(start_paused = true)]
async fn reopen_refuses_a_different_device_on_the_port() {
    let (g, driver) = gate_rig(HidSettings::default());
    let mut conn = driver.open(&key()).await.unwrap();
    g.sim.remove(PORT);
    g.sim.add(PORT, apc_device());
    sleep(S(5)).await;
    // The listing fails, so only the claim-side check can catch it.
    g.list_fails.store(true, Ordering::SeqCst);
    let reads = g.sim.reads(PORT);
    assert_eq!(conn.recover().await, Recovery::Gone);
    assert_eq!(g.sim.reads(PORT), reads, "nothing was read from it");
    assert_eq!(g.sim.resets(PORT), 0);
    // The bus itself refuses too.
    assert_eq!(
        UsbBus::open(&g.sim, PORT, (0x06da, 0xffff), S(1))
            .await
            .err(),
        Some(TransportError::Gone)
    );
    assert_eq!(
        UsbBus::reset(&g.sim, PORT, (0x06da, 0xffff)).await,
        Err(TransportError::Gone)
    );
    assert_eq!(g.sim.resets(PORT), 0);
}

// ---- diagnostic dump ---------------------------------------

mod diagnostic {
    use super::*;
    use rupsd_driver_hid::dump::{DumpOptions, HostSummary, dump, known_ups};

    /// What `rupsd dump` reads from the same bus, without host comments.
    async fn direct(bus: &SimBus) -> HidFixture {
        let opts = DumpOptions {
            port: None,
            redact: true,
            host: HostSummary {
                kernel: "6.8".into(),
                distro: "debian".into(),
                rupsd_version: "0.1".into(),
                node_id: "node".into(),
            },
            timeout: S(1),
            pacing: Duration::ZERO,
            profiles: None,
        };
        let out = dump(bus, &opts, known_ups).await.unwrap();
        let mut fx = HidFixture::parse(&out.text).unwrap();
        fx.comments.clear();
        fx
    }

    /// Steps until the dump is done; the number of steps it took.
    async fn walk<C: Connection>(
        conn: &mut C,
        budget: Duration,
    ) -> Result<(String, u32), DriverError> {
        let mut n = 0;
        loop {
            n += 1;
            if let DumpStep::Done(t) = conn.diagnostic_step(budget).await? {
                return Ok((t, n));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_text_is_the_fixture_rupsd_dump_writes() {
        let (bus, driver) = rig(&[]);
        let want = direct(&bus).await;
        let mut conn = driver.open(&key()).await.unwrap();
        let (text, steps) = walk(&mut conn, S(30)).await.unwrap();
        assert!(text.starts_with("rupsd-dump v1\ndriver hid\n"), "{text}");
        let got = HidFixture::parse(&text).unwrap();
        assert_eq!(got, want);
        assert!(!got.feature.is_empty() && !got.descriptor.is_empty());
        assert!(steps > 1, "one report per step");
        // The device keeps answering status reads afterwards.
        conn.read_status(S(2)).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn status_reads_between_steps_do_not_disturb_the_walk() {
        let (bus, driver) = rig(&[]);
        let want = direct(&bus).await;
        let mut conn = driver.open(&key()).await.unwrap();
        let text = loop {
            conn.read_status(S(2)).await.unwrap();
            if let DumpStep::Done(t) = conn.diagnostic_step(S(300)).await.unwrap() {
                break t;
            }
        };
        assert_eq!(HidFixture::parse(&text).unwrap(), want);
    }

    #[tokio::test(start_paused = true)]
    async fn an_aborted_dump_starts_over() {
        let (_bus, driver) = rig(&[]);
        let mut conn = driver.open(&key()).await.unwrap();
        let (_, whole) = walk(&mut conn, S(30)).await.unwrap();
        assert_eq!(conn.diagnostic_step(S(30)).await.unwrap(), DumpStep::More);
        conn.diagnostic_abort();
        let (_, again) = walk(&mut conn, S(30)).await.unwrap();
        assert_eq!(again, whole, "no report carried over from the aborted walk");
    }

    #[tokio::test(start_paused = true)]
    async fn a_step_costs_one_attempt_with_its_pacing() {
        let (_bus, driver) = rig(&[]);
        let conn = driver.open(&key()).await.unwrap();
        let s = HidSettings::default();
        let want = s.timeout + s.pacing;
        assert_eq!(conn.diagnostic_step_cost(), want);
    }

    #[tokio::test(start_paused = true)]
    async fn past_its_budget_the_dump_times_out_and_starts_over() {
        let slow = Fault::SlowAnswers {
            from: Duration::ZERO,
            delay: S(1),
        };
        let (_bus, driver) = rig(&[slow]);
        let mut conn = driver.open(&key()).await.unwrap();
        let e = walk(&mut conn, S(3)).await.unwrap_err();
        assert_eq!(e.class, ErrorClass::Timeout, "{e}");
        // The next dump gets a fresh budget instead of the spent one.
        let e = walk(&mut conn, S(3)).await.unwrap_err();
        assert_eq!(e.class, ErrorClass::Timeout, "{e}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_attempt_is_retried_in_a_later_step() {
        let (bus, driver) = rig(&[]);
        let want = direct(&bus).await;
        let (_b2, d2) = rig(&[Fault::Timeouts {
            at: S(100),
            count: 1,
        }]);
        let mut conn = d2.open(&key()).await.unwrap();
        sleep(S(100)).await;
        let (text, steps) = walk(&mut conn, S(300)).await.unwrap();
        let got = HidFixture::parse(&text).unwrap();
        assert_eq!(got, want, "one timeout leaves no ERR line");
        // One report took two steps, and the walk plus the final step.
        let (_, plain) = walk(&mut driver.open(&key()).await.unwrap(), S(300))
            .await
            .unwrap();
        assert_eq!(steps, plain + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_report_failing_every_attempt_is_recorded_as_an_error() {
        let (_b, d) = rig(&[Fault::Timeouts {
            at: S(100),
            count: 2,
        }]);
        let mut conn = d.open(&key()).await.unwrap();
        sleep(S(100)).await;
        let (text, _) = walk(&mut conn, S(300)).await.unwrap();
        let got = HidFixture::parse(&text).unwrap();
        assert_eq!(got.errors.len(), 1, "{text}");
    }

    #[tokio::test(start_paused = true)]
    async fn the_retry_count_is_the_standalone_dumps_not_the_profiles() {
        let bus = SimBus::new();
        bus.add(
            PORT,
            ppc(&[Fault::Timeouts {
                at: S(100),
                count: 1,
            }]),
        );
        let settings = HidSettings {
            retries: 0,
            ..HidSettings::default()
        };
        let driver = HidDriver::new(bus.clone(), settings, |_, _| true);
        let mut conn = driver.open(&key()).await.unwrap();
        sleep(S(100)).await;
        let (text, _) = walk(&mut conn, S(300)).await.unwrap();
        let got = HidFixture::parse(&text).unwrap();
        assert!(got.errors.is_empty(), "stalled once, read on retry: {text}");
    }
}

#[tokio::test(start_paused = true)]
async fn reads_carry_the_device_strings_as_identity_fields() {
    let (_bus, driver) = rig(&[]);
    let mut conn = driver.open(&key()).await.unwrap();
    let status = conn.read_status(S(2)).await.unwrap();
    let all = conn.read_all(S(10)).await.unwrap();
    let text = |snap: &rupsd_types::RawSnapshot, path: &str| {
        snap.fields
            .get(&FieldPath(path.into()))
            .map(|f| f.value.clone())
    };
    for snap in [&status, &all] {
        assert_eq!(
            text(snap, RAW_IDENTITY_MANUFACTURER),
            Some(RawValue::Text("PPC".into()))
        );
        assert_eq!(
            text(snap, RAW_IDENTITY_PRODUCT),
            Some(RawValue::Text("Offline UPS".into()))
        );
        assert_eq!(
            text(snap, RAW_IDENTITY_SERIAL),
            Some(RawValue::Text("000000000   ".into()))
        );
    }
}

#[tokio::test(start_paused = true)]
async fn an_absent_string_gives_no_identity_field_and_the_read_works() {
    let text = std::fs::read_to_string(format!(
        "{}/../../fixtures/powerwalker/06da-ffff-vi-1200-shl/replay.dump",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    let mut fx = HidFixture::parse(&text).unwrap();
    fx.strings.remove("serial");
    let bus = SimBus::new();
    bus.add(PORT, SimDevice::new(fx, Script::new()));
    let driver = HidDriver::new(bus, HidSettings::default(), |_, _| true);
    let mut conn = driver.open(&key()).await.unwrap();
    for snap in [
        conn.read_status(S(2)).await.unwrap(),
        conn.read_all(S(10)).await.unwrap(),
    ] {
        assert!(
            !snap
                .fields
                .contains_key(&FieldPath(RAW_IDENTITY_SERIAL.into()))
        );
        assert!(
            snap.fields
                .contains_key(&FieldPath(RAW_IDENTITY_PRODUCT.into()))
        );
    }
}

/// The newest stamp of a status read.
async fn newest_stamp(conn: &mut rupsd_driver_hid::driver::HidConnection<SimBus>) -> Duration {
    let snap = conn.read_status(S(2)).await.unwrap();
    snap.fields.values().map(|f| f.read_at.0).max().unwrap()
}

#[tokio::test(start_paused = true)]
async fn stamps_count_from_the_workers_epoch_not_the_open() {
    let (_b, driver) = rig(&[]);
    let added = Instant::now();
    sleep(S(1)).await;
    let epoch = Instant::now();
    let mut conn = driver.open_since(&key(), added).await.unwrap();
    conn.set_epoch_age(epoch.elapsed());
    sleep(S(5)).await;
    let at = newest_stamp(&mut conn).await;
    assert_eq!(at, epoch.elapsed(), "stamps count from the worker epoch");
}

#[tokio::test(start_paused = true)]
async fn an_add_event_older_than_the_worker_gives_no_future_stamps() {
    let (_b, driver) = rig(&[]);
    let added = Instant::now();
    sleep(S(1)).await;
    let epoch = Instant::now();
    let mut conn = driver.open_since(&key(), added).await.unwrap();
    conn.set_epoch_age(epoch.elapsed());
    let at = newest_stamp(&mut conn).await;
    assert!(at <= epoch.elapsed(), "{at:?} is in the future");
}

// ---- the quick read: one bad report must not fail it ----------------------

const AC: &str = "UPS.PowerSummary.PresentStatus.ACPresent";
const CHARGE: &str = "UPS.PowerSummary.RemainingCapacity";
const LOAD: &str = "UPS.PowerSummary.PercentLoad";

fn quick(paths: &[&str]) -> rupsd_types::QuickPaths {
    rupsd_types::QuickPaths {
        first: paths.iter().map(|p| FieldPath((*p).into())).collect(),
        then: Default::default(),
    }
}

type Conn = rupsd_driver_hid::driver::HidConnection<SimBus>;

async fn quick_conn(settings: HidSettings, paths: &[&str]) -> (SimBus, Conn) {
    let bus = SimBus::new();
    bus.add(PORT, ppc(&[]));
    let driver = HidDriver::new(bus.clone(), settings, |_, _| true);
    let mut conn = driver.open(&key()).await.unwrap();
    conn.set_quick_paths(&quick(paths));
    (bus, conn)
}

fn has(snap: &rupsd_types::RawSnapshot, p: &str) -> bool {
    snap.fields.contains_key(&FieldPath(p.into()))
}

#[tokio::test(start_paused = true)]
async fn a_stalling_quick_report_does_not_fail_the_quick_read() {
    let (bus, mut conn) = quick_conn(HidSettings::default(), &[AC, CHARGE]).await;
    bus.fail_report(PORT, ReportKind::Feature, 6, true);
    let snap = conn.read_status(S(2)).await.unwrap();
    assert!(has(&snap, AC));
    assert!(!has(&snap, CHARGE), "the failed report adds nothing");
}

#[tokio::test(start_paused = true)]
async fn a_status_report_error_still_fails_the_quick_read() {
    let (bus, mut conn) = quick_conn(HidSettings::default(), &[AC, CHARGE]).await;
    bus.fail_report(PORT, ReportKind::Feature, 1, true);
    assert!(conn.read_status(S(2)).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn a_transient_error_on_a_quick_report_recovers() {
    let (bus, mut conn) = quick_conn(HidSettings::default(), &[AC, CHARGE]).await;
    bus.fail_report(PORT, ReportKind::Feature, 6, true);
    assert!(!has(&conn.read_status(S(2)).await.unwrap(), CHARGE));
    bus.fail_report(PORT, ReportKind::Feature, 6, false);
    assert!(has(&conn.read_status(S(2)).await.unwrap(), CHARGE));
}

#[tokio::test(start_paused = true)]
async fn a_report_that_keeps_failing_leaves_the_quick_read_until_the_full_read() {
    let (bus, mut conn) = quick_conn(HidSettings::default(), &[AC, CHARGE]).await;
    bus.fail_report(PORT, ReportKind::Feature, 6, true);
    for _ in 0..3 {
        conn.read_status(S(2)).await.unwrap();
    }
    let before = bus.attempts(PORT, ReportKind::Feature, 6);
    for _ in 0..10 {
        conn.read_status(S(2)).await.unwrap();
    }
    assert_eq!(
        bus.attempts(PORT, ReportKind::Feature, 6),
        before,
        "a permanently failing report costs nothing per poll"
    );
    // The full read comes back to it, and a healed report is read again.
    bus.fail_report(PORT, ReportKind::Feature, 6, false);
    conn.read_all(S(10)).await.unwrap();
    assert!(has(&conn.read_status(S(2)).await.unwrap(), CHARGE));
}

#[tokio::test(start_paused = true)]
async fn the_quick_read_keeps_its_budget_and_rotates_the_other_reports() {
    // Pacing at its maximum (1 s between requests), three quick reports:
    // the status report, then two others of which one fits per poll.
    let settings = HidSettings {
        pacing: S(1),
        ..HidSettings::default()
    };
    let (bus, mut conn) = quick_conn(settings, &[AC, CHARGE, LOAD]).await;
    let mut seen_charge = 0;
    let mut seen_load = 0;
    for _ in 0..4 {
        let t = Instant::now();
        let snap = conn.read_status(S(2)).await.unwrap();
        assert!(t.elapsed() <= S(2), "{:?} is over the budget", t.elapsed());
        assert!(has(&snap, AC), "the status report is always read");
        seen_charge += u32::from(has(&snap, CHARGE));
        seen_load += u32::from(has(&snap, LOAD));
    }
    assert!(
        seen_charge >= 1 && seen_load >= 1,
        "{seen_charge} {seen_load}"
    );
    // Every report is read at least every second poll.
    assert!(bus.attempts(PORT, ReportKind::Feature, 6) >= 2);
    assert!(bus.attempts(PORT, ReportKind::Feature, 7) >= 2);
}

const RUNTIME: &str = "UPS.PowerSummary.RunTimeToEmpty";

/// A connection to the KSTAR replay; `input` gives it the profile data
/// kstar-hid sends (`input_reports: [0x0f]`).
async fn kstar_conn(input: bool) -> (SimBus, Conn) {
    let text = std::fs::read_to_string(format!(
        "{}/../../fixtures/kstar/09d6-0001-ups-hi/replay.dump",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    let bus = SimBus::new();
    bus.add(
        PORT,
        SimDevice::new(HidFixture::parse(&text).unwrap(), Script::new()),
    );
    let driver = HidDriver::new(bus.clone(), HidSettings::default(), |_, _| true);
    let mut conn = driver
        .open(&DeviceKey(format!("hid:09d6:0001@{PORT}")))
        .await
        .unwrap();
    if input {
        conn.set_driver_data(&[serde_json::json!({"input_reports": [0x0f]})]);
    }
    (bus, conn)
}

/// Without `input_reports` an id declared both ways is read as Feature
/// only: the KSTAR's Input 0x0f is never requested, so no runtime.
#[tokio::test(start_paused = true)]
async fn an_input_report_beside_a_feature_one_is_not_read_by_default() {
    let (bus, mut conn) = kstar_conn(false).await;
    conn.set_quick_paths(&quick(&[CHARGE, RUNTIME]));
    let snap = conn.read_status(S(2)).await.unwrap();
    assert!(has(&snap, CHARGE));
    assert!(!has(&snap, RUNTIME));
    let full = conn.read_all(S(10)).await.unwrap();
    assert!(!has(&full, RUNTIME));
    assert_eq!(bus.attempts(PORT, ReportKind::Input, 0x0f), 0);
}

/// With `input_reports: [0x0f]` the quick read and the full read fetch
/// Input 0x0f beside Feature 0x0f; a quick path the Feature report
/// carries does not add the Input read.
#[tokio::test(start_paused = true)]
async fn an_input_report_the_profile_lists_is_read_beside_the_feature_one() {
    let (bus, mut conn) = kstar_conn(true).await;
    conn.set_quick_paths(&quick(&[CHARGE]));
    let before = bus.attempts(PORT, ReportKind::Input, 0x0f);
    let snap = conn.read_status(S(2)).await.unwrap();
    assert!(has(&snap, CHARGE));
    assert_eq!(bus.attempts(PORT, ReportKind::Input, 0x0f), before);
    conn.set_quick_paths(&quick(&[CHARGE, RUNTIME]));
    let snap = conn.read_status(S(2)).await.unwrap();
    let runtime = &snap.fields[&FieldPath(RUNTIME.into())];
    assert_eq!(runtime.value, RawValue::Int(7200));
    let full = conn.read_all(S(10)).await.unwrap();
    assert!(has(&full, RUNTIME));
}

/// A unit that stalls the listed Input report loses only its values: the
/// quick and the full read still succeed with everything else, every
/// cycle, and nothing resets the device.
#[tokio::test(start_paused = true)]
async fn a_stalling_input_report_beside_a_feature_one_costs_only_its_values() {
    let (bus, mut conn) = kstar_conn(true).await;
    bus.fail_report(PORT, ReportKind::Input, 0x0f, true);
    conn.set_quick_paths(&quick(&[CHARGE, RUNTIME]));
    for _ in 0..4 {
        let snap = conn.read_status(S(2)).await.unwrap();
        assert!(has(&snap, CHARGE));
        assert!(!has(&snap, RUNTIME));
        let full = conn.read_all(S(10)).await.unwrap();
        assert!(has(&full, CHARGE));
        assert!(!has(&full, RUNTIME));
    }
    assert!(bus.attempts(PORT, ReportKind::Input, 0x0f) >= 1);
    assert_eq!(bus.resets(PORT), 0);
}

#[tokio::test(start_paused = true)]
async fn on_a_short_poll_the_policy_reports_come_before_the_self_test_ones() {
    // The status report and 0x06 are the policy's; 0x24 (the test
    // result) and 0x31 (the input voltage) only tell a test from an
    // outage. The budget reaches two reports after the status report.
    let settings = HidSettings {
        pacing: S(1),
        ..HidSettings::default()
    };
    let (bus, mut conn) = quick_conn(settings, &[]).await;
    let path = |p: &str| FieldPath(p.into());
    conn.set_quick_paths(&rupsd_types::QuickPaths {
        first: [path(AC), path(CHARGE)].into(),
        then: [
            path("UPS.BatterySystem.Battery.Test"),
            path("UPS.PowerConverter.Input.[1].Voltage"),
        ]
        .into(),
    });
    assert_eq!(
        conn.quick_reports(),
        [
            (ReportKind::Feature, 1),
            (ReportKind::Feature, 6),
            (ReportKind::Feature, 0x24),
            (ReportKind::Feature, 0x31)
        ]
    );
    for poll in 0..6 {
        let snap = conn.read_status(S(3)).await.unwrap();
        assert!(has(&snap, CHARGE), "poll {poll}: the charge report waited");
    }
    // The self-test reports still take turns behind it.
    assert!(bus.attempts(PORT, ReportKind::Feature, 0x24) >= 2);
    assert!(bus.attempts(PORT, ReportKind::Feature, 0x31) >= 2);
}

/// The profile chain's descriptor patches reach the connection.
/// cp1500avrlcda's `UPS.Output.Voltage` (Feature 0x12) declares 136..142
/// and sends 118.
mod descriptor_patches {
    use super::*;
    use rupsd_driver_hid::patch::descriptor_sha256;
    use rupsd_types::command::{CommandMapping, ReadBack};
    use serde_json::json;

    const CPS_PORT: &str = "2-1";
    const VOLTS: &str = "UPS.Output.Voltage";
    /// Feature 0x0c, alone in its report, declared 1..3.
    const BEEPER: &str = "UPS.PowerSummary.AudibleAlarmControl";

    fn cps() -> (HidFixture, HidDriver<SimBus>, DeviceKey) {
        let text = std::fs::read_to_string(format!(
            "{}/../../fixtures/cyberpower/0764-0501-cp1500avrlcda/replay.dump",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        let fx = HidFixture::parse(&text).unwrap();
        let bus = SimBus::new();
        bus.add(CPS_PORT, SimDevice::new(fx.clone(), Script::new()));
        let driver = HidDriver::new(bus, HidSettings::default(), |_, _| true);
        (fx, driver, DeviceKey(format!("hid:0764:0501@{CPS_PORT}")))
    }

    /// Two layers, as the daemon sends them: the parent's patches and a
    /// child's `hid:` block without any.
    fn layers() -> Vec<serde_json::Value> {
        vec![
            json!({"descriptor_patches": [
                {"path": VOLTS, "report": "0x12",
                 "set": {"logical_min": 0, "logical_max": 65535}},
                {"path": BEEPER, "report": 0x0c, "set": {"logical_max": 2}},
                {"path": "UPS.No.Such", "report": 1, "set": {"logical_max": 9}},
            ]}),
            json!({"host": {"autosuspend": {"value": "off"}}}),
        ]
    }

    fn volts(s: &rupsd_types::RawSnapshot) -> (Option<f64>, bool) {
        let f = &s.fields[&FieldPath(VOLTS.into())];
        (f.scaled, f.out_of_range)
    }

    #[tokio::test(start_paused = true)]
    async fn every_read_path_sees_the_patched_range() {
        let (_fx, driver, key) = cps();
        let mut conn = driver.open(&key).await.unwrap();
        conn.set_quick_paths(&quick(&[VOLTS]));
        conn.set_commands(vec![CommandMapping {
            name: "beeper.mute".into(),
            write: vec![BEEPER.into()],
            value: 3,
            readback: ReadBack::Written,
        }]);

        // Raw: out of the declared range, and a write of 3 is in range.
        assert!(volts(&conn.read_all(S(10)).await.unwrap()).1);
        assert!(volts(&conn.read_status(S(10)).await.unwrap()).1);
        assert_eq!(conn.offered_commands().len(), 1);

        assert!(conn.set_driver_data(&layers()));
        let got = volts(&conn.read_all(S(10)).await.unwrap());
        assert_eq!(got, (Some(118.0), false), "full read");
        let got = volts(&conn.read_status(S(10)).await.unwrap());
        assert_eq!(got, (Some(118.0), false), "quick read");
        // The patch narrows the beeper to 1..2: a write of 3 is refused.
        assert!(conn.offered_commands().is_empty(), "write range check");

        // The same list again changes nothing; a reopen keeps the patch.
        assert!(!conn.set_driver_data(&layers()));
        assert_eq!(conn.recover().await, Recovery::Reopened);
        let got = volts(&conn.read_all(S(10)).await.unwrap());
        assert_eq!(got, (Some(118.0), false), "after reopen");
        assert!(conn.offered_commands().is_empty());

        // Removed by a higher layer: raw again.
        let mut gone = layers();
        gone.push(json!({"descriptor_patches": [
            {"path": VOLTS, "report": 0x12, "remove": true},
        ]}));
        assert!(conn.set_driver_data(&gone));
        assert!(volts(&conn.read_all(S(10)).await.unwrap()).1);
        assert!(conn.offered_commands().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn the_matching_hash_stays_the_raw_descriptors() {
        let (fx, driver, key) = cps();
        let mut conn = driver.open(&key).await.unwrap();
        let raw = descriptor_sha256(&fx.descriptor);
        let before = conn.identity().matching_keys.clone();
        assert!(conn.set_driver_data(&layers()));
        assert_eq!(
            conn.hid_identity().descriptor_sha256.as_deref(),
            Some(raw.as_str())
        );
        assert_eq!(conn.identity().matching_keys, before);
        assert_eq!(
            before.get("hid.descriptor_sha256").map(String::as_str),
            Some(raw.as_str())
        );
    }

    #[tokio::test(start_paused = true)]
    async fn bad_driver_data_patches_nothing() {
        let (_fx, driver, key) = cps();
        let mut conn = driver.open(&key).await.unwrap();
        let bad = [json!({"descriptor_patches": [{"path": VOLTS, "report": 0x12}]})];
        assert!(!conn.set_driver_data(&bad));
        assert!(volts(&conn.read_all(S(10)).await.unwrap()).1);
        // Bad data after good clears the old patches: raw again, and a
        // change, so the worker's next read is a full one.
        assert!(conn.set_driver_data(&layers()));
        assert!(conn.set_driver_data(&bad));
        assert!(volts(&conn.read_all(S(10)).await.unwrap()).1);
    }
}

/// The profile chain's `skip_reports` reach the connection, and
/// from then on no request for a skipped report goes out. On
/// cp1500avrlcda, Feature 0x12 holds `UPS.Output.Voltage` and Feature
/// 0x0c the beeper control.
mod skip_reports {
    use super::*;
    use rupsd_types::command::{CommandMapping, ReadBack};
    use serde_json::json;

    const CPS_PORT: &str = "2-1";
    const VOLTS: &str = "UPS.Output.Voltage";
    const BEEPER: &str = "UPS.PowerSummary.AudibleAlarmControl";
    const SKIPPED: [u8; 2] = [0x0c, 0x12];

    fn cps() -> (SimBus, HidDriver<SimBus>, DeviceKey) {
        let text = std::fs::read_to_string(format!(
            "{}/../../fixtures/cyberpower/0764-0501-cp1500avrlcda/replay.dump",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        let fx = HidFixture::parse(&text).unwrap();
        let bus = SimBus::new();
        bus.add(CPS_PORT, SimDevice::new(fx, Script::new()));
        let driver = HidDriver::new(bus.clone(), HidSettings::default(), |_, _| true);
        (bus, driver, DeviceKey(format!("hid:0764:0501@{CPS_PORT}")))
    }

    /// Requests for the skipped ids so far, of any kind.
    fn asked(bus: &SimBus) -> u64 {
        let kinds = [ReportKind::Feature, ReportKind::Input, ReportKind::Output];
        SKIPPED
            .iter()
            .flat_map(|id| kinds.map(|k| bus.attempts(CPS_PORT, k, *id)))
            .sum()
    }

    fn layers() -> Vec<serde_json::Value> {
        vec![
            json!({"skip_reports": ["0x12"]}),
            json!({"skip_reports": [0x0c]}),
        ]
    }

    fn beeper() -> Vec<CommandMapping> {
        vec![CommandMapping {
            name: "beeper.mute".into(),
            write: vec![BEEPER.into()],
            value: 1,
            readback: ReadBack::Written,
        }]
    }

    fn has(s: &rupsd_types::RawSnapshot, path: &str) -> bool {
        s.fields.contains_key(&FieldPath(path.into()))
    }

    #[tokio::test(start_paused = true)]
    async fn no_read_path_requests_a_skipped_report() {
        let (bus, driver, key) = cps();
        let mut conn = driver.open(&key).await.unwrap();
        assert_eq!(asked(&bus), 0, "the claim reads the status report only");
        conn.set_quick_paths(&quick(&[VOLTS, BEEPER]));
        conn.set_commands(beeper());
        // Raw: both are read and the command is offered.
        assert!(has(&conn.read_all(S(10)).await.unwrap(), VOLTS));
        assert_eq!(conn.offered_commands().len(), 1);
        assert!(asked(&bus) > 0);

        assert!(conn.set_driver_data(&layers()));
        let before = asked(&bus);
        let all = conn.read_all(S(10)).await.unwrap();
        assert!(!has(&all, VOLTS) && !has(&all, BEEPER), "full read");
        assert!(!all.fields.is_empty());
        let quick = conn.read_status(S(10)).await.unwrap();
        assert!(!has(&quick, VOLTS), "quick read");
        assert!(
            conn.quick_reports()
                .iter()
                .all(|(_, id)| !SKIPPED.contains(id))
        );
        // A command whose write path lives in a skipped report.
        assert!(conn.offered_commands().is_empty());
        assert!(conn.write_command("beeper.mute").await.is_err());
        // The dump marks them and never asks.
        let text = loop {
            if let DumpStep::Done(t) = conn.diagnostic_step(S(300)).await.unwrap() {
                break t;
            }
        };
        assert!(text.contains("\n# skipped by profile: 0c 12\n"), "{text}");
        let fx = HidFixture::parse(&text).unwrap();
        assert!(SKIPPED.iter().all(|id| !fx.feature.contains_key(id)));
        assert!(fx.errors.keys().all(|(_, id)| !SKIPPED.contains(id)));
        // A reopen keeps the skip, the claim's read included.
        assert_eq!(conn.recover().await, Recovery::Reopened);
        conn.read_all(S(10)).await.unwrap();
        conn.read_status(S(10)).await.unwrap();
        assert_eq!(asked(&bus), before, "no request for a skipped report");
        // The same list again changes nothing.
        assert!(!conn.set_driver_data(&layers()));
    }

    /// Before the profile arrives a held connection reads the status
    /// reports only, a full read included; the profile then ends the
    /// hold and asks for the full read.
    #[tokio::test(start_paused = true)]
    async fn a_held_connection_waits_for_the_profile() {
        let (bus, driver, key) = cps();
        let mut conn = driver.open(&key).await.unwrap();
        conn.hold_until_profile();
        conn.set_quick_paths(&quick(&[VOLTS]));
        conn.read_status(S(10)).await.unwrap();
        assert!(!has(&conn.read_all(S(10)).await.unwrap(), VOLTS));
        let e = conn.diagnostic_step(S(30)).await.unwrap_err();
        assert_eq!(e.class, ErrorClass::Busy);
        assert_eq!(asked(&bus), 0);

        assert!(
            conn.set_driver_data(&layers()),
            "the hold ends: full read now"
        );
        conn.read_all(S(10)).await.unwrap();
        conn.read_status(S(10)).await.unwrap();
        assert_eq!(asked(&bus), 0);

        // No skip in the profile: the full read reaches every report.
        let (bus, driver, key) = cps();
        let mut conn = driver.open(&key).await.unwrap();
        conn.hold_until_profile();
        assert!(conn.set_driver_data(&[]));
        assert!(has(&conn.read_all(S(10)).await.unwrap(), VOLTS));
        assert!(asked(&bus) > 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_bad_list_skips_nothing() {
        let (bus, driver, key) = cps();
        let mut conn = driver.open(&key).await.unwrap();
        assert!(!conn.set_driver_data(&[json!({"skip_reports": [0]})]));
        conn.read_all(S(10)).await.unwrap();
        assert!(asked(&bus) > 0);
    }

    /// Collects what the tracing macros write on this thread.
    #[derive(Clone, Default)]
    struct LogSink(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogSink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogSink {
        type Writer = LogSink;
        fn make_writer(&'a self) -> LogSink {
            self.clone()
        }
    }

    impl LogSink {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    fn logging() -> (LogSink, tracing::subscriber::DefaultGuard) {
        let sink = LogSink::default();
        let g = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(sink.clone())
                .with_ansi(false)
                .finish(),
        );
        tracing::callsite::rebuild_interest_cache();
        (sink, g)
    }

    /// No profile data within the bound: the hold ends by itself, with a
    /// warning, and that status read is the full read it held back.
    #[tokio::test(start_paused = true)]
    async fn a_hold_without_profile_data_ends_by_itself() {
        use rupsd_driver_hid::driver::PROFILE_HOLD_MAX;
        let (log, _g) = logging();
        let (bus, driver, key) = cps();
        let mut conn = driver.open(&key).await.unwrap();
        conn.hold_until_profile();
        assert!(!has(&conn.read_status(S(10)).await.unwrap(), VOLTS));
        assert_eq!(asked(&bus), 0);
        sleep(PROFILE_HOLD_MAX).await;
        assert!(has(&conn.read_status(S(10)).await.unwrap(), VOLTS));
        assert!(asked(&bus) > 0);
        assert!(
            log.text().contains("no profile data within"),
            "{}",
            log.text()
        );
        // Late profile data still applies; the hold is over.
        assert!(conn.set_driver_data(&layers()));
        let before = asked(&bus);
        conn.read_all(S(10)).await.unwrap();
        assert_eq!(asked(&bus), before);
    }

    /// A parent's patch on a report a child skips is logged as skipped,
    /// not as matching no field.
    #[tokio::test(start_paused = true)]
    async fn a_patch_on_a_skipped_report_is_logged_as_skipped() {
        let (log, _g) = logging();
        let (_bus, driver, key) = cps();
        let mut conn = driver.open(&key).await.unwrap();
        let chain = [
            json!({"descriptor_patches": [
                {"path": VOLTS, "report": "0x12", "set": {"logical_max": 65535}},
            ]}),
            json!({"skip_reports": [0x12]}),
        ];
        assert!(conn.set_driver_data(&chain));
        let text = log.text();
        assert!(
            text.contains("its report is skipped by the profile"),
            "{text}"
        );
        assert!(!text.contains("no matching field"), "{text}");
    }

    /// A skip of every report keeps the status reports: the device stays
    /// readable, with a warning; the other reports are still skipped.
    #[tokio::test(start_paused = true)]
    async fn a_skip_of_every_status_report_keeps_them() {
        let (log, _g) = logging();
        let (bus, driver, key) = cps();
        let mut conn = driver.open(&key).await.unwrap();
        let all: Vec<u8> = (1..=255).collect();
        conn.set_driver_data(&[json!({ "skip_reports": all })]);
        assert!(
            log.text().contains("would leave no status report"),
            "{}",
            log.text()
        );
        let quick = conn.read_status(S(10)).await.unwrap();
        assert!(!quick.fields.is_empty());
        conn.read_all(S(10)).await.unwrap();
        assert_eq!(conn.recover().await, Recovery::Reopened);
        conn.read_status(S(10)).await.unwrap();
        assert_eq!(asked(&bus), 0, "the others stay skipped");
    }
}
