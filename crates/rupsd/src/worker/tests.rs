//! The DeviceWorker on a fake driver and on the hid driver over
//! SimBus (never real USB), with paused time.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_core::Stream;
use rupsd_driver_hid::driver::{HidDriver, HidSettings};
use rupsd_driver_hid::fixture::HidFixture;
use rupsd_driver_hid::sim::{Fault, Script, SimBus, SimDevice};
use rupsd_types::{
    BootTime, Connection, DeviceKey, DiscoverEvent, Driver, DriverError, DumpStep, ErrorClass,
    FieldCatalogue, FieldPath, Identity, LifecycleState, RawField, RawSnapshot, RawValue, Recovery,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, sleep};

use super::*;
use crate::manager::{DeviceManager, Intent, NameStore};

const S: fn(u64) -> Duration = Duration::from_secs;
type Rx = watch::Receiver<WorkerView>;
type Ev = mpsc::UnboundedReceiver<WorkerEvent>;

fn derr(class: ErrorClass, detail: &str) -> DriverError {
    DriverError {
        class,
        detail: detail.into(),
    }
}

// ---- fake driver -------------------------------------------------

#[derive(Default)]
struct Plan {
    opens: VecDeque<Result<(), DriverError>>,
    reads: VecDeque<Result<(), DriverError>>,
    recovers: VecDeque<Recovery>,
    hang_recover: bool,
    status_reads: u32,
    full_reads: u32,
    recover_calls: u32,
    ring: Option<String>,
    /// Steps a diagnostic dump needs, and what one step costs.
    dump_steps: u32,
    dump_step: Duration,
    /// Steps done by the dump in progress (survives a dropped call).
    dump_done: u32,
    dump_calls: u32,
    /// Steps dropped before they finished.
    dump_cancelled: u32,
    abort_calls: u32,
    status_at: Vec<Instant>,
    /// Device commands: what the device offers, what a write answers,
    /// what was written and when each write started and ended.
    offered: Vec<rupsd_types::command::Offered>,
    write_results: VecDeque<Result<(), rupsd_types::command::CommandFailure>>,
    /// The budget each write was given.
    write_budgets: Vec<Duration>,
    write_cost: Duration,
    written: Vec<String>,
    write_spans: Vec<(Instant, Instant)>,
    mappings: Vec<Vec<String>>,
    /// What the connection was given and read, in order: `data`,
    /// `mappings`, `status` or `full`.
    log: Vec<&'static str>,
    /// What `set_driver_data` answers: whether reads change.
    data_changes: bool,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<Plan>>);

impl Fake {
    fn plan<R>(&self, f: impl FnOnce(&mut Plan) -> R) -> R {
        f(&mut self.0.lock().unwrap())
    }
}

struct FakeConn {
    plan: Fake,
    id: Identity,
    cat: FieldCatalogue,
}

fn snap(n: u32) -> RawSnapshot {
    let mut s = RawSnapshot::default();
    s.fields.insert(
        FieldPath("x".into()),
        RawField {
            value: RawValue::Int(n.into()),
            scaled: None,
            out_of_range: false,
            read_at: BootTime(Duration::ZERO),
        },
    );
    s
}

impl Driver for Fake {
    type Conn = FakeConn;
    fn discover(&self) -> impl Stream<Item = DiscoverEvent> + Send {
        struct Never;
        impl Stream for Never {
            type Item = DiscoverEvent;
            fn poll_next(
                self: core::pin::Pin<&mut Self>,
                _: &mut core::task::Context<'_>,
            ) -> core::task::Poll<Option<DiscoverEvent>> {
                core::task::Poll::Pending
            }
        }
        Never
    }
    async fn open(&self, _: &DeviceKey) -> Result<FakeConn, DriverError> {
        self.plan(|p| p.opens.pop_front().unwrap_or(Ok(())))?;
        Ok(FakeConn {
            plan: self.clone(),
            id: Identity {
                physical_key: key(),
                matching_keys: BTreeMap::new(),
                auto_name: Arc::from("fake"),
            },
            cat: FieldCatalogue::default(),
        })
    }
}

impl Connection for FakeConn {
    fn identity(&self) -> &Identity {
        &self.id
    }
    fn catalogue(&self) -> &FieldCatalogue {
        &self.cat
    }
    async fn read_status(&mut self, _: Duration) -> Result<RawSnapshot, DriverError> {
        let n = self.plan.plan(|p| {
            p.status_at.push(Instant::now());
            p.status_reads += 1;
            p.log.push("status");
            (p.reads.pop_front().unwrap_or(Ok(())), p.status_reads)
        });
        n.0.map(|()| snap(n.1))
    }
    async fn read_all(&mut self, _: Duration) -> Result<RawSnapshot, DriverError> {
        self.plan.plan(|p| {
            p.full_reads += 1;
            p.log.push("full");
        });
        Ok(snap(0))
    }
    async fn write(&mut self, _: &FieldPath, _: RawValue) -> Result<(), DriverError> {
        Ok(())
    }
    fn ring_dump(&self) -> Option<String> {
        self.plan.plan(|p| p.ring.clone())
    }
    fn set_driver_data(&mut self, _: &[serde_json::Value]) -> bool {
        self.plan.plan(|p| {
            p.log.push("data");
            p.data_changes
        })
    }
    fn set_commands(&mut self, commands: Vec<rupsd_types::command::CommandMapping>) {
        self.plan.plan(|p| {
            p.log.push("mappings");
            p.mappings
                .push(commands.into_iter().map(|c| c.name).collect())
        });
    }
    fn offered_commands(&self) -> Vec<rupsd_types::command::Offered> {
        self.plan.plan(|p| p.offered.clone())
    }
    async fn write_command(
        &mut self,
        name: &str,
        budget: Duration,
    ) -> Result<(), rupsd_types::command::CommandFailure> {
        let (cost, start) = (self.plan.plan(|p| p.write_cost), Instant::now());
        sleep(cost).await;
        self.plan.plan(|p| {
            p.write_budgets.push(budget);
            p.written.push(name.to_owned());
            p.write_spans.push((start, Instant::now()));
            p.write_results.pop_front().unwrap_or(Ok(()))
        })
    }
    async fn diagnostic_step(&mut self, _: Duration) -> Result<DumpStep, DriverError> {
        struct Guard(Fake, bool);
        impl Drop for Guard {
            fn drop(&mut self) {
                if !self.1 {
                    self.0.plan(|p| p.dump_cancelled += 1);
                }
            }
        }
        let mut g = Guard(self.plan.clone(), false);
        self.plan.plan(|p| p.dump_calls += 1);
        let (done, steps, step) = self.plan.plan(|p| (p.dump_done, p.dump_steps, p.dump_step));
        if done >= steps {
            self.plan.plan(|p| p.dump_done = 0);
            g.1 = true;
            return Ok(DumpStep::Done("rupsd-dump v1\ndriver fake\n".into()));
        }
        sleep(step).await;
        self.plan.plan(|p| p.dump_done += 1);
        g.1 = true;
        Ok(DumpStep::More)
    }
    fn diagnostic_step_cost(&self) -> Duration {
        self.plan.plan(|p| p.dump_step)
    }
    fn diagnostic_abort(&mut self) {
        self.plan.plan(|p| {
            p.abort_calls += 1;
            p.dump_done = 0;
        });
    }
    async fn recover(&mut self) -> Recovery {
        let (hang, r) = self.plan.plan(|p| {
            p.recover_calls += 1;
            (p.hang_recover, p.recovers.pop_front())
        });
        if hang {
            std::future::pending::<()>().await;
        }
        r.unwrap_or(Recovery::Reopened)
    }
}

fn key() -> DeviceKey {
    DeviceKey("fake:1".into())
}

fn start<D: Driver>(
    driver: Arc<D>,
    key: DeviceKey,
    s: WorkerSettings,
    battery: bool,
) -> (Handle, Rx, Ev) {
    start_ring(driver, key, s, battery, None)
}

fn start_ring<D: Driver>(
    driver: Arc<D>,
    key: DeviceKey,
    s: WorkerSettings,
    battery: bool,
    ring_dir: Option<PathBuf>,
) -> (Handle, Rx, Ev) {
    start_watch(driver, key, watch::channel(s).1, battery, ring_dir)
}

fn start_watch<D: Driver>(
    driver: Arc<D>,
    key: DeviceKey,
    s: watch::Receiver<WorkerSettings>,
    battery: bool,
    ring_dir: Option<PathBuf>,
) -> (Handle, Rx, Ev) {
    let (h, v, e, _dumps) = start_full(driver, key, s, battery, ring_dir);
    (h, v, e)
}

fn start_full<D: Driver>(
    driver: Arc<D>,
    key: DeviceKey,
    s: watch::Receiver<WorkerSettings>,
    battery: bool,
    ring_dir: Option<PathBuf>,
) -> (Handle, Rx, Ev, mpsc::Sender<DumpRequest>) {
    let (h, v, e, d, _cmds) = start_cmds(driver, key, s, battery, ring_dir);
    (h, v, e, d)
}

fn start_cmds<D: Driver>(
    driver: Arc<D>,
    key: DeviceKey,
    s: watch::Receiver<WorkerSettings>,
    battery: bool,
    ring_dir: Option<PathBuf>,
) -> (
    Handle,
    Rx,
    Ev,
    mpsc::Sender<DumpRequest>,
    mpsc::Sender<CommandMsg>,
) {
    let (vtx, vrx) = watch::channel(WorkerView {
        state: LifecycleState::Absent,
        snapshot: None,
        last_ok: None,
        error: None,
    });
    let (etx, erx) = mpsc::unbounded_channel();
    let (stx, srx) = oneshot::channel();
    let (dtx, drx) = mpsc::channel(1);
    let (ctx, crx) = mpsc::channel(COMMAND_QUEUE);
    let h = tokio::spawn(run(
        driver,
        key,
        Instant::now(),
        s,
        move |_: &RawSnapshot| battery,
        || None,
        vtx,
        etx,
        ring_dir,
        srx,
        drx,
        crx,
    ));
    (Handle::new(stx, h), vrx, erx, dtx, ctx)
}

async fn until(rx: &mut Rx, f: impl Fn(&WorkerView) -> bool) -> WorkerView {
    rx.wait_for(f).await.unwrap().clone()
}

fn states(ev: &mut Ev) -> Vec<LifecycleState> {
    let mut v = Vec::new();
    while let Ok(e) = ev.try_recv() {
        v.push(e.to);
    }
    v
}

fn fake_start(f: &Fake, s: WorkerSettings) -> (Handle, Rx, Ev) {
    start(Arc::new(f.clone()), key(), s, false)
}

#[tokio::test(start_paused = true)]
async fn connects_online_then_full_read() {
    let f = Fake::default();
    let (_h, mut rx, mut ev) = fake_start(&f, WorkerSettings::default());
    let v = until(&mut rx, |v| v.state == LifecycleState::Online).await;
    assert!(v.snapshot.is_some() && v.last_ok.is_some() && v.error.is_none());
    sleep(S(1)).await;
    assert_eq!(f.plan(|p| p.full_reads), 1);
    assert_eq!(
        states(&mut ev),
        [LifecycleState::Connecting, LifecycleState::Online]
            .into_iter()
            .skip(1)
            .collect::<Vec<_>>()
    );
}

#[tokio::test(start_paused = true)]
async fn failed_read_degrades_and_next_good_read_restores() {
    let f = Fake::default();
    let (_h, mut rx, _ev) = fake_start(&f, WorkerSettings::default());
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    f.plan(|p| p.reads.push_back(Err(derr(ErrorClass::Timeout, "slow"))));
    let v = until(&mut rx, |v| v.state == LifecycleState::Degraded).await;
    assert_eq!(v.error, Some(derr(ErrorClass::Timeout, "slow")));
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    assert_eq!(f.plan(|p| p.recover_calls), 0);
}

#[tokio::test(start_paused = true)]
async fn reopen_after_n_failures_then_online() {
    let f = Fake::default();
    let s = WorkerSettings {
        reopen_after_failures: 3,
        stale_after: S(3600),
        ..WorkerSettings::default()
    };
    let (_h, mut rx, mut ev) = fake_start(&f, s);
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    for _ in 0..3 {
        f.plan(|p| {
            p.reads
                .push_back(Err(derr(ErrorClass::Protocol, "USB stall")))
        });
    }
    sleep(S(30)).await;
    assert_eq!(f.plan(|p| p.recover_calls), 1);
    assert_eq!(rx.borrow().state, LifecycleState::Online);
    let got = states(&mut ev);
    assert_eq!(
        got,
        [
            LifecycleState::Online,
            LifecycleState::Degraded,
            LifecycleState::Recovering {
                cause: ErrorClass::Protocol
            },
            LifecycleState::Online
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn stale_data_recovers_before_the_failure_count() {
    let f = Fake::default();
    let s = WorkerSettings {
        reopen_after_failures: 20,
        stale_after: S(12),
        ..WorkerSettings::default()
    };
    let (_h, mut rx, _ev) = fake_start(&f, s);
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    for _ in 0..4 {
        f.plan(|p| p.reads.push_back(Err(derr(ErrorClass::Timeout, "t"))));
    }
    until(&mut rx, |v| {
        v.state
            == LifecycleState::Recovering {
                cause: ErrorClass::Timeout,
            }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn gone_is_lost_and_stops_reading() {
    let f = Fake::default();
    let s = WorkerSettings {
        reopen_after_failures: 1,
        ..WorkerSettings::default()
    };
    f.plan(|p| p.recovers.push_back(Recovery::Gone));
    let (_h, mut rx, _ev) = fake_start(&f, s);
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    f.plan(|p| p.reads.push_back(Err(derr(ErrorClass::Gone, "left"))));
    until(&mut rx, |v| v.state == LifecycleState::Lost).await;
    let n = f.plan(|p| p.status_reads);
    sleep(S(600)).await;
    assert_eq!(f.plan(|p| (p.status_reads, p.recover_calls)), (n, 1));
    assert!(
        rx.borrow().snapshot.is_some(),
        "a Lost device keeps its view"
    );
}

#[tokio::test(start_paused = true)]
async fn needs_intervention_probes_every_60s_without_recover() {
    let f = Fake::default();
    let s = WorkerSettings {
        reopen_after_failures: 1,
        ..WorkerSettings::default()
    };
    f.plan(|p| {
        p.recovers.push_back(Recovery::NeedsIntervention {
            hint: "needs physical replug".into(),
        });
    });
    let (_h, mut rx, _ev) = fake_start(&f, s);
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    // One failure, then the device stays silent for three probes.
    for _ in 0..4 {
        f.plan(|p| p.reads.push_back(Err(derr(ErrorClass::Timeout, "t"))));
    }
    until(&mut rx, |v| {
        matches!(v.state, LifecycleState::NeedsIntervention { .. })
    })
    .await;
    let t0 = Instant::now();
    let reads = f.plan(|p| p.status_reads);
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    assert!(t0.elapsed() >= S(180), "probes are 60 s apart");
    assert_eq!(f.plan(|p| p.status_reads) - reads, 4);
    assert_eq!(f.plan(|p| p.recover_calls), 1, "no further recover");
}

#[tokio::test(start_paused = true)]
async fn each_error_class_has_its_own_state_and_message() {
    let cases = [
        (ErrorClass::Busy, "interface busy"),
        (ErrorClass::Access, "no permission on the usb node"),
        (ErrorClass::Timeout, "claim deadline exceeded"),
        (ErrorClass::BadData, "descriptor parse failed"),
    ];
    for (class, detail) in cases {
        let f = Fake::default();
        f.plan(|p| p.opens.push_back(Err(derr(class, detail))));
        let (_h, mut rx, _ev) = fake_start(&f, WorkerSettings::default());
        let v = until(&mut rx, |v| {
            matches!(
                v.state,
                LifecycleState::Recovering { .. } | LifecycleState::Lost
            )
        })
        .await;
        assert_eq!(v.state, LifecycleState::Recovering { cause: class });
        assert_eq!(v.error, Some(derr(class, detail)));
        until(&mut rx, |v| v.state == LifecycleState::Online).await;
    }
    // Gone on open is Lost, not Recovering.
    let f = Fake::default();
    f.plan(|p| p.opens.push_back(Err(derr(ErrorClass::Gone, "left"))));
    let (_h, mut rx, _ev) = fake_start(&f, WorkerSettings::default());
    let v = until(&mut rx, |v| {
        matches!(
            v.state,
            LifecycleState::Recovering { .. } | LifecycleState::Lost
        )
    })
    .await;
    assert_eq!(v.state, LifecycleState::Lost);
}

#[tokio::test(start_paused = true)]
async fn hid_busy_claim_shows_recovering_busy_then_online() {
    let bus = SimBus::new();
    bus.add("1-5", ppc(&[]));
    let holder = bus.open("1-5").unwrap();
    let (_h, mut rx, _ev) = start(
        hid(&bus, HidSettings::default()),
        hkey("1-5"),
        WorkerSettings::default(),
        false,
    );
    let v = until(&mut rx, |v| {
        matches!(
            v.state,
            LifecycleState::Recovering { .. } | LifecycleState::Lost
        )
    })
    .await;
    assert_eq!(
        v.state,
        LifecycleState::Recovering {
            cause: ErrorClass::Busy
        }
    );
    assert_eq!(v.error.unwrap().detail, "interface busy");
    drop(holder);
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    assert_eq!((bus.resets("1-5"), bus.reset_attempts("1-5")), (0, 0));
}

#[tokio::test(start_paused = true)]
async fn polls_at_the_on_battery_interval_when_asked() {
    for (battery, expect) in [(false, 12), (true, 30)] {
        let f = Fake::default();
        let (_h, mut rx, _ev) = start(
            Arc::new(f.clone()),
            key(),
            WorkerSettings::default(),
            battery,
        );
        until(&mut rx, |v| v.state == LifecycleState::Online).await;
        sleep(S(60)).await;
        let n = f.plan(|p| p.status_reads);
        assert!(n.abs_diff(expect) <= 2, "battery={battery}: {n} reads");
    }
}

#[tokio::test(start_paused = true)]
async fn removed_stop_cancels_recover_and_goes_lost() {
    let f = Fake::default();
    f.plan(|p| p.hang_recover = true);
    let s = WorkerSettings {
        reopen_after_failures: 1,
        ..WorkerSettings::default()
    };
    let (h, mut rx, mut ev) = fake_start(&f, s);
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    f.plan(|p| p.reads.push_back(Err(derr(ErrorClass::Timeout, "t"))));
    until(&mut rx, |v| {
        matches!(v.state, LifecycleState::Recovering { .. })
    })
    .await;
    states(&mut ev);
    h.stop(Stop::Removed).await;
    assert_eq!(rx.borrow().state, LifecycleState::Lost);
    assert_eq!(states(&mut ev), [LifecycleState::Lost]);
}

#[tokio::test(start_paused = true)]
async fn stop_reaches_every_await() {
    // Online sleep, connecting retry sleep and a parked Lost worker.
    let f = Fake::default();
    let (h, mut rx, _ev) = fake_start(&f, WorkerSettings::default());
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    h.stop(Stop::NewInstance).await;
    assert_eq!(rx.borrow().state, LifecycleState::Lost);

    let f = Fake::default();
    f.plan(|p| p.opens.push_back(Err(derr(ErrorClass::Busy, "b"))));
    let (h, mut rx, _ev) = fake_start(&f, WorkerSettings::default());
    until(&mut rx, |v| {
        matches!(v.state, LifecycleState::Recovering { .. })
    })
    .await;
    h.stop(Stop::Removed).await;
    assert_eq!(rx.borrow().state, LifecycleState::Lost);

    let f = Fake::default();
    f.plan(|p| p.opens.push_back(Err(derr(ErrorClass::Gone, "left"))));
    let (h, mut rx, _ev) = fake_start(&f, WorkerSettings::default());
    until(&mut rx, |v| v.state == LifecycleState::Lost).await;
    h.stop(Stop::Removed).await;
}

#[tokio::test(start_paused = true)]
async fn probe_failing_with_gone_is_lost() {
    let f = Fake::default();
    let s = WorkerSettings {
        reopen_after_failures: 1,
        ..WorkerSettings::default()
    };
    f.plan(|p| {
        p.recovers.push_back(Recovery::NeedsIntervention {
            hint: "replug".into(),
        });
    });
    let (_h, mut rx, _ev) = fake_start(&f, s);
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    for _ in 0..2 {
        f.plan(|p| p.reads.push_back(Err(derr(ErrorClass::Timeout, "t"))));
    }
    f.plan(|p| p.reads.push_back(Err(derr(ErrorClass::Gone, "left"))));
    until(&mut rx, |v| v.state == LifecycleState::Lost).await;
    assert_eq!(rx.borrow().error, Some(derr(ErrorClass::Gone, "left")));
}

// ---- hid over SimBus ---------------------------------------------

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

fn hkey(port: &str) -> DeviceKey {
    DeviceKey(format!("hid:06da:ffff@{port}"))
}

fn hid(bus: &SimBus, s: HidSettings) -> Arc<HidDriver<SimBus>> {
    Arc::new(HidDriver::new(bus.clone(), s, |_, _| true))
}

#[tokio::test(start_paused = true)]
async fn hid_first_read_in_claim_deadline_and_q2_never_drops_twice() {
    let bus = SimBus::new();
    bus.add(
        "1-5",
        ppc(&[Fault::DropUnlessRead {
            after: Duration::from_millis(13_700),
        }]),
    );
    let t0 = Instant::now();
    let (_h, mut rx, _ev) = start(
        hid(&bus, HidSettings::default()),
        hkey("1-5"),
        WorkerSettings::default(),
        false,
    );
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    assert!(t0.elapsed() <= S(2));
    sleep(S(120)).await;
    assert_eq!(bus.enumerations("1-5"), 1);
    assert_eq!(rx.borrow().state, LifecycleState::Online);
}

#[tokio::test(start_paused = true)]
async fn hid_off_bus_device_gets_zero_resets() {
    let bus = SimBus::new();
    bus.add("1-5", ppc(&[]));
    let (_h, mut rx, _ev) = start(
        hid(&bus, HidSettings::default()),
        hkey("1-5"),
        WorkerSettings::default(),
        false,
    );
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    bus.remove("1-5");
    until(&mut rx, |v| v.state == LifecycleState::Lost).await;
    assert_eq!((bus.resets("1-5"), bus.reset_attempts("1-5")), (0, 0));
}

#[tokio::test(start_paused = true)]
async fn hid_wedged_device_resets_with_backoff_under_the_cap() {
    let bus = SimBus::new();
    bus.add(
        "1-5",
        ppc(&[Fault::Wedge {
            at: Duration::from_secs(10),
        }]),
    );
    let (_h, mut rx, mut ev) = start(
        hid(&bus, HidSettings::default()),
        hkey("1-5"),
        WorkerSettings::default(),
        false,
    );
    let v = until(&mut rx, |v| {
        matches!(v.state, LifecycleState::NeedsIntervention { .. })
    })
    .await;
    assert_eq!(
        v.state,
        LifecycleState::NeedsIntervention {
            hint: "needs physical replug".into()
        }
    );
    sleep(S(7200)).await;
    let attempts = bus.reset_attempts("1-5");
    assert!((1..=3).contains(&attempts), "{attempts} resets");
    let seen = states(&mut ev);
    assert!(
        seen.iter()
            .any(|s| matches!(s, LifecycleState::Recovering { .. }))
    );
    // Gaps between resets are at least the doubling backoff.
    let at = bus.reset_instants("1-5");
    assert_eq!(at.len(), 3);
    let backoff = HidSettings::default().reset_backoff;
    for (i, w) in at.windows(2).enumerate() {
        let min = backoff * 2u32.pow(u32::try_from(i).unwrap() + 1);
        assert!(w[1] - w[0] >= min, "gap {i}: {:?} < {min:?}", w[1] - w[0]);
    }
}

#[tokio::test(start_paused = true)]
async fn hid_needs_intervention_device_answers_a_probe_without_reset() {
    let bus = SimBus::new();
    bus.add(
        "1-5",
        ppc(&[Fault::Timeouts {
            at: Duration::from_secs(10),
            count: 40,
        }]),
    );
    let settings = HidSettings {
        reset_enabled: false,
        ..HidSettings::default()
    };
    let (_h, mut rx, mut ev) = start(
        hid(&bus, settings),
        hkey("1-5"),
        WorkerSettings::default(),
        false,
    );
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    until(&mut rx, |v| {
        matches!(v.state, LifecycleState::NeedsIntervention { .. })
    })
    .await;
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    assert_eq!((bus.resets("1-5"), bus.reset_attempts("1-5")), (0, 0));
    assert!(
        states(&mut ev)
            .iter()
            .any(|s| matches!(s, LifecycleState::NeedsIntervention { .. }))
    );
}

#[tokio::test(start_paused = true)]
async fn hid_reset_storm_on_one_device_does_not_delay_the_other() {
    let bus = SimBus::new();
    bus.add("1-5", ppc(&[Fault::Wedge { at: S(5) }]));
    bus.add("1-6", ppc(&[]));
    let d = hid(&bus, HidSettings::default());
    let s = WorkerSettings::default();
    let epoch = Instant::now();
    let (_a, _ra, mut ea) = start(Arc::clone(&d), hkey("1-5"), s, false);
    let (_b, mut rb, _eb) = start(d, hkey("1-6"), s, false);
    until(&mut rb, |v| v.state == LifecycleState::Online).await;
    for _ in 0..1200 {
        sleep(S(1)).await;
        let v = rb.borrow().clone();
        let age = epoch.elapsed() - v.last_ok.unwrap().0;
        assert!(age <= s.poll_interval + S(1), "B's data is {age:?} old");
        assert_eq!(v.state, LifecycleState::Online);
    }
    assert!(bus.reset_attempts("1-5") >= 1, "the storm happened");
    assert_eq!(bus.reset_attempts("1-6"), 0);
    assert!(
        states(&mut ea)
            .iter()
            .any(|s| matches!(s, LifecycleState::NeedsIntervention { .. })),
        "1-5 gave up"
    );
}

#[tokio::test(start_paused = true)]
async fn hid_claim_deadline_counts_from_the_added_event() {
    let bus = SimBus::new();
    let d = hid(&bus, HidSettings::default());
    let mut found = Box::pin(d.discover());
    bus.add("1-5", ppc(&[]));
    let e = std::future::poll_fn(|cx| found.as_mut().poll_next(cx)).await;
    assert!(matches!(e, Some(DiscoverEvent::Added { .. })));
    // The first open is late: the deadline ran from the add event.
    sleep(S(3)).await;
    let late = d.open(&hkey("1-5")).await.unwrap_err();
    assert_eq!(late.class, ErrorClass::Timeout);
    // The retry counts from now and gets the full deadline.
    let _conn = d.open(&hkey("1-5")).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn hid_removed_clears_the_add_instant() {
    let bus = SimBus::new();
    let d = hid(&bus, HidSettings::default());
    let mut found = Box::pin(d.discover());
    bus.add("1-5", ppc(&[]));
    std::future::poll_fn(|cx| found.as_mut().poll_next(cx)).await;
    sleep(S(3)).await;
    bus.remove("1-5");
    let e = std::future::poll_fn(|cx| found.as_mut().poll_next(cx)).await;
    assert!(matches!(e, Some(DiscoverEvent::Removed { .. })));
    // Nothing left to count from: a plain open starts a fresh deadline.
    bus.add("1-5", ppc(&[]));
    let _conn = d.open(&hkey("1-5")).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn stop_then_start_on_the_same_key_never_yields_busy() {
    let bus = SimBus::new();
    bus.add("1-5", ppc(&[]));
    let d = hid(&bus, HidSettings::default());
    let s = WorkerSettings::default();
    let (a, mut ra, _ea) = start(Arc::clone(&d), hkey("1-5"), s, false);
    until(&mut ra, |v| v.state == LifecycleState::Online).await;
    a.stop(Stop::NewInstance).await;
    let (_b, mut rb, mut eb) = start(d, hkey("1-5"), s, false);
    until(&mut rb, |v| v.state == LifecycleState::Online).await;
    assert!(
        states(&mut eb)
            .iter()
            .all(|s| !matches!(s, LifecycleState::Recovering { .. })),
        "the old handle was released before the new open"
    );
}

#[tokio::test(start_paused = true)]
async fn a_replugged_device_is_taken_up_by_the_probe() {
    let bus = SimBus::new();
    bus.add("1-5", ppc(&[Fault::Wedge { at: S(10) }]));
    let settings = HidSettings {
        reset_max_per_hour: 2,
        ..HidSettings::default()
    };
    let (_h, mut rx, _ev) = start(
        hid(&bus, settings),
        hkey("1-5"),
        WorkerSettings::default(),
        false,
    );
    until(&mut rx, |v| {
        matches!(v.state, LifecycleState::NeedsIntervention { .. })
    })
    .await;
    bus.replug("1-5");
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    assert_eq!(bus.reset_attempts("1-5"), 2);
}

/// Discovery + manager + workers, as the daemon will wire them.
fn harness(driver: Arc<HidDriver<SimBus>>, out: mpsc::UnboundedSender<(DeviceKey, Rx)>) {
    tokio::spawn(async move {
        let (store, _) = NameStore::load(Path::new("/nonexistent/rupsd-test/names.json"));
        let mut mgr = DeviceManager::new(store, BTreeMap::new());
        let mut found = Box::pin(driver.discover());
        let mut tasks: BTreeMap<DeviceKey, Handle> = BTreeMap::new();
        while let Some(e) = std::future::poll_fn(|cx| found.as_mut().poll_next(cx)).await {
            for intent in mgr.on_event(e) {
                match intent {
                    Intent::Start { key, .. } => {
                        if let Some(old) = tasks.remove(&key) {
                            old.stop(Stop::NewInstance).await;
                        }
                        let (h, rx, _ev) = start(
                            Arc::clone(&driver),
                            key.clone(),
                            WorkerSettings::default(),
                            false,
                        );
                        let _ = out.send((key.clone(), rx));
                        tasks.insert(key, h);
                    }
                    Intent::Stop { key } => {
                        if let Some(h) = tasks.remove(&key) {
                            h.stop(Stop::Removed).await;
                        }
                    }
                }
            }
        }
    });
}

#[tokio::test(start_paused = true)]
async fn missed_hotplug_is_caught_by_the_rescan_inside_13_7_s() {
    let bus = SimBus::new();
    let driver = hid(&bus, HidSettings::default());
    let (tx, mut started) = mpsc::unbounded_channel();
    harness(driver, tx);
    sleep(S(1)).await;
    let t0 = Instant::now();
    bus.add(
        "1-5",
        ppc(&[
            Fault::MissHotplug { at: Duration::ZERO },
            Fault::DropUnlessRead {
                after: Duration::from_millis(13_700),
            },
        ]),
    );
    let (k, mut rx) = started.recv().await.unwrap();
    assert_eq!(k, hkey("1-5"));
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    assert!(t0.elapsed() < Duration::from_millis(13_700));
    sleep(S(60)).await;
    assert_eq!(bus.enumerations("1-5"), 1);
}

// ---- the ring dump on Lost ---------------------------------

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rupsd-ring-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

#[test]
fn ring_file_name_is_sanitised() {
    let at = std::time::UNIX_EPOCH + Duration::from_millis(1_700_000_000_123);
    let n = ring_file_name(&DeviceKey("hid:06da:ffff@1-5/../x".into()), at);
    assert_eq!(n, "ring-hid_06da_ffff_1-5_.._x-20231114T221320.123Z.txt");
    assert!(!n.contains('/') && !n.contains(':'));
}

#[tokio::test(start_paused = true)]
async fn hid_self_reset_then_lost_writes_one_ring_file_with_the_last_reads() {
    let dir = scratch("selfreset");
    let bus = SimBus::new();
    bus.add("1-5", ppc(&[Fault::SelfReset { at: S(20) }]));
    let (h, mut rx, _ev) = start_ring(
        hid(&bus, HidSettings::default()),
        hkey("1-5"),
        WorkerSettings::default(),
        false,
        Some(dir.clone()),
    );
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    sleep(S(30)).await;
    h.stop(Stop::Removed).await;
    assert_eq!(rx.borrow().state, LifecycleState::Lost);
    let files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let name = files[0].file_name().unwrap().to_string_lossy().into_owned();
    assert!(name.starts_with("ring-hid_06da_ffff_1-5-"), "{name}");
    assert!(name.ends_with("Z.txt"), "{name}");
    let text = std::fs::read_to_string(&files[0]).unwrap();
    assert!(text.lines().count() >= 2, "{text}");
    // Reads that worked come before the first failed one.
    let outs: Vec<&str> = text.lines().map(outcome_of).collect();
    let bad = outs.iter().position(|o| *o != "ok").expect(&text);
    assert!(bad > 0 && outs[..bad].iter().all(|o| *o == "ok"), "{text}");
    assert!(
        text.lines()
            .all(|l| l.starts_with('+') && l.split(' ').count() >= 5),
        "{text}"
    );
    assert!(text.contains(" get Feature id=0x"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(start_paused = true)]
async fn a_ring_write_failure_does_not_stop_the_worker() {
    let dir = scratch("blocked");
    std::fs::create_dir_all(&dir).unwrap();
    // A regular file where the directory should be: create_dir fails.
    let blocker = dir.join("file");
    std::fs::write(&blocker, b"x").unwrap();
    let f = Fake::default();
    f.plan(|p| p.ring = Some("+0 get x ok 1\n".into()));
    let (h, mut rx, mut ev) = start_ring(
        Arc::new(f.clone()),
        key(),
        WorkerSettings::default(),
        false,
        Some(blocker.join("sub")),
    );
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    h.stop(Stop::Removed).await;
    assert_eq!(rx.borrow().state, LifecycleState::Lost);
    assert_eq!(states(&mut ev).last(), Some(&LifecycleState::Lost));
    let _ = std::fs::remove_dir_all(&dir);
}

fn outcome_of(line: &str) -> &str {
    let t: Vec<&str> = line.split(' ').collect();
    t[t.len() - 2]
}

#[tokio::test(start_paused = true)]
async fn hid_wedge_ring_shows_reads_then_a_timeout_then_the_reset() {
    let dir = scratch("wedge");
    let bus = SimBus::new();
    bus.add(
        "1-5",
        ppc(&[Fault::Wedge {
            at: Duration::from_secs(10),
        }]),
    );
    let (h, mut rx, _ev) = start_ring(
        hid(&bus, HidSettings::default()),
        hkey("1-5"),
        WorkerSettings::default(),
        false,
        Some(dir.clone()),
    );
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    sleep(S(200)).await;
    assert!(bus.reset_attempts("1-5") >= 1);
    h.stop(Stop::Removed).await;
    let f = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap();
    let text = std::fs::read_to_string(f.path()).unwrap();
    let ops: Vec<&str> = text.lines().map(|l| l.split(' ').nth(1).unwrap()).collect();
    let reset = ops.iter().position(|o| *o == "reset").expect(&text);
    let outs: Vec<&str> = text.lines().map(outcome_of).collect();
    let timeout = outs.iter().position(|o| *o == "timeout").expect(&text);
    assert!(outs[..timeout].contains(&"ok"), "{text}");
    assert!(timeout < reset, "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(start_paused = true)]
async fn recovery_gone_dumps_the_ring() {
    let dir = scratch("recgone");
    let f = Fake::default();
    f.plan(|p| {
        p.ring = Some("+0 get x ok 1\n+5 get x timeout 3000\n".into());
        p.recovers.push_back(Recovery::Gone);
        p.reads.push_back(Ok(()));
        for _ in 0..10 {
            p.reads.push_back(Err(derr(ErrorClass::Timeout, "t")));
        }
    });
    let s = WorkerSettings {
        reopen_after_failures: 1,
        ..WorkerSettings::default()
    };
    let (_h, mut rx, _ev) = start_ring(Arc::new(f), key(), s, false, Some(dir.clone()));
    until(&mut rx, |v| v.state == LifecycleState::Lost).await;
    let files: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
    assert_eq!(files.len(), 1);
    let text = std::fs::read_to_string(files[0].as_ref().unwrap().path()).unwrap();
    assert_eq!(text, "+0 get x ok 1\n+5 get x timeout 3000\n");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn two_losses_of_one_key_in_one_instant_keep_two_files() {
    let dir = scratch("twice");
    let at = std::time::UNIX_EPOCH + Duration::from_millis(1_700_000_000_123);
    let k = DeviceKey("hid:1".into());
    let a = write_ring(&dir, &k, "a\n", at).unwrap();
    let b = write_ring(&dir, &k, "b\n", at).unwrap();
    assert_ne!(a, b);
    assert_eq!(std::fs::read_to_string(&a).unwrap(), "a\n");
    assert_eq!(std::fs::read_to_string(&b).unwrap(), "b\n");
    let names: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
    assert_eq!(names.len(), 2, "no temp file is left behind");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(start_paused = true)]
async fn a_settings_change_applies_from_the_next_cycle() {
    let f = Fake::default();
    let slow = WorkerSettings {
        poll_interval: S(10),
        full_every: S(3600),
        ..WorkerSettings::default()
    };
    let (tx, rx) = watch::channel(slow);
    let (_h, mut view, _ev) = start_watch(Arc::new(f.clone()), key(), rx, false, None);
    until(&mut view, |v| v.state == LifecycleState::Online).await;
    sleep(S(35)).await;
    let slow_reads = f.plan(|p| p.status_reads);
    // 10 s period: 2 to 4 reads in 35 s.
    assert!((2..=4).contains(&slow_reads), "{slow_reads}");
    tx.send_replace(WorkerSettings {
        poll_interval: S(1),
        ..slow
    });
    // The wait already started finishes at the old period; after it the
    // period is 1 s.
    sleep(S(10)).await;
    let before = f.plan(|p| p.status_reads);
    sleep(S(20)).await;
    let fast = f.plan(|p| p.status_reads) - before;
    assert!((18..=22).contains(&fast), "{fast}");
}

#[tokio::test(start_paused = true)]
async fn the_recovering_retry_uses_the_current_settings() {
    let f = Fake::default();
    let slow = WorkerSettings {
        poll_interval: S(100),
        reopen_after_failures: 1,
        stale_after: S(3600),
        full_every: S(3600),
        ..WorkerSettings::default()
    };
    let (tx, rx) = watch::channel(slow);
    let (_h, mut view, _ev) = start_watch(Arc::new(f.clone()), key(), rx, false, None);
    until(&mut view, |v| v.state == LifecycleState::Online).await;
    // The 100 s wait is under way; the read after it fails, the reopen
    // works, the read after the reopen fails: the retry sleep.
    f.plan(|p| {
        for _ in 0..1000 {
            p.reads.push_back(Err(derr(ErrorClass::Timeout, "t")));
        }
    });
    sleep(S(1)).await;
    tx.send_replace(WorkerSettings {
        poll_interval: S(1),
        ..slow
    });
    sleep(S(150)).await;
    let n = f.plan(|p| p.recover_calls);
    assert!(n >= 10, "{n} recovers in 150 s");
}

// ---- diagnostic dump ---------------------------------------

type Answer = oneshot::Receiver<Result<String, DriverError>>;

fn ask(tx: &mpsc::Sender<DumpRequest>, budget: Duration) -> Answer {
    let (reply, rx) = oneshot::channel();
    tx.try_send(DumpRequest { budget, reply }).unwrap();
    rx
}

async fn answer(rx: Answer) -> Result<String, DriverError> {
    tokio::time::timeout(S(300), rx)
        .await
        .expect("no answer")
        .expect("reply dropped")
}

fn dump_fake(steps: u32) -> Fake {
    let f = Fake::default();
    f.plan(|p| {
        p.dump_steps = steps;
        p.dump_step = S(1);
    });
    f
}

#[tokio::test(start_paused = true)]
async fn a_dump_runs_between_status_reads_and_keeps_their_cadence() {
    let f = dump_fake(12);
    let s = WorkerSettings::default();
    let (_h, mut rx, _ev, tx) =
        start_full(Arc::new(f.clone()), key(), watch::channel(s).1, false, None);
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    sleep(S(10)).await;
    let from = f.plan(|p| p.status_at.len());
    let text = answer(ask(&tx, S(120))).await.unwrap();
    assert!(text.starts_with("rupsd-dump v1\n"), "{text}");
    let at = f.plan(|p| p.status_at.clone());
    let gaps: Vec<_> = at[from - 1..].windows(2).map(|w| w[1] - w[0]).collect();
    assert!(gaps.len() >= 2, "the dump spans several cycles: {gaps:?}");
    let worst = *gaps.iter().max().unwrap();
    // A step that does not fit before the read is not started, so the
    // read is not late at all.
    assert_eq!(worst, s.poll_interval, "{gaps:?}");
    assert!(f.plan(|p| p.dump_calls) >= 12, "one call per step");
    assert_eq!(f.plan(|p| p.dump_cancelled), 0, "no step cut off in flight");
}

#[tokio::test(start_paused = true)]
async fn requests_are_served_one_after_the_other() {
    let f = dump_fake(2);
    let (_h, mut rx, _ev, tx) = start_full(
        Arc::new(f.clone()),
        key(),
        watch::channel(WorkerSettings::default()).1,
        false,
        None,
    );
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    let a = ask(&tx, S(60));
    assert!(answer(a).await.is_ok());
    let b = ask(&tx, S(60));
    assert!(answer(b).await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn a_recovering_worker_answers_with_a_device_error() {
    let f = dump_fake(1);
    f.plan(|p| p.hang_recover = true);
    let s = WorkerSettings {
        reopen_after_failures: 1,
        ..WorkerSettings::default()
    };
    let (_h, mut rx, _ev, tx) =
        start_full(Arc::new(f.clone()), key(), watch::channel(s).1, false, None);
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    f.plan(|p| p.reads.push_back(Err(derr(ErrorClass::Protocol, "stall"))));
    until(&mut rx, |v| {
        matches!(v.state, LifecycleState::Recovering { .. })
    })
    .await;
    let e = answer(ask(&tx, S(60))).await.unwrap_err();
    assert!(e.detail.contains("recovering"), "{e}");
    assert_eq!(f.plan(|p| p.dump_calls), 0, "no read from a sick device");
}

#[tokio::test(start_paused = true)]
async fn a_dump_over_its_budget_times_out() {
    let f = dump_fake(1000);
    let (_h, mut rx, _ev, tx) = start_full(
        Arc::new(f.clone()),
        key(),
        watch::channel(WorkerSettings::default()).1,
        false,
        None,
    );
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    let e = answer(ask(&tx, S(8))).await.unwrap_err();
    assert_eq!(e.class, ErrorClass::Timeout, "{e}");
}

#[tokio::test(start_paused = true)]
async fn a_request_nobody_waits_for_is_not_run() {
    let f = dump_fake(3);
    let (_h, mut rx, _ev, tx) = start_full(
        Arc::new(f.clone()),
        key(),
        watch::channel(WorkerSettings::default()).1,
        false,
        None,
    );
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    drop(ask(&tx, S(60)));
    sleep(S(30)).await;
    assert_eq!(f.plan(|p| p.dump_calls), 0);
}

#[tokio::test(start_paused = true)]
async fn a_step_that_cannot_fit_before_the_read_waits_for_the_next_gap() {
    // Steps of 4 s with a 5 s interval: one fits per gap, never two.
    let f = Fake::default();
    f.plan(|p| {
        p.dump_steps = 3;
        p.dump_step = S(4);
    });
    let s = WorkerSettings::default();
    let (_h, mut rx, _ev, tx) =
        start_full(Arc::new(f.clone()), key(), watch::channel(s).1, false, None);
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    sleep(S(10)).await;
    let from = f.plan(|p| p.status_at.len());
    answer(ask(&tx, S(120))).await.unwrap();
    let at = f.plan(|p| p.status_at.clone());
    let worst = at[from - 1..]
        .windows(2)
        .map(|w| w[1] - w[0])
        .max()
        .unwrap();
    assert!(worst <= s.poll_interval, "{worst:?}");
    assert_eq!(f.plan(|p| p.dump_cancelled), 0);
}

#[tokio::test(start_paused = true)]
async fn a_step_longer_than_the_gap_still_runs_once_per_gap() {
    // The worst case of one step is above the interval: it would never
    // fit, so it runs right after a status read, one per gap.
    let f = Fake::default();
    f.plan(|p| {
        p.dump_steps = 2;
        p.dump_step = S(6);
    });
    let (_h, mut rx, _ev, tx) = start_full(
        Arc::new(f.clone()),
        key(),
        watch::channel(WorkerSettings::default()).1,
        false,
        None,
    );
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    assert!(answer(ask(&tx, S(120))).await.is_ok());
    assert_eq!(f.plan(|p| p.dump_cancelled), 0);
}

#[tokio::test(start_paused = true)]
async fn no_dump_runs_while_the_device_is_on_battery() {
    let f = dump_fake(2);
    let (_h, mut rx, _ev, tx) = start_full(
        Arc::new(f.clone()),
        key(),
        watch::channel(WorkerSettings::default()).1,
        true,
        None,
    );
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    let e = answer(ask(&tx, S(60))).await.unwrap_err();
    assert!(e.detail.contains("on battery"), "{e}");
    assert_eq!(f.plan(|p| p.dump_calls), 0);
}

#[tokio::test(start_paused = true)]
async fn an_abandoned_dump_drops_the_walk() {
    let f = dump_fake(12);
    let (_h, mut rx, _ev, tx) = start_full(
        Arc::new(f.clone()),
        key(),
        watch::channel(WorkerSettings::default()).1,
        false,
        None,
    );
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    sleep(S(10)).await;
    let a = ask(&tx, S(120));
    sleep(S(6)).await;
    assert!(f.plan(|p| p.dump_done) > 0, "the walk has begun");
    drop(a);
    sleep(S(12)).await;
    assert!(f.plan(|p| p.abort_calls) >= 1);
    assert_eq!(f.plan(|p| p.dump_done), 0);
}

#[tokio::test(start_paused = true)]
async fn a_lifecycle_change_drops_the_walk() {
    let f = dump_fake(40);
    let (_h, mut rx, _ev, tx) = start_full(
        Arc::new(f.clone()),
        key(),
        watch::channel(WorkerSettings::default()).1,
        false,
        None,
    );
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    sleep(S(10)).await;
    let _a = ask(&tx, S(300));
    sleep(S(6)).await;
    let before = f.plan(|p| p.abort_calls);
    f.plan(|p| p.reads.push_back(Err(derr(ErrorClass::Timeout, "slow"))));
    until(&mut rx, |v| v.state == LifecycleState::Degraded).await;
    sleep(S(1)).await;
    assert!(f.plan(|p| p.abort_calls) > before, "Online to Degraded");
}

#[tokio::test(start_paused = true)]
async fn a_refused_or_timed_out_dump_drops_the_walk() {
    let f = dump_fake(1000);
    let (_h, mut rx, _ev, tx) = start_full(
        Arc::new(f.clone()),
        key(),
        watch::channel(WorkerSettings::default()).1,
        false,
        None,
    );
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    answer(ask(&tx, S(8))).await.unwrap_err();
    assert!(f.plan(|p| p.abort_calls) >= 1, "timeout aborts");
    assert_eq!(f.plan(|p| p.dump_done), 0);
}

#[tokio::test(start_paused = true)]
async fn an_oversize_step_runs_only_inside_two_thirds_of_stale_after() {
    // Interval 5 s, stale_after 30 s: interval + step stays under 20 s.
    let run = |step: u64| async move {
        let f = Fake::default();
        f.plan(|p| {
            p.dump_steps = 1;
            p.dump_step = S(step);
        });
        let (_h, mut rx, _ev, tx) = start_full(
            Arc::new(f.clone()),
            key(),
            watch::channel(WorkerSettings::default()).1,
            false,
            None,
        );
        until(&mut rx, |v| v.state == LifecycleState::Online).await;
        (answer(ask(&tx, S(120))).await, f)
    };
    // 5 + 14 = 19 < 20: runs.
    let (r, _) = run(14).await;
    assert!(r.is_ok(), "{r:?}");
    // 5 + 15 = 20: refused, naming the setting, and never started.
    let (r, f) = run(15).await;
    let e = r.unwrap_err();
    assert!(e.detail.contains("policy.stale_after"), "{e}");
    assert_eq!(f.plan(|p| p.dump_calls), 0);
}

// ---- device commands ----------------------------------------

use crate::commands::CommandRefusal as Refusal;
use rupsd_types::command::Offered;

type Run = oneshot::Receiver<Result<(), CommandRefusal>>;

fn offer(name: &str) -> Offered {
    Offered { name: name.into() }
}

fn cmd_fake(offered: &[Offered]) -> Fake {
    let f = Fake::default();
    f.plan(|p| p.offered = offered.to_vec());
    f
}

fn run_cmd(tx: &mpsc::Sender<CommandMsg>, name: &str) -> Run {
    let (reply, rx) = oneshot::channel();
    tx.try_send(CommandMsg::Run {
        name: name.into(),
        self_test: crate::commands::SelfTestCtx::default(),
        reply,
    })
    .unwrap();
    rx
}

async fn done(rx: Run) -> Result<(), CommandRefusal> {
    tokio::time::timeout(S(300), rx)
        .await
        .expect("no answer")
        .expect("reply dropped")
}

async fn online_cmds(f: &Fake) -> (Handle, Rx, mpsc::Sender<CommandMsg>) {
    let (h, mut rx, _ev, _d, tx) = start_cmds(
        Arc::new(f.clone()),
        key(),
        watch::channel(WorkerSettings::default()).1,
        false,
        None,
    );
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    (h, rx, tx)
}

#[tokio::test(start_paused = true)]
async fn an_offered_command_runs_and_the_next_status_read_follows_at_once() {
    let f = cmd_fake(&[offer("beeper.mute")]);
    let (_h, _rx, tx) = online_cmds(&f).await;
    sleep(S(1)).await;
    let before = f.plan(|p| p.status_at.len());
    assert_eq!(done(run_cmd(&tx, "beeper.mute")).await, Ok(()));
    sleep(Duration::from_millis(1)).await;
    assert_eq!(f.plan(|p| p.written.clone()), ["beeper.mute"]);
    let (end, reads) = f.plan(|p| (p.write_spans[0].1, p.status_at.clone()));
    let next = reads[before..].iter().find(|t| **t >= end).expect("a read");
    assert!(
        *next - end < S(1),
        "the read came {:?} after the write, not at the next poll",
        *next - end
    );
}

#[tokio::test(start_paused = true)]
async fn each_refusal_has_its_reason_and_writes_nothing() {
    let f = cmd_fake(&[offer("beeper.mute")]);
    let (_h, _rx, tx) = online_cmds(&f).await;
    assert_eq!(
        done(run_cmd(&tx, "shutdown.now")).await,
        Err(Refusal::UnknownCommand)
    );
    assert_eq!(
        done(run_cmd(&tx, "beeper.enable")).await,
        Err(Refusal::NotOffered)
    );
    assert!(f.plan(|p| p.written.is_empty()));
}

#[tokio::test(start_paused = true)]
async fn a_write_that_was_not_sent_says_not_sent_with_the_driver_class() {
    use rupsd_types::command::{CommandFailure, Sent};
    let f = cmd_fake(&[offer("beeper.mute")]);
    f.plan(|p| {
        p.write_results.push_back(Err(CommandFailure {
            sent: Sent::No,
            error: derr(ErrorClass::Busy, "refused"),
        }));
    });
    let (_h, _rx, tx) = online_cmds(&f).await;
    let Err(Refusal::NotSent { class, detail }) = done(run_cmd(&tx, "beeper.mute")).await else {
        panic!("expected not_sent");
    };
    assert_eq!(class, ErrorClass::Busy);
    assert!(detail.contains("refused"), "{detail}");
}

#[tokio::test(start_paused = true)]
async fn a_write_that_may_have_landed_says_outcome_unknown() {
    use rupsd_types::command::{CommandFailure, Sent};
    let f = cmd_fake(&[offer("beeper.mute")]);
    f.plan(|p| {
        p.write_results.push_back(Err(CommandFailure {
            sent: Sent::Maybe,
            error: derr(ErrorClass::Timeout, "no answer"),
        }));
    });
    let (_h, _rx, tx) = online_cmds(&f).await;
    let Err(Refusal::OutcomeUnknown { class, detail }) = done(run_cmd(&tx, "beeper.mute")).await
    else {
        panic!("expected outcome_unknown");
    };
    assert_eq!(class, ErrorClass::Timeout);
    assert!(detail.contains("no answer"), "{detail}");
}

#[tokio::test(start_paused = true)]
async fn a_self_test_is_refused_on_battery_and_a_beeper_command_is_not() {
    let f = cmd_fake(&[offer("test.battery.start.quick"), offer("beeper.mute")]);
    let (_h, mut rx, _ev, _d, tx) = start_cmds(
        Arc::new(f.clone()),
        key(),
        watch::channel(WorkerSettings::default()).1,
        true,
        None,
    );
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    assert_eq!(
        done(run_cmd(&tx, "test.battery.start.quick")).await,
        Err(Refusal::OnBattery)
    );
    assert!(f.plan(|p| p.written.is_empty()));
    assert_eq!(done(run_cmd(&tx, "beeper.mute")).await, Ok(()));
}

#[tokio::test(start_paused = true)]
async fn a_write_gets_a_budget_inside_two_thirds_of_stale_after() {
    let f = cmd_fake(&[offer("beeper.mute")]);
    let s = WorkerSettings {
        poll_interval: S(10),
        stale_after: S(12),
        ..WorkerSettings::default()
    };
    let (_h, mut rx, _ev, _d, tx) =
        start_cmds(Arc::new(f.clone()), key(), watch::channel(s).1, false, None);
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    // Two seconds after the last read: 8 s - 2 s is left.
    sleep(S(2)).await;
    assert_eq!(done(run_cmd(&tx, "beeper.mute")).await, Ok(()));
    let b = f.plan(|p| p.write_budgets.clone());
    assert_eq!(b.len(), 1);
    assert!(b[0] <= S(6) && b[0] >= S(5), "{b:?}");
    // Nine seconds after the read that followed, the budget is gone: the device is
    // not touched, and the next status read is not delayed by a write.
    sleep(S(9)).await;
    let r = done(run_cmd(&tx, "beeper.mute")).await;
    let Err(Refusal::NotSent { .. }) = r else {
        panic!("expected not_sent, got {r:?}");
    };
    assert_eq!(f.plan(|p| p.written.len()), 1, "the second was not sent");
}

/// On battery a fast value must stay fresh: a write may
/// stretch one poll only by the slack `stale_after` leaves over the
/// worst case the load check proves. Here (2 s + 2 s) x 3 + 2 s = 14 s
/// of 15 s: 1 s.
#[tokio::test(start_paused = true)]
async fn on_battery_a_write_gets_only_the_fast_value_slack() {
    let s = WorkerSettings {
        on_battery_interval: S(2),
        cycle_budget: S(2),
        stale_after: S(15),
        ..WorkerSettings::default()
    };
    for (on_battery, cap) in [(true, true), (false, false)] {
        let f = cmd_fake(&[offer("beeper.mute")]);
        let (_h, mut rx, _ev, _d, tx) = start_cmds(
            Arc::new(f.clone()),
            key(),
            watch::channel(s).1,
            on_battery,
            None,
        );
        until(&mut rx, |v| v.state == LifecycleState::Online).await;
        assert_eq!(done(run_cmd(&tx, "beeper.mute")).await, Ok(()));
        let b = f.plan(|p| p.write_budgets.clone());
        assert_eq!(b.len(), 1);
        if cap {
            assert_eq!(b[0], S(1), "on battery: {b:?}");
        } else {
            assert!(b[0] > S(5), "on line the slack does not apply: {b:?}");
        }
    }
}

/// With no slack at all on battery the write is not sent, and the
/// refusal says why.
#[tokio::test(start_paused = true)]
async fn on_battery_with_no_slack_a_write_is_not_sent() {
    let s = WorkerSettings {
        on_battery_interval: S(2),
        cycle_budget: S(2),
        stale_after: S(14),
        ..WorkerSettings::default()
    };
    let f = cmd_fake(&[offer("beeper.mute")]);
    let (_h, mut rx, _ev, _d, tx) =
        start_cmds(Arc::new(f.clone()), key(), watch::channel(s).1, true, None);
    until(&mut rx, |v| v.state == LifecycleState::Online).await;
    let r = done(run_cmd(&tx, "beeper.mute")).await;
    let Err(Refusal::NotSent { detail, .. }) = r else {
        panic!("expected not_sent, got {r:?}");
    };
    assert!(detail.contains("on battery"), "{detail}");
    assert!(f.plan(|p| p.written.is_empty()));
}

#[tokio::test(start_paused = true)]
async fn a_busy_worker_queues_a_few_and_then_says_full() {
    let f = cmd_fake(&[offer("beeper.mute")]);
    f.plan(|p| p.write_cost = S(3));
    let (_h, _rx, tx) = online_cmds(&f).await;
    let first = run_cmd(&tx, "beeper.mute");
    // The worker takes the first and sits in its write.
    sleep(S(1)).await;
    let mut queued = vec![first];
    for _ in 0..COMMAND_QUEUE {
        queued.push(run_cmd(&tx, "beeper.mute"));
    }
    let (reply, _rx2) = oneshot::channel();
    let full = tx.try_send(CommandMsg::Run {
        name: "beeper.mute".into(),
        self_test: crate::commands::SelfTestCtx::default(),
        reply,
    });
    assert!(
        matches!(full, Err(mpsc::error::TrySendError::Full(_))),
        "one more than the queue holds is refused at once"
    );
    for q in queued {
        assert_eq!(done(q).await, Ok(()));
    }
    assert_eq!(f.plan(|p| p.written.len()), 1 + COMMAND_QUEUE);
}

#[tokio::test(start_paused = true)]
async fn a_worker_that_cannot_read_the_device_says_device_offline() {
    let f = cmd_fake(&[offer("beeper.mute")]);
    f.plan(|p| {
        p.reads.push_back(Err(derr(ErrorClass::Timeout, "x")));
        p.hang_recover = true;
    });
    let (_h, mut rx, _ev, _d, tx) = start_cmds(
        Arc::new(f.clone()),
        key(),
        watch::channel(WorkerSettings {
            reopen_after_failures: 1,
            ..WorkerSettings::default()
        })
        .1,
        false,
        None,
    );
    until(&mut rx, |v| {
        matches!(v.state, LifecycleState::Recovering { .. })
    })
    .await;
    assert_eq!(
        done(run_cmd(&tx, "beeper.mute")).await,
        Err(Refusal::DeviceOffline)
    );
    assert_eq!(
        done(run_cmd(&tx, "nope")).await,
        Err(Refusal::UnknownCommand)
    );
    assert!(f.plan(|p| p.written.is_empty()));
}

#[tokio::test(start_paused = true)]
async fn a_write_never_overlaps_a_status_read_and_they_go_one_at_a_time() {
    let f = cmd_fake(&[offer("beeper.mute"), offer("beeper.enable")]);
    f.plan(|p| p.write_cost = S(3));
    let (_h, _rx, tx) = online_cmds(&f).await;
    let a = run_cmd(&tx, "beeper.mute");
    let b = run_cmd(&tx, "beeper.enable");
    assert_eq!(done(a).await, Ok(()));
    assert_eq!(done(b).await, Ok(()));
    sleep(S(20)).await;
    let (spans, reads, written) = f.plan(|p| {
        (
            p.write_spans.clone(),
            p.status_at.clone(),
            p.written.clone(),
        )
    });
    assert_eq!(written, ["beeper.mute", "beeper.enable"], "in order");
    assert_eq!(spans.len(), 2);
    assert!(spans[0].1 <= spans[1].0, "one at a time: {spans:?}");
    for (start, end) in spans {
        assert!(
            reads.iter().all(|t| *t <= start || *t >= end),
            "a status read started inside the write {start:?}..{end:?}: {reads:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_command_nobody_waits_for_is_not_written() {
    let f = cmd_fake(&[offer("beeper.mute")]);
    let (_h, _rx, tx) = online_cmds(&f).await;
    drop(run_cmd(&tx, "beeper.mute"));
    sleep(S(30)).await;
    assert!(f.plan(|p| p.written.is_empty()), "the caller gave up");
}

#[tokio::test(start_paused = true)]
async fn the_profile_mappings_reach_the_connection_before_a_command() {
    let f = cmd_fake(&[offer("beeper.mute")]);
    let (_h, _rx, tx) = online_cmds(&f).await;
    let m = rupsd_types::command::CommandMapping {
        name: "beeper.mute".into(),
        write: vec!["x".into()],
        value: 1,
        readback: rupsd_types::command::ReadBack::Written,
    };
    tx.try_send(CommandMsg::Mappings(vec![m])).unwrap();
    assert_eq!(done(run_cmd(&tx, "beeper.mute")).await, Ok(()));
    assert_eq!(f.plan(|p| p.mappings.clone()), [["beeper.mute"]]);
}

/// The profile's driver data goes to the connection before its mappings,
/// and before the next read; when the driver says its reads change, that
/// read is a full one, otherwise the status read as usual.
#[tokio::test(start_paused = true)]
async fn driver_data_comes_first_and_a_change_brings_a_full_read() {
    for (changes, next) in [(false, "status"), (true, "full")] {
        let f = cmd_fake(&[]);
        f.plan(|p| p.data_changes = changes);
        let (_h, _rx, tx) = online_cmds(&f).await;
        sleep(S(1)).await;
        tx.try_send(CommandMsg::DriverData(vec![serde_json::json!({})]))
            .unwrap();
        tx.try_send(CommandMsg::Mappings(Vec::new())).unwrap();
        let after = |p: &mut Plan| {
            let i = p.log.iter().position(|e| *e == "data")?;
            p.log.get(i..i + 3).map(<[_]>::to_vec)
        };
        let mut got = None;
        for _ in 0..1000 {
            got = f.plan(after);
            if got.is_some() {
                break;
            }
            tokio::task::yield_now().await;
            sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            got.unwrap(),
            ["data", "mappings", next],
            "changes: {changes}"
        );
    }
}

/// Profile data that arrives while a read is in flight is taken with the
/// queue at the next turn and applied before a command runs.
#[tokio::test(start_paused = true)]
async fn driver_data_queued_with_a_command_goes_first() {
    let f = cmd_fake(&[offer("beeper.mute")]);
    f.plan(|p| p.data_changes = true);
    let (_h, _rx, tx) = online_cmds(&f).await;
    tx.try_send(CommandMsg::DriverData(vec![serde_json::json!({})]))
        .unwrap();
    assert_eq!(done(run_cmd(&tx, "beeper.mute")).await, Ok(()));
    assert_eq!(f.plan(|p| p.written.clone()), ["beeper.mute"]);
    let first_read = |p: &mut Plan| {
        let i = p.log.iter().position(|e| *e == "data")?;
        p.log[i..]
            .iter()
            .copied()
            .find(|e| *e == "status" || *e == "full")
    };
    let mut got = None;
    for _ in 0..1000 {
        got = f.plan(first_read);
        if got.is_some() {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(got, Some("full"), "{:?}", f.plan(|p| p.log.clone()));
}

#[tokio::test(start_paused = true)]
async fn the_listing_shows_every_command_with_its_state() {
    let f = cmd_fake(&[offer("beeper.mute"), offer("beeper.disable")]);
    let (_h, _rx, tx) = online_cmds(&f).await;
    let (reply, rx) = oneshot::channel();
    tx.try_send(CommandMsg::List { reply }).unwrap();
    let l = tokio::time::timeout(S(300), rx)
        .await
        .expect("no answer")
        .expect("dropped")
        .unwrap();
    let got: Vec<_> = l.iter().map(|(n, s)| (n.as_str(), s.as_str())).collect();
    assert_eq!(got[1], ("beeper.disable", "allowed"));
    assert_eq!(got[2], ("beeper.mute", "allowed"));
    assert_eq!(got[3], ("test.battery.start.quick", "not_offered"));
}
