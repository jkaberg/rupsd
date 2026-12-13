//! The daemon end to end against fakes: a `SimBus` with the PPC fixture,
//! a recording `Logind`, fake hosts, temp dirs, and tokio's paused clock.
//! Nothing here touches the real USB bus, D-Bus, `/proc`, `/run` or the
//! network.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::worker::WorkerView;
use rupsd_action_host::{Logind, LogindAnswer};
use rupsd_driver_hid::descriptor::ReportKind;
use rupsd_driver_hid::discover::Probe;
use rupsd_driver_hid::dump::HostSummary;
use rupsd_driver_hid::fixture::HidFixture;
use rupsd_driver_hid::sim::{Fault, Script, SimBus, SimDevice, SimInterface};
use rupsd_model::settings::{DeviceInputs, resolve_device};
use rupsd_output_mqtt::adapter::{Link, Outbox, RumqttLink, RumqttOutbox, SendError, Wire};
use rupsd_output_mqtt::publisher::Publish;
use rupsd_types::SourceSettings;
use rupsd_types::{
    ActionProgress, CommitRecord, Event, EventName, PersistedSource, PersistedState, Power,
    Rfc3339, Stage,
};
use rupsd_types::{
    BootTime, DeviceKey, DeviceView, FieldPath, LifecycleState, RawField, RawSnapshot, RawValue,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::control::testutil::Dir;
use crate::hostenv::{BootIdError, Heartbeat, HostEnv, HostKind, LogFormat, StateDirStatus, Sys};

const BOOT: &str = "11111111-2222-3333-4444-555555555555";
const OTHER_BOOT: &str = "99999999-2222-3333-4444-555555555555";

// ---- fakes -----------------------------------------------------------

#[derive(Debug, Default)]
struct LogindState {
    answer: Mutex<Option<LogindAnswer>>,
    power_off_error: Mutex<Option<String>>,
    check_delay: Mutex<Duration>,
    power_offs: AtomicU32,
    /// What the store holds, read at each power_off call.
    probe: Mutex<Option<Arc<AtomicU32>>>,
    probed: Mutex<Vec<u32>>,
}

/// Records every call; answers `CanPowerOff` as told (default `yes`).
#[derive(Debug, Clone, Default)]
struct FakeLogind(Arc<LogindState>);

impl FakeLogind {
    fn answer(&self, a: LogindAnswer) {
        *self.0.answer.lock().unwrap() = Some(a);
    }
    fn fail_power_off(&self, msg: &str) {
        *self.0.power_off_error.lock().unwrap() = Some(msg.into());
    }
    fn slow_check(&self, d: Duration) {
        *self.0.check_delay.lock().unwrap() = d;
    }
    fn power_offs(&self) -> u32 {
        self.0.power_offs.load(Ordering::SeqCst)
    }
}

impl Logind for FakeLogind {
    async fn can_power_off(&self) -> LogindAnswer {
        let delay = *self.0.check_delay.lock().unwrap();
        tokio::time::sleep(delay).await;
        self.0
            .answer
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(LogindAnswer::Yes)
    }
    async fn power_off(&self) -> Result<(), String> {
        self.0.power_offs.fetch_add(1, Ordering::SeqCst);
        if let Some(p) = self.0.probe.lock().unwrap().as_ref() {
            self.0.probed.lock().unwrap().push(p.load(Ordering::SeqCst));
        }
        match self.0.power_off_error.lock().unwrap().clone() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

#[derive(Debug)]
pub(super) struct FakeHost {
    state: StateDirStatus,
    boot_id: Result<String, BootIdError>,
    ready: AtomicU32,
    pub(super) dogs: AtomicU32,
    period: Option<Duration>,
}

impl FakeHost {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: StateDirStatus::Writable,
            boot_id: Ok(BOOT.into()),
            ready: AtomicU32::new(0),
            dogs: AtomicU32::new(0),
            period: None,
        })
    }
    fn with_state(state: StateDirStatus) -> Arc<Self> {
        Arc::new(Self {
            state,
            boot_id: Ok(BOOT.into()),
            ready: AtomicU32::new(0),
            dogs: AtomicU32::new(0),
            period: None,
        })
    }
    fn with_boot(boot_id: &str) -> Arc<Self> {
        Arc::new(Self {
            state: StateDirStatus::Writable,
            boot_id: Ok(boot_id.into()),
            ready: AtomicU32::new(0),
            dogs: AtomicU32::new(0),
            period: None,
        })
    }
}

impl HostEnv for FakeHost {
    fn kind(&self) -> HostKind {
        HostKind::Docker
    }
    fn notify_ready(&self) {
        self.ready.fetch_add(1, Ordering::SeqCst);
    }
    fn notify_watchdog(&self) {
        self.dogs.fetch_add(1, Ordering::SeqCst);
    }
    fn watchdog_period(&self) -> Option<Duration> {
        self.period
    }
    fn boot_id(&self) -> Result<String, BootIdError> {
        self.boot_id.clone()
    }
    fn state_dir_check(&self, _path: &Path) -> StateDirStatus {
        self.state.clone()
    }
    fn log_format(&self) -> LogFormat {
        LogFormat::Json
    }
}

/// A `Sys` over a temp dir: env from a map, the boot id from memory,
/// datagrams really sent (to a socket the test bound).
#[derive(Debug)]
struct TestSys {
    env: BTreeMap<String, String>,
}

impl Sys for TestSys {
    fn env(&self, key: &str) -> Option<String> {
        self.env.get(key).cloned()
    }
    fn read_to_string(&self, path: &Path) -> std::io::Result<String> {
        if path == Path::new(crate::hostenv::BOOT_ID_PATH) {
            Ok(format!("{BOOT}\n"))
        } else {
            Err(std::io::ErrorKind::NotFound.into())
        }
    }
    fn exists(&self, _path: &Path) -> bool {
        false
    }
    fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }
    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
        std::fs::canonicalize(path)
    }
    fn pid(&self) -> u32 {
        std::process::id()
    }
    fn write_test(&self, dir: &Path) -> std::io::Result<()> {
        let probe = dir.join(".probe");
        std::fs::write(&probe, b"ok")?;
        std::fs::remove_file(probe)
    }
    fn send_datagram(&self, addr: &str, data: &[u8]) -> std::io::Result<()> {
        let sock = std::os::unix::net::UnixDatagram::unbound()?;
        sock.send_to(data, addr).map(|_| ())
    }
}

// ---- rig -------------------------------------------------------------

fn ppc() -> String {
    std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/powerwalker/06da-ffff-vi-1200-shl/replay.dump"
    ))
    .unwrap()
}

/// The PPC fixture with mains gone and the low-battery flag set.
fn ppc_outage() -> String {
    ppc()
        .lines()
        .map(|l| {
            if l.starts_with("FEAT 01:") || l.starts_with("INPUT 01:") {
                let (head, _) = l.split_once(": ").unwrap();
                format!("{head}: 01 00 01 00 01 01 00 00")
            } else {
                l.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

fn sim_device(text: &str) -> SimDevice {
    SimDevice::new(HidFixture::parse(text).unwrap(), Script::new())
}

type TestDeps = Deps<SimBus, FakeLogind, RumqttLink, RumqttOutbox>;

struct Rig {
    dir: Dir,
    bus: SimBus,
    clock: Arc<TokioClock>,
    logind: FakeLogind,
    events: broadcast::Sender<Event>,
    heartbeat: Heartbeat,
    cancel: CancellationToken,
    seen: Vec<Event>,
    rx: broadcast::Receiver<Event>,
    /// The injected SIGHUP.
    hup: mpsc::UnboundedSender<()>,
    hup_rx: Mutex<Option<mpsc::UnboundedReceiver<()>>>,
}

impl Rig {
    /// `yaml` is `rupsd.yaml`; with the PPC on the bus at port 1-5.
    fn new(tag: &str, yaml: Option<&str>) -> Rig {
        let dir = Dir::new(&format!("d-{tag}"));
        for sub in ["config", "state"] {
            std::fs::create_dir_all(dir.path().join(sub)).unwrap();
        }
        if let Some(y) = yaml {
            std::fs::write(dir.path().join("config/rupsd.yaml"), y).unwrap();
        }
        let bus = SimBus::new();
        bus.add("1-5", sim_device(&ppc()));
        let (events, rx) = broadcast::channel(1024);
        let (hup, hup_rx) = mpsc::unbounded_channel();
        Rig {
            dir,
            bus,
            clock: Arc::new(TokioClock::new(1_800_000_000)),
            logind: FakeLogind::default(),
            events,
            heartbeat: Heartbeat::default(),
            cancel: CancellationToken::new(),
            seen: Vec::new(),
            rx,
            hup,
            hup_rx: Mutex::new(Some(hup_rx)),
        }
    }

    fn paths(&self) -> Paths {
        let p = self.dir.path();
        Paths {
            config_dir: p.join("config"),
            state_dir: p.join("state"),
            socket: p.join("rupsd.sock"),
            profiles_dir: p.join("profiles.d"),
            rtc_alarm: p.join("wakealarm"),
        }
    }

    fn state_file(&self) -> PathBuf {
        self.dir.path().join("state/state.json")
    }

    fn deps(&self, host: Arc<dyn HostEnv>) -> TestDeps {
        self.deps_with(host, None)
    }

    fn deps_with<L: Link, O: Outbox>(
        &self,
        host: Arc<dyn HostEnv>,
        mqtt: Option<MqttFactory<L, O>>,
    ) -> Deps<SimBus, FakeLogind, L, O> {
        Deps {
            bus: self.bus.clone(),
            logind: self.logind.clone(),
            systemd: Arc::new(rupsd_action_host::NoSystemd),
            host,
            paths: self.paths(),
            clock: self.clock.clone(),
            hostname: None,
            host_summary: HostSummary {
                kernel: "test-kernel".into(),
                distro: "testix".into(),
                rupsd_version: "0.0.0-test".into(),
                node_id: "unset".into(),
            },
            picked: None,
            mqtt,
            events: self.events.clone(),
            heartbeat: self.heartbeat.clone(),
            on_hang: Some(Box::new(|| panic!("watchdog fired"))),
            reload: self.hup_rx.lock().unwrap().take(),
        }
    }

    fn start(&self, host: Arc<dyn HostEnv>) -> tokio::task::JoinHandle<Result<(), StartupError>> {
        tokio::spawn(run(self.deps(host), self.cancel.clone()))
    }

    /// Let `secs` of virtual time pass, giving blocking work (state file
    /// writes) real time to finish between the seconds.
    async fn advance(&mut self, secs: u64) {
        for _ in 0..secs {
            tokio::time::sleep(Duration::from_secs(1)).await;
            std::thread::sleep(Duration::from_millis(2));
            self.collect();
        }
    }

    fn collect(&mut self) {
        while let Ok(e) = self.rx.try_recv() {
            self.seen.push(e);
        }
    }

    /// Advance until an event named `name` was seen, at most `max` s.
    async fn until(&mut self, name: EventName, max: u64) -> Event {
        for _ in 0..max {
            self.collect();
            if let Some(e) = self.seen.iter().find(|e| e.name == name) {
                return e.clone();
            }
            self.advance(1).await;
        }
        self.collect();
        self.seen
            .iter()
            .find(|e| e.name == name)
            .cloned()
            .unwrap_or_else(|| panic!("no {name:?} in {:?}", self.names()))
    }

    fn names(&self) -> Vec<&'static str> {
        self.seen.iter().map(|e| e.name.as_str()).collect()
    }

    fn count(&self, name: EventName) -> usize {
        self.seen.iter().filter(|e| e.name == name).count()
    }

    /// Request `line` on the control socket; the one-line reply.
    async fn ask(&self, line: &str) -> Value {
        let s = UnixStream::connect(self.paths().socket).await.unwrap();
        let (r, mut w) = s.into_split();
        w.write_all(format!("{line}\n").as_bytes()).await.unwrap();
        let mut reply = String::new();
        BufReader::new(r).read_line(&mut reply).await.unwrap();
        serde_json::from_str(&reply).unwrap()
    }

    async fn status(&self) -> Value {
        self.ask(r#"{"v":1,"id":"1","op":"status"}"#).await
    }

    async fn finish(&self, task: tokio::task::JoinHandle<Result<(), StartupError>>) {
        self.cancel.cancel();
        task.await.unwrap().unwrap();
    }
}

const ENABLED: &str = "schema: 1\nnode: testnode\nactions:\n  poweroff:\n    enabled: true\n";
const DRY: &str = "schema: 1\nnode: testnode\n";

/// `names` appear in `seen` in this order (other events may lie between).
fn in_order(seen: &[&str], names: &[&str]) {
    let mut at = 0;
    for want in names {
        match seen[at..].iter().position(|n| n == want) {
            Some(i) => at += i + 1,
            None => panic!("{want} not found after position {at} in {seen:?}"),
        }
    }
}

fn payload<'a>(e: &'a Event, key: &str) -> &'a Value {
    e.payload.get(key).unwrap_or(&Value::Null)
}

fn live_record(boot: &str, attempts: u32) -> CommitRecord {
    CommitRecord::Live {
        boot_id: boot.into(),
        reason: "restored test".into(),
        committed_at: Rfc3339("2026-12-09T10:00:00Z".into()),
        committed_boottime: None,
        hook_budget_ms: None,
        early_starts: 0,
        actions: BTreeMap::from([(
            "poweroff".to_owned(),
            ActionProgress {
                stage: Stage::PowerOff,
                attempts,
                done: false,
                last_error: None,
            },
        )]),
    }
}

fn write_state(rig: &Rig, boot: &str, commit: Option<CommitRecord>) {
    let mut st = PersistedState::new(boot);
    st.written_at = Rfc3339("2026-12-09T10:00:00Z".into());
    st.sources = vec![PersistedSource {
        name: "ups".into(),
        key: "hid:06da:ffff@1-5".into(),
        power_value: 1,
        last_power: Power::OnLine,
        on_battery_since: None,
        last_ok: None,
    }];
    st.commit = commit;
    std::fs::write(rig.state_file(), serde_json::to_vec(&st).unwrap()).unwrap();
}

fn read_state(rig: &Rig) -> Value {
    serde_json::from_slice(&std::fs::read(rig.state_file()).unwrap()).unwrap()
}

// ---- tests -----------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn no_config_gives_one_ups_named_ups_in_dry_run() {
    let mut rig = Rig::new("noconfig", None);
    // Docker needs a node name; the plain-host default is the hostname.
    std::fs::write(rig.dir.path().join("config/rupsd.yaml"), DRY).unwrap();
    std::fs::remove_file(rig.dir.path().join("config/rupsd.yaml")).unwrap();
    let mut deps = rig.deps(FakeHost::new());
    deps.hostname = Some("box".into());
    let host = Arc::new(TestSys {
        env: BTreeMap::new(),
    });
    deps.host = Arc::from(crate::hostenv::build(HostKind::Plain, host));
    let task = tokio::spawn(run(deps, rig.cancel.clone()));
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(3).await;
    let st = rig.status().await;
    assert_eq!(st["ok"], json!(true), "{st}");
    let devices = st["result"]["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 1, "{st}");
    assert_eq!(devices[0]["name"], json!("ups"));
    assert_eq!(devices[0]["lifecycle"], json!("online"));
    let policy = &st["result"]["policy"];
    assert_eq!(policy["sources"][0]["name"], json!("ups"));
    assert_eq!(policy["sources"][0]["last_power"], json!("on_line"));
    assert_eq!(policy["actions"][0]["name"], json!("poweroff"));
    assert_eq!(policy["actions"][0]["enabled"], json!(false));
    assert_eq!(rig.logind.power_offs(), 0);
    rig.finish(task).await;
}

/// A unit whose first HID interface is a vendor one and whose second is
/// the power device (the 10af:0002 layout): the daemon opens the second
/// and reads it.
#[tokio::test(start_paused = true)]
async fn the_power_device_interface_is_read_when_a_vendor_one_comes_first() {
    let mut rig = Rig::new("pdcif", Some(DRY));
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/liebert/10af-0002-psi5/replay.dump"
    ))
    .unwrap();
    let fx = HidFixture::parse(&text).unwrap();
    let pdc = fx.descriptor.clone();
    // Vendor page application collection, one feature byte.
    let vendor = vec![
        0x06, 0x00, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x09, 0x02, 0x75, 0x08, 0x95, 0x01, 0xB1, 0x02,
        0xC0,
    ];
    let hid = |number, probe| SimInterface {
        number,
        class: 3,
        probe: Probe::Descriptor(probe),
    };
    rig.bus.add(
        "1-5",
        SimDevice::new(fx, Script::new()).with_interfaces(vec![hid(0, vendor), hid(1, pdc)], 1),
    );
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(3).await;
    let st = rig.status().await;
    let devices = st["result"]["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 1, "{st}");
    assert_eq!(devices[0]["lifecycle"], json!("online"), "{st}");
    assert_eq!(
        st["result"]["policy"]["sources"][0]["last_power"],
        json!("on_line"),
        "{st}"
    );
    assert_eq!(rig.bus.opened_interface("1-5"), Some(1));
    rig.finish(task).await;
}

/// The PowerWalker has one HID interface: it opens on it with no probe,
/// exactly as before the interface choice.
#[tokio::test(start_paused = true)]
async fn a_single_interface_unit_opens_without_a_probe() {
    let mut rig = Rig::new("oneif", Some(DRY));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(3).await;
    let st = rig.status().await;
    assert_eq!(
        st["result"]["devices"][0]["lifecycle"],
        json!("online"),
        "{st}"
    );
    assert_eq!(rig.bus.opened_interface("1-5"), Some(0));
    assert_eq!(rig.bus.probes("1-5"), 0);
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn an_outage_in_dry_run_commits_dry_and_never_powers_off() {
    let mut rig = Rig::new("dryoutage", Some(DRY));
    let task = rig.start(FakeHost::new());
    rig.advance(4).await;
    rig.bus.add("1-5", sim_device(&ppc_outage()));
    let done = rig.until(EventName::ShutdownCommitted, 60).await;
    assert_eq!(payload(&done, "mode"), &json!("dry_run"));
    in_order(
        &rig.names(),
        &[
            "on_battery",
            "outage_confirmed",
            "source_critical",
            "shutdown_pending",
            "shutdown_committed",
        ],
    );
    assert!(!rig.names().contains(&"comms_lost"), "{:?}", rig.names());
    rig.advance(5).await;
    assert_eq!(rig.logind.power_offs(), 0, "dry-run must not power off");
    let st = rig.status().await;
    assert_eq!(st["result"]["policy"]["commit"]["mode"], json!("dry_run"));
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn enabled_with_a_passing_check_powers_off_exactly_once() {
    let mut rig = Rig::new("live", Some(ENABLED));
    let task = rig.start(FakeHost::new());
    let check = rig.until(EventName::ActionCheckPassed, 20).await;
    assert_eq!(payload(&check, "action"), &json!("poweroff"));
    rig.advance(3).await;
    rig.bus.add("1-5", sim_device(&ppc_outage()));
    let done = rig.until(EventName::ShutdownCommitted, 60).await;
    assert_eq!(payload(&done, "mode"), &json!("live"));
    assert!(!rig.names().contains(&"comms_lost"), "{:?}", rig.names());
    rig.advance(5).await;
    assert_eq!(rig.logind.power_offs(), 1);
    // The attempt count was persisted before the attempt.
    let st = read_state(&rig);
    assert_eq!(st["commit"]["mode"], json!("live"));
    assert_eq!(st["commit"]["actions"]["poweroff"]["attempts"], json!(1));
    assert_eq!(st["commit"]["boot_id"], json!(BOOT));
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn failed_power_off_attempts_are_events() {
    let mut rig = Rig::new("failing", Some(ENABLED));
    rig.logind.fail_power_off("denied");
    let task = rig.start(FakeHost::new());
    rig.until(EventName::ActionCheckPassed, 20).await;
    rig.bus.add("1-5", sim_device(&ppc_outage()));
    let e = rig.until(EventName::ActionAttemptFailed, 80).await;
    assert_eq!(payload(&e, "action"), &json!("poweroff"));
    assert_eq!(payload(&e, "attempt"), &json!(1));
    assert_eq!(payload(&e, "error"), &json!("denied"));
    assert_eq!(payload(&e, "next"), &json!("retry"));
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_failing_check_keeps_dry_run_and_says_why() {
    let mut rig = Rig::new("nocheck", Some(ENABLED));
    rig.logind.answer(LogindAnswer::No);
    let task = rig.start(FakeHost::new());
    let e = rig.until(EventName::ActionCheckFailed, 20).await;
    assert_eq!(payload(&e, "action"), &json!("poweroff"));
    rig.advance(3).await;
    rig.bus.add("1-5", sim_device(&ppc_outage()));
    let done = rig.until(EventName::ShutdownCommitted, 80).await;
    assert_eq!(payload(&done, "mode"), &json!("dry_run"));
    rig.advance(3).await;
    assert_eq!(rig.logind.power_offs(), 0);
    let st = rig.status().await;
    assert_eq!(st["result"]["policy"]["actions"][0]["enabled"], json!(true));
    assert_eq!(
        st["result"]["policy"]["actions"][0]["check"]["ok"],
        json!(false)
    );
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_state_dir_that_does_not_persist_stays_in_dry_run() {
    let mut rig = Rig::new("notpersistent", Some(ENABLED));
    let host = FakeHost::with_state(StateDirStatus::NotPersistent("a tmpfs".into()));
    let task = rig.start(host);
    // The check itself still passes and is reported.
    rig.until(EventName::ActionCheckPassed, 20).await;
    rig.advance(3).await;
    rig.bus.add("1-5", sim_device(&ppc_outage()));
    let done = rig.until(EventName::ShutdownCommitted, 80).await;
    assert_eq!(payload(&done, "mode"), &json!("dry_run"));
    rig.advance(5).await;
    assert_eq!(rig.logind.power_offs(), 0);
    let st = rig.status().await;
    assert_eq!(
        st["result"]["policy"]["health"]["state"]["state"],
        json!("degraded")
    );
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_same_boot_live_commit_resumes_the_attempts() {
    let mut rig = Rig::new("resume", Some(ENABLED));
    write_state(&rig, BOOT, Some(live_record(BOOT, 2)));
    let task = rig.start(FakeHost::new());
    let done = rig.until(EventName::ShutdownCommitted, 20).await;
    assert_eq!(payload(&done, "mode"), &json!("live"));
    rig.advance(5).await;
    assert_eq!(rig.logind.power_offs(), 1, "attempt 3 resumed");
    let st = read_state(&rig);
    assert_eq!(st["commit"]["actions"]["poweroff"]["attempts"], json!(3));
    assert_eq!(st["commit"]["reason"], json!("restored test"));
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_commit_of_another_boot_is_logged_cleared_and_never_run() {
    let mut rig = Rig::new("otherboot", Some(ENABLED));
    write_state(&rig, OTHER_BOOT, Some(live_record(OTHER_BOOT, 1)));
    let task = rig.start(FakeHost::with_boot(BOOT));
    let e = rig.until(EventName::PreviousBootShutdown, 20).await;
    assert_eq!(payload(&e, "prev_boot_id"), &json!(OTHER_BOOT));
    assert_eq!(payload(&e, "reason"), &json!("restored test"));
    rig.advance(10).await;
    assert_eq!(rig.logind.power_offs(), 0);
    assert_eq!(rig.count(EventName::ShutdownCommitted), 0);
    let st = read_state(&rig);
    assert!(st["commit"].is_null(), "{st}");
    assert_eq!(st["boot_id"], json!(BOOT));
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn an_unreadable_boot_id_disables_restore() {
    let mut rig = Rig::new("noboot", Some(ENABLED));
    write_state(&rig, BOOT, Some(live_record(BOOT, 2)));
    let host = Arc::new(FakeHost {
        state: StateDirStatus::Writable,
        boot_id: Err(BootIdError::Empty),
        ready: AtomicU32::new(0),
        dogs: AtomicU32::new(0),
        period: None,
    });
    let task = rig.start(host);
    rig.advance(10).await;
    assert_eq!(rig.logind.power_offs(), 0, "no restore without a boot id");
    rig.finish(task).await;
}

const BAD_LINE3: &str = "schema: 1\nnode: testnode\nnode: other\n";
const GOOD_COPY: &str = "schema: 1\nnode: testnode\nactions:\n  poweroff:\n    enabled: true\npolicy:\n  charge_low: 40\n";

fn copy_path(rig: &Rig) -> PathBuf {
    rig.dir.path().join("state/rupsd.yaml.last-good")
}

#[tokio::test(start_paused = true)]
async fn a_bad_config_without_a_copy_exits_78() {
    for (tag, text) in [
        ("badschema", "schema: 9\n"),
        ("badkey", "schema: 1\nnot_a_key: 1\n"),
        ("badbound", "schema: 1\npolicy:\n  charge_low: 5\n"),
    ] {
        let rig = Rig::new(tag, Some(text));
        let err = rig.start(FakeHost::new()).await.unwrap().unwrap_err();
        assert!(matches!(err, StartupError::Config(_)), "{tag}: {err}");
        assert_eq!(err.daemon_exit_code(), 78, "{tag}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_bad_file_and_a_bad_copy_exit_78() {
    let rig = Rig::new("bothbad", Some(BAD_LINE3));
    std::fs::write(copy_path(&rig), "schema: 9\n").unwrap();
    let err = rig.start(FakeHost::new()).await.unwrap().unwrap_err();
    assert_eq!(err.daemon_exit_code(), 78, "{err}");
    assert_eq!(
        std::fs::read_to_string(copy_path(&rig)).unwrap(),
        "schema: 9\n"
    );
}

#[tokio::test(start_paused = true)]
async fn a_good_file_writes_the_last_good_copy_and_no_file_writes_none() {
    let mut rig = Rig::new("lg-write", Some(ENABLED));
    let task = rig.start(FakeHost::new());
    rig.advance(1).await;
    assert_eq!(std::fs::read_to_string(copy_path(&rig)).unwrap(), ENABLED);
    rig.finish(task).await;

    let mut rig = Rig::new("lg-none", None);
    let mut deps = rig.deps(FakeHost::new());
    deps.hostname = Some("box".into());
    deps.host = Arc::from(crate::hostenv::build(
        HostKind::Plain,
        Arc::new(TestSys {
            env: BTreeMap::new(),
        }),
    ));
    let task = tokio::spawn(run(deps, rig.cancel.clone()));
    rig.advance(1).await;
    assert!(!copy_path(&rig).exists());
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_bad_file_runs_on_the_copy_and_says_so() {
    let mut rig = Rig::new("lg-run", Some(BAD_LINE3));
    std::fs::write(copy_path(&rig), GOOD_COPY).unwrap();
    let task = rig.start(FakeHost::new());
    let e = rig.until(EventName::ConfigInvalid, 5).await;
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(2).await;
    assert_eq!(rig.count(EventName::ConfigInvalid), 1);
    assert_eq!(payload(&e, "line"), &json!(3));
    assert!(payload(&e, "error").as_str().unwrap().contains("line 3"));
    assert!(
        payload(&e, "last_good_loaded_at")
            .as_str()
            .unwrap()
            .ends_with('Z')
    );
    let st = rig.status().await;
    assert_eq!(
        st["result"]["policy"]["health"]["config"]["state"],
        json!("degraded"),
        "{st}"
    );
    // The copy's poweroff setting is the one in force.
    assert_eq!(
        st["result"]["policy"]["actions"][0]["enabled"],
        json!(true),
        "{st}"
    );
    let r = rig
        .ask(r#"{"v":1,"id":"e","op":"explain","args":{"device":"ups","key":"policy.charge_low"}}"#)
        .await;
    assert_eq!(r["result"]["config"]["source"], json!("last_good"), "{r}");
    assert!(
        r["result"]["config"]["error"]
            .as_str()
            .unwrap()
            .contains("line 3")
    );
    assert_eq!(r["result"]["settings"][0]["value"], json!("40"), "{r}");
    rig.finish(task).await;
    assert_eq!(std::fs::read_to_string(copy_path(&rig)).unwrap(), GOOD_COPY);
}

#[tokio::test(start_paused = true)]
async fn a_bound_error_falls_back_and_omits_the_line() {
    let mut rig = Rig::new(
        "lg-bound",
        Some("schema: 1\nnode: testnode\npolicy:\n  charge_low: 5\n"),
    );
    std::fs::write(copy_path(&rig), GOOD_COPY).unwrap();
    let task = rig.start(FakeHost::new());
    let e = rig.until(EventName::ConfigInvalid, 5).await;
    assert!(e.payload.get("line").is_none(), "{e:?}");
    assert!(
        payload(&e, "error")
            .as_str()
            .unwrap()
            .contains("charge_low")
    );
    rig.finish(task).await;
}

#[test]
fn runtime_comes_from_the_copy_when_the_file_is_bad() {
    let rig = Rig::new("lg-runtime", Some(BAD_LINE3));
    std::fs::write(copy_path(&rig), "schema: 1\nnode: n\nruntime: docker\n").unwrap();
    let picked = config::pick(&rig.paths()).unwrap();
    let host = picked.host();
    assert_eq!(
        host.get("runtime").map(|r| r.value.clone()),
        Some(rupsd_model::settings::SettingValue::Str("docker".into()))
    );
    std::fs::remove_file(copy_path(&rig)).unwrap();
    assert!(config::pick(&rig.paths()).is_err());
}

#[tokio::test(start_paused = true)]
async fn a_bad_profile_file_is_skipped_and_the_daemon_starts() {
    let mut rig = Rig::new("badprofile", Some(DRY));
    let pd = rig.dir.path().join("profiles.d");
    std::fs::create_dir_all(&pd).unwrap();
    std::fs::write(pd.join("broken.yaml"), "id: [not, a, profile\n").unwrap();
    let task = rig.start(FakeHost::new());
    let e = rig.until(EventName::DeviceAdded, 10).await;
    // The embedded profile still matches.
    assert!(!payload(&e, "profile").is_null(), "{e:?}");
    assert_eq!(rig.count(EventName::ConfigInvalid), 0);
    rig.finish(task).await;
}

fn load_with_profiles(tag: &str, files: &[(&str, &str)]) -> config::Config {
    let rig = Rig::new(tag, Some(DRY));
    let pd = rig.dir.path().join("profiles.d");
    std::fs::create_dir_all(&pd).unwrap();
    for (n, t) in files {
        let f = pd.join(n);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, t).unwrap();
    }
    let picked = config::pick(&rig.paths()).unwrap();
    config::load(&rig.paths(), picked, HostKind::Plain, Some("box")).unwrap()
}

const HEAD: &str = "schema: 1\nprofile_version: 2\ndriver: hid\nhid: {}\n";

#[test]
fn a_shadow_of_an_embedded_profile_with_a_missing_parent_is_skipped() {
    let shadow = format!("{HEAD}id: phoenixtec-ppc-hid\nabstract: true\nextends: nope\n");
    let cfg = load_with_profiles("shadow", &[("shadow.yaml", &shadow)]);
    assert!(
        cfg.db
            .get()
            .errors()
            .iter()
            .all(|i| i.source.contains("shadow")),
        "{:?}",
        cfg.db.get().errors()
    );
}

#[test]
fn a_profiles_d_cycle_and_a_missing_parent_are_skipped() {
    let a = format!("{HEAD}id: cyc-a\nextends: cyc-b\n");
    let b = format!("{HEAD}id: cyc-b\nextends: cyc-a\n");
    let c = format!("{HEAD}id: orphan\nextends: nope\n");
    let cfg = load_with_profiles("cycle", &[("a.yaml", &a), ("b.yaml", &b), ("c.yaml", &c)]);
    assert!(
        cfg.db.get().errors().is_empty(),
        "{:?}",
        cfg.db.get().errors()
    );
}

#[test]
fn profiles_d_reads_flat_files_and_one_level_of_brand_folders() {
    let flat = format!("{HEAD}id: user-flat\n");
    let brand = format!("{HEAD}id: user-brand\n");
    let deep = format!("{HEAD}id: user-too-deep\n");
    let cfg = load_with_profiles(
        "brandd",
        &[
            ("user-flat.yaml", &flat),
            ("acme/user-brand.yaml", &brand),
            ("acme/old/user-too-deep.yaml", &deep),
            ("acme/notes.txt", "not a profile"),
        ],
    );
    assert!(
        cfg.db.get().errors().is_empty(),
        "{:?}",
        cfg.db.get().errors()
    );
    let db = cfg.db.get();
    let ids: Vec<&str> = db.profiles().map(|p| p.id.as_str()).collect();
    assert!(ids.contains(&"user-flat"), "{ids:?}");
    assert!(ids.contains(&"user-brand"), "{ids:?}");
    assert!(!ids.contains(&"user-too-deep"), "{ids:?}");
}

#[test]
fn a_bad_profile_in_a_brand_folder_is_skipped() {
    let good = format!("{HEAD}id: user-good\n");
    let cfg = load_with_profiles(
        "brandbad",
        &[
            ("acme/broken.yaml", "id: [not, a, profile\n"),
            ("acme/user-good.yaml", &good),
        ],
    );
    assert!(
        cfg.db
            .get()
            .errors()
            .iter()
            .all(|i| i.source.contains("broken")),
        "{:?}",
        cfg.db.get().errors()
    );
    assert!(cfg.db.get().profiles().any(|p| p.id == "user-good"));
}

#[test]
fn a_yml_profile_is_not_loaded_and_is_logged() {
    let sink = LogSink::default();
    // See a_profile_that_breaks_the_stale_rule_keeps_the_defaults_and_logs.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _g = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(sink.clone())
            .with_ansi(false)
            .finish(),
    );
    tracing::callsite::rebuild_interest_cache();
    let p = format!("{HEAD}id: user-yml\n");
    let cfg = load_with_profiles(
        "brandyml",
        &[("user-yml.yml", &p), ("acme/user-yml2.yml", &p)],
    );
    assert!(!cfg.db.get().profiles().any(|p| p.id == "user-yml"));
    let log = sink.text();
    for f in ["user-yml.yml", "acme/user-yml2.yml"] {
        assert!(
            log.lines()
                .any(|l| l.contains("WARN") && l.contains(f) && l.contains(".yaml")),
            "{f}: {log}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn the_daemon_runs_on_the_config_it_was_given_not_a_fresh_read() {
    let mut rig = Rig::new("pickonce", Some(DRY));
    let picked = config::pick(&rig.paths()).unwrap();
    std::fs::write(rig.dir.path().join("config/rupsd.yaml"), BAD_LINE3).unwrap();
    let mut deps = rig.deps(FakeHost::new());
    deps.picked = Some(picked);
    let task = tokio::spawn(run(deps, rig.cancel.clone()));
    rig.until(EventName::DeviceAdded, 10).await;
    assert_eq!(rig.count(EventName::ConfigInvalid), 0);
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_failing_copy_write_is_only_a_warning() {
    let mut rig = Rig::new("lg-wfail", Some(DRY));
    // A directory in the way makes the rename fail.
    std::fs::create_dir_all(copy_path(&rig).join("x")).unwrap();
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.finish(task).await;
    assert!(copy_path(&rig).is_dir());
}

#[tokio::test(start_paused = true)]
async fn a_container_needs_a_node_name() {
    let rig = Rig::new("nonode", Some("schema: 1\n"));
    let err = rig.start(FakeHost::new()).await.unwrap().unwrap_err();
    assert_eq!(err.daemon_exit_code(), 78, "{err}");
    assert!(err.to_string().contains("node"), "{err}");
}

#[tokio::test(start_paused = true)]
async fn the_policy_loop_ticks_the_heartbeat() {
    let mut rig = Rig::new("heartbeat", Some(DRY));
    let task = rig.start(FakeHost::new());
    rig.advance(1).await;
    let first = rig.heartbeat.count();
    assert!(first > 0, "the loop ticks at once");
    rig.advance(5).await;
    assert!(
        rig.heartbeat.count() >= first + 4,
        "{}",
        rig.heartbeat.count()
    );
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn ready_is_sent_to_notify_socket_after_the_first_scan() {
    let mut rig = Rig::new("ready", Some("schema: 1\n"));
    let sock_path = rig.dir.path().join("notify.sock");
    let notify = std::os::unix::net::UnixDatagram::bind(&sock_path).unwrap();
    notify.set_nonblocking(true).unwrap();
    let sys = TestSys {
        env: BTreeMap::from([("NOTIFY_SOCKET".to_owned(), sock_path.display().to_string())]),
    };
    let mut deps = rig.deps(FakeHost::new());
    deps.hostname = Some("box".into());
    deps.host = Arc::from(crate::hostenv::build(HostKind::Plain, Arc::new(sys)));
    let task = tokio::spawn(run(deps, rig.cancel.clone()));
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(2).await;
    let mut buf = [0u8; 64];
    let n = notify.recv(&mut buf).expect("READY=1 was sent");
    assert_eq!(&buf[..n], b"READY=1");
    assert!(notify.recv(&mut buf).is_err(), "READY is sent once");
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn explain_over_the_socket_shows_the_live_settings() {
    let mut rig = Rig::new(
        "explain",
        Some("schema: 1\nnode: testnode\npolicy:\n  charge_low: 40\n"),
    );
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(2).await;
    let r = rig
        .ask(r#"{"v":1,"id":"e","op":"explain","args":{"device":"ups","key":"policy.charge_low"}}"#)
        .await;
    assert_eq!(r["ok"], json!(true), "{r}");
    let lines = r["result"]["settings"].as_array().unwrap();
    assert_eq!(lines.len(), 1, "{r}");
    assert_eq!(lines[0]["value"], json!("40"), "{r}");
    let r = rig
        .ask(r#"{"v":1,"id":"e","op":"explain","args":{"device":"nope"}}"#)
        .await;
    assert_eq!(r["error"]["code"], json!("no_such_device"), "{r}");
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn shutdown_over_the_socket_commits_dry_run() {
    let mut rig = Rig::new("forced", Some(DRY));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(2).await;
    let r = rig
        .ask(r#"{"v":1,"id":"s","op":"shutdown","args":{"reason":"test"}}"#)
        .await;
    assert_eq!(r["ok"], json!(true), "{r}");
    let done = rig.until(EventName::ShutdownCommitted, 20).await;
    assert_eq!(payload(&done, "mode"), &json!("dry_run"));
    let crit = rig.until(EventName::SourceCritical, 1).await;
    assert_eq!(payload(&crit, "rule"), &json!("forced"));
    assert_eq!(rig.logind.power_offs(), 0);
    rig.finish(task).await;
}

// ---- edge cases ----------------------------------------------------------

use crate::control::requests::{EngineSink, Requests, Sink};
use crate::manager::{DeviceManager, NameStore};
use policy::RunnerCmd;
use rupsd_action_host::PowerOffConfig;
use rupsd_policy::{CommitMode, Engine, PolicyConfig};
use tokio::sync::{mpsc, watch};

#[tokio::test(start_paused = true)]
async fn a_restored_live_record_with_poweroff_disabled_is_not_resumed_live() {
    let mut rig = Rig::new("disabledresume", Some(DRY));
    write_state(&rig, BOOT, Some(live_record(BOOT, 2)));
    let task = rig.start(FakeHost::new());
    let done = rig.until(EventName::ShutdownCommitted, 20).await;
    assert_eq!(payload(&done, "mode"), &json!("dry_run"));
    rig.advance(5).await;
    assert_eq!(rig.logind.power_offs(), 0);
    assert_eq!(rig.count(EventName::ActionDone), 0);
    // Status and state.json say dry_run too.
    let st = rig.status().await;
    assert_eq!(
        st["result"]["policy"]["commit"]["mode"],
        json!("dry_run"),
        "{st}"
    );
    let saved = read_state(&rig);
    assert_eq!(saved["commit"]["mode"], json!("dry_run"), "{saved}");
    rig.finish(task).await;
}

/// A runner on its own, with a store channel the test controls.
fn runner_alone(
    commit_tx: mpsc::Sender<crate::state::CommitMsg>,
    logind: &FakeLogind,
    cfg: PowerOffConfig,
) -> (
    mpsc::UnboundedSender<RunnerCmd>,
    CancellationToken,
    broadcast::Receiver<Event>,
) {
    let (events, rx) = broadcast::channel(64);
    let clock: Arc<dyn ClockSource> = Arc::new(TokioClock::new(1_800_000_000));
    let (_ptx, persist_rx) = watch::channel(PersistedState::new(BOOT));
    std::mem::forget(_ptx);
    let (to_loop, _lrx) = mpsc::unbounded_channel();
    std::mem::forget(_lrx);
    let runner = runner::Runner::new(
        cfg,
        logind.clone(),
        None,
        runner::Wiring {
            clock: clock.clone(),
            events: Events { tx: events, clock },
            commit_tx,
            persist_rx,
            to_loop,
        },
    );
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    tokio::spawn(runner.run(cmd_rx, cancel.clone()));
    (cmd_tx, cancel, rx)
}

fn live_commit_cmd() -> RunnerCmd {
    RunnerCmd::Commit {
        record: live_record(BOOT, 0),
        mode: CommitMode::Live,
        reason: "test".into(),
        boot_id: BOOT.into(),
    }
}

fn enabled_cfg() -> PowerOffConfig {
    PowerOffConfig {
        enabled: true,
        ..PowerOffConfig::default()
    }
}

#[tokio::test(start_paused = true)]
async fn a_stuck_store_cannot_hold_back_power_off() {
    // A full channel nobody reads: neither the send nor an ack can happen.
    let (tx, _rx) = mpsc::channel(1);
    tx.try_send(crate::state::CommitMsg::Clear).unwrap();
    let logind = FakeLogind::default();
    let (cmd, cancel, _ev) = runner_alone(tx, &logind, enabled_cfg());
    cmd.send(live_commit_cmd()).unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(logind.power_offs(), 1, "PowerOff after about 1 s");
    cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn a_store_that_never_acks_cannot_hold_back_power_off() {
    // Reads every message and never answers.
    let (tx, mut rx) = mpsc::channel(8);
    let keep = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Some(m) = rx.recv().await {
            held.push(m);
        }
    });
    let logind = FakeLogind::default();
    let (cmd, cancel, _ev) = runner_alone(tx, &logind, enabled_cfg());
    cmd.send(live_commit_cmd()).unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(logind.power_offs(), 1);
    cancel.cancel();
    keep.abort();
}

#[tokio::test(start_paused = true)]
async fn a_commit_is_not_held_back_by_a_slow_check() {
    let (tx, _rx) = mpsc::channel(8);
    std::mem::forget(_rx);
    let logind = FakeLogind::default();
    logind.slow_check(Duration::from_secs(5));
    let (cmd, cancel, _ev) = runner_alone(tx, &logind, enabled_cfg());
    // The first check is under way (5 s); the commit comes at 1 s.
    tokio::time::sleep(Duration::from_secs(1)).await;
    cmd.send(live_commit_cmd()).unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(logind.power_offs(), 1, "executed while the check ran");
    cancel.cancel();
}

#[tokio::test]
async fn a_crash_after_attempt_three_moves_on_to_the_fallback() {
    let rig = Rig::new("fallback", None);
    let script = rig.dir.path().join("fallback.sh");
    let marker = rig.dir.path().join("fallback-ran");
    std::fs::write(&script, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let yaml = format!("{ENABLED}    command: [\"{}\"]\n", script.display());
    std::fs::write(rig.dir.path().join("config/rupsd.yaml"), yaml).unwrap();
    write_state(&rig, BOOT, Some(live_record(BOOT, 3)));
    let task = rig.start(FakeHost::new());
    for _ in 0..200 {
        if marker.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(marker.exists(), "attempt 4 is the fallback command");
    assert_eq!(rig.logind.power_offs(), 0, "logind is not tried again");
    rig.cancel.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn ready_waits_for_the_first_scan() {
    let mut rig = Rig::new("readylate", Some("schema: 1\n"));
    rig.bus.remove("1-5");
    let sock_path = rig.dir.path().join("notify.sock");
    let notify = std::os::unix::net::UnixDatagram::bind(&sock_path).unwrap();
    notify.set_nonblocking(true).unwrap();
    let sys = TestSys {
        env: BTreeMap::from([("NOTIFY_SOCKET".to_owned(), sock_path.display().to_string())]),
    };
    let mut deps = rig.deps(FakeHost::new());
    deps.hostname = Some("box".into());
    deps.host = Arc::from(crate::hostenv::build(HostKind::Plain, Arc::new(sys)));
    let task = tokio::spawn(run(deps, rig.cancel.clone()));
    // Settings are loaded by now; the scan has found nothing and the
    // rescan interval (1 s) has not passed.
    tokio::time::sleep(Duration::from_millis(300)).await;
    std::thread::sleep(Duration::from_millis(5));
    let mut buf = [0u8; 64];
    assert!(notify.recv(&mut buf).is_err(), "READY came too early");
    rig.advance(2).await;
    let n = notify.recv(&mut buf).expect("READY=1 after the scan");
    assert_eq!(&buf[..n], b"READY=1");
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn an_empty_boot_id_matches_no_record() {
    let mut rig = Rig::new("emptyboot", Some(ENABLED));
    write_state(&rig, "", Some(live_record("", 2)));
    let host = Arc::new(FakeHost {
        state: StateDirStatus::Writable,
        boot_id: Err(BootIdError::Empty),
        ready: AtomicU32::new(0),
        dogs: AtomicU32::new(0),
        period: None,
    });
    let task = rig.start(host);
    rig.advance(10).await;
    assert_eq!(rig.logind.power_offs(), 0);
    assert_eq!(rig.count(EventName::ShutdownCommitted), 0);
    assert_eq!(
        rig.count(EventName::PreviousBootShutdown),
        0,
        "{:?}",
        rig.names()
    );
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn power_off_is_called_once_until_host_stop_time_plus_30_s() {
    let mut rig = Rig::new("hoststop", Some(ENABLED));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::ActionCheckPassed, 20).await;
    rig.advance(3).await;
    rig.bus.add("1-5", sim_device(&ppc_outage()));
    rig.until(EventName::ShutdownCommitted, 60).await;
    // host_stop_time is 60 s: the attempt counts as failed after 90 s.
    rig.advance(80).await;
    assert_eq!(rig.logind.power_offs(), 1, "once while the host stops");
    rig.advance(20).await;
    assert_eq!(rig.logind.power_offs(), 2, "then the chain continues");
    let e = rig.until(EventName::ActionAttemptFailed, 1).await;
    assert_eq!(payload(&e, "attempt"), &json!(1));
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_forced_shutdown_answered_busy_is_never_applied() {
    let dir = Dir::new("busy");
    let (h8_tx, mut h8_rx) = mpsc::channel(4);
    let sock = crate::control::server::ControlSocket::bind_output_with(
        &dir.sock(),
        h8_tx,
        None,
        None,
        None,
    )
    .unwrap();
    let (_stop_tx, stop_rx) = oneshot::channel::<()>();
    let (_ftx, frx) = mpsc::channel(1);
    tokio::spawn(rupsd_types::seam::Output::run(sock, Feed(frx), async {
        let _ = stop_rx.await;
    }));
    let s = UnixStream::connect(dir.sock()).await.unwrap();
    let (r, mut w) = s.into_split();
    w.write_all(b"{\"v\":1,\"id\":\"b\",\"op\":\"shutdown\",\"args\":{}}\n")
        .await
        .unwrap();
    let mut reply = String::new();
    BufReader::new(r).read_line(&mut reply).await.unwrap();
    let reply: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(reply["error"]["code"], json!("busy"), "{reply}");
    // The handler gets the request late: its caller has given up.
    let late = h8_rx.recv().await.unwrap();
    let engine = Engine::new(PolicyConfig {
        live: true,
        boot_id: BOOT.into(),
        ..PolicyConfig::default()
    });
    let names = dir.path().join("names.json");
    let manager = DeviceManager::new(NameStore::load(&names).0, BTreeMap::new());
    let mut requests = Requests::new(
        EngineSink::new(engine, || rupsd_types::BootTime(Duration::from_secs(100))),
        manager,
    );
    let decisions = requests.handle(late);
    assert!(decisions.is_empty(), "{decisions:?}");
    let after = requests.sink_mut().apply(rupsd_policy::Input::Tick);
    assert!(
        !after
            .iter()
            .any(|d| matches!(d, rupsd_policy::Decision::Commit { .. })),
        "{after:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn the_runner_refuses_a_second_live_execution() {
    let (tx, _rx) = mpsc::channel(8);
    std::mem::forget(_rx);
    let logind = FakeLogind::default();
    let (cmd, cancel, _ev) = runner_alone(tx, &logind, enabled_cfg());
    cmd.send(live_commit_cmd()).unwrap();
    cmd.send(live_commit_cmd()).unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(logind.power_offs(), 1);
    cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn counts_keep_up_once_the_store_recovers() {
    // The store does not read for 2.5 s, then takes 300 ms per write.
    let (tx, mut rx) = mpsc::channel(1);
    let stored = Arc::new(AtomicU32::new(0));
    let st = stored.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(2500)).await;
        while let Some(m) = rx.recv().await {
            if let crate::state::CommitMsg::Set(w) = m {
                tokio::time::sleep(Duration::from_millis(300)).await;
                if let Some(CommitRecord::Live { actions, .. }) = &w.state.commit {
                    st.store(actions["poweroff"].attempts, Ordering::SeqCst);
                }
                let _ = w.ack.send(());
            }
        }
    });
    let logind = FakeLogind::default();
    logind.fail_power_off("nope");
    *logind.0.probe.lock().unwrap() = Some(stored);
    let cfg = PowerOffConfig {
        retry_base: Duration::from_millis(1),
        ..enabled_cfg()
    };
    let (cmd, cancel, _ev) = runner_alone(tx, &logind, cfg);
    cmd.send(live_commit_cmd()).unwrap();
    tokio::time::sleep(Duration::from_secs(60)).await;
    let probed = logind.0.probed.lock().unwrap().clone();
    assert!(probed.len() >= 6, "{probed:?}");
    // Once the store is back, the count is on disk before the attempt:
    // a crash at attempt n restores n.
    let n = probed.len() as u32;
    assert_eq!(probed[probed.len() - 1], n, "{probed:?}");
    cancel.cancel();
}

// ---- per-device settings from the matched profile ---------------

/// The embedded profile the PPC fixture matches (`ppc-offline-ups`) at a
/// higher version, with `extra` appended: it wins over the embedded one.
fn shadowed(extra: &str) -> String {
    include_str!("../../../../profiles/phoenixtec/ppc-offline-ups.yaml").replacen(
        "profile_version: 1",
        "profile_version: 2",
        1,
    ) + "\n"
        + extra
}

fn shadow_profile(rig: &Rig, extra: &str) {
    let pd = rig.dir.path().join("profiles.d");
    std::fs::create_dir_all(&pd).unwrap();
    std::fs::write(pd.join("shadow.yaml"), shadowed(extra)).unwrap();
}

fn rule_of(e: &Event) -> &str {
    payload(e, "rule").as_str().unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_profile_that_ignores_device_lb_keeps_the_flag_from_going_critical() {
    let mut rig = Rig::new("ignorelb", Some(DRY));
    shadow_profile(&rig, "status:\n  ignore_device_lb: true\n");
    let task = rig.start(FakeHost::new());
    rig.advance(4).await;
    rig.bus.add("1-5", sim_device(&ppc_outage()));
    rig.until(EventName::LowBattery, 60).await;
    rig.advance(30).await;
    let lb = rig.seen.iter().find(|e| e.name == EventName::LowBattery);
    assert_eq!(payload(lb.unwrap(), "ignored"), &json!(true));
    let rules: Vec<_> = rig
        .seen
        .iter()
        .filter(|e| e.name == EventName::SourceCritical)
        .map(|e| rule_of(e).to_owned())
        .collect();
    assert!(!rules.iter().any(|r| r == "device_lb"), "{rules:?}");
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn an_unconfigured_device_gets_the_profile_threshold_and_explain_agrees() {
    // No `devices:` entry: the values can only come from the profile.
    let mut rig = Rig::new("profthresh", Some(DRY));
    shadow_profile(
        &rig,
        "status:\n  ignore_device_lb: true\n  lb_debounce: 7s\nsettings:\n  policy.charge_low: 90\n  policy.runtime_low: 600s\n",
    );
    let task = rig.start(FakeHost::new());
    rig.advance(4).await;
    rig.bus.add("1-5", sim_device(&ppc_outage()));
    // The profile's ignore keeps the LB flag out: the announced low
    // battery is ignored and nothing goes critical (charge is 100 %).
    let low = rig.until(EventName::LowBattery, 60).await;
    assert_eq!(payload(&low, "ignored"), &json!(true), "{low:?}");
    rig.advance(60).await;
    assert_eq!(rig.count(EventName::SourceCritical), 0, "{:?}", rig.names());
    for (key, want) in [
        ("policy.charge_low", "90"),
        ("policy.runtime_low", "600s"),
        ("status.lb_debounce", "7s"),
        ("status.ignore_device_lb", "true"),
    ] {
        let r = rig
            .ask(&format!(
                r#"{{"v":1,"id":"e","op":"explain","args":{{"device":"ups","key":"{key}"}}}}"#
            ))
            .await;
        let lines = r["result"]["settings"].as_array().unwrap();
        assert_eq!(lines[0]["value"], json!(want), "{key}: {r}");
        assert_eq!(lines[0]["layer"], json!("P"), "{key}: {r}");
    }
    rig.finish(task).await;
}

#[test]
fn source_settings_read_the_profile_layer_like_explain_does() {
    let text = shadowed(
        "status:\n  ignore_device_lb: true\n  lb_debounce: 7s\nsettings:\n  policy.charge_low: 55\n  policy.runtime_low: 600s\n",
    );
    let cfg = load_with_profiles("srcset", &[("shadow.yaml", &text)]);
    let db = cfg.db.get();
    let chain = db.chain("ppc-offline-ups").unwrap();
    let eff = |chain: &[_]| {
        resolve_device(
            &cfg.registry,
            &cfg.host,
            &DeviceInputs {
                name: "ups",
                driver: "hid",
                chain,
                user: &cfg.user,
                user_source: "rupsd.yaml",
            },
        )
        .unwrap()
    };
    assert_eq!(
        config::source_settings(&eff(&chain)),
        SourceSettings {
            charge_low: Some(55),
            runtime_low: Some(Duration::from_secs(600)),
            lb_debounce: Some(Duration::from_secs(7)),
            ignore_lb: true,
            hold_max: None,
        }
    );
    // No profile layer: every value is the host's.
    assert_eq!(
        config::source_settings(&eff(&[])),
        SourceSettings::default()
    );
}

/// `ppc_outage` with the charge byte set (the fixture reads 0x64 = 100).
fn ppc_outage_charge(pct: u8) -> String {
    ppc_outage().replace(
        "FEAT 06: 06 64 ff 09",
        &format!("FEAT 06: 06 {pct:02x} ff 09"),
    )
}

async fn explain_line(rig: &Rig, key: &str) -> Value {
    let r = rig
        .ask(&format!(
            r#"{{"v":1,"id":"e","op":"explain","args":{{"device":"ups","key":"{key}"}}}}"#
        ))
        .await;
    r["result"]["settings"][0].clone()
}

#[tokio::test(start_paused = true)]
async fn a_user_ignore_false_beats_the_profiles_true() {
    let mut rig = Rig::new(
        "userbeats",
        Some(
            "schema: 1\nnode: testnode\ndevices:\n  ups:\n    match: { hid: { port: \"1-5\" } }\n    status.ignore_device_lb: false\n",
        ),
    );
    shadow_profile(&rig, "status:\n  ignore_device_lb: true\n");
    let task = rig.start(FakeHost::new());
    rig.advance(4).await;
    rig.bus.add("1-5", sim_device(&ppc_outage()));
    let crit = rig.until(EventName::SourceCritical, 60).await;
    assert_eq!(rule_of(&crit), "device_lb", "{crit:?}");
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_profile_threshold_triggers_critical_through_the_engine() {
    // 40 % is above the host's 30 %: only the profile's 55 trips it.
    let mut rig = Rig::new("profcharge", Some(DRY));
    shadow_profile(
        &rig,
        "status:\n  ignore_device_lb: true\nsettings:\n  policy.charge_low: 55\n",
    );
    let task = rig.start(FakeHost::new());
    rig.advance(4).await;
    rig.bus.add("1-5", sim_device(&ppc_outage_charge(40)));
    let crit = rig.until(EventName::SourceCritical, 60).await;
    assert_eq!(rule_of(&crit), "charge", "{crit:?}");
    assert_eq!(payload(&crit, "limit"), &json!(55));
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_resolution_keeps_the_user_layer_and_explain_agrees() {
    // poll.interval 6s breaks stale_after/3: the profile's settings are
    // dropped, the user's stay (host and user layers were validated at start).
    let mut rig = Rig::new(
        "resfail",
        Some(
            "schema: 1\nnode: testnode\ndevices:\n  ups:\n    match: { hid: { port: \"1-5\" } }\n    status.ignore_device_lb: true\n",
        ),
    );
    shadow_profile(
        &rig,
        "status:\n  ignore_device_lb: false\nsettings:\n  poll.interval: 6s\n",
    );
    let task = rig.start(FakeHost::new());
    rig.advance(4).await;
    rig.bus.add("1-5", sim_device(&ppc_outage()));
    let low = rig.until(EventName::LowBattery, 60).await;
    assert_eq!(payload(&low, "ignored"), &json!(true), "{low:?}");
    rig.advance(60).await;
    assert_eq!(rig.count(EventName::SourceCritical), 0, "{:?}", rig.names());
    let line = explain_line(&rig, "status.ignore_device_lb").await;
    assert_eq!(line["value"], json!("true"), "{line}");
    assert_eq!(line["layer"], json!("U"), "{line}");
    assert_ne!(
        explain_line(&rig, "poll.interval").await["value"],
        json!("6s")
    );
    rig.finish(task).await;
}

fn mqtt_cfg(tag: &str, mqtt: &str) -> config::MqttSettings {
    let rig = Rig::new(tag, Some(&format!("{DRY}outputs:\n  mqtt:\n{mqtt}")));
    let picked = config::pick(&rig.paths()).unwrap();
    config::load(&rig.paths(), picked, HostKind::Plain, Some("box"))
        .unwrap()
        .mqtt
        .unwrap()
}

#[test]
fn mqtt_tls_defaults_to_port_8883_and_reads_ca_file() {
    let m = mqtt_cfg(
        "mqtttls",
        "    host: b\n    tls: true\n    ca_file: /x/ca.pem\n",
    );
    assert_eq!((m.port, m.tls), (8883, true));
    assert_eq!(m.ca_file.as_deref(), Some("/x/ca.pem"));
    let m = mqtt_cfg("mqttplain", "    host: b\n");
    assert_eq!((m.port, m.tls, m.ca_file), (1883, false, None));
}

#[test]
fn a_bad_mqtt_ca_file_fails_the_adapter_start_with_the_key_named() {
    let m = mqtt_cfg(
        "mqttbadca",
        "    host: b\n    tls: true\n    ca_file: /nonexistent/ca.pem\n",
    );
    let factory: MqttFactory<RumqttLink, RumqttOutbox> =
        Box::new(|_, _| unreachable!("no client when TLS setup fails"));
    let e = start_mqtt("box", &m, factory).err().unwrap();
    assert!(e.contains("outputs.mqtt.ca_file"), "{e}");
}

#[test]
fn mqtt_commands_are_off_by_default_and_take_compiled_in_names() {
    let m = mqtt_cfg("mqttcmd0", "    host: b\n");
    assert!(m.commands.is_empty());
    let m = mqtt_cfg(
        "mqttcmd1",
        "    host: b\n    commands: [beeper.mute, test.battery.stop]\n",
    );
    assert_eq!(m.commands, ["beeper.mute", "test.battery.stop"]);
}

#[test]
fn an_unknown_or_forced_mqtt_command_name_is_a_config_error() {
    for bad in ["poweroff", "shutdown.force", "beeper.mute, nope"] {
        let rig = Rig::new(
            "mqttcmdbad",
            Some(&format!(
                "{DRY}outputs:\n  mqtt:\n    host: b\n    commands: [{bad}]\n"
            )),
        );
        let picked = config::pick(&rig.paths());
        let loaded = picked.map_err(|e| e.to_string()).and_then(|p| {
            config::load(&rig.paths(), p, HostKind::Plain, Some("box")).map_err(|e| e.to_string())
        });
        let e = loaded.err().unwrap_or_default();
        assert!(e.contains("outputs.mqtt.commands"), "{bad}: {e}");
    }
}

// ---- outputs.nut ---------------------------------------------------

fn nut_load(tag: &str, nut: &str) -> Result<Option<rupsd_output_nut::NutConfig>, String> {
    let rig = Rig::new(tag, Some(&format!("{DRY}outputs:\n  nut:\n{nut}")));
    let picked = config::pick(&rig.paths()).map_err(|e| e.to_string())?;
    config::load(&rig.paths(), picked, HostKind::Plain, Some("box"))
        .map(|c| c.nut)
        .map_err(|e| e.to_string())
}

#[test]
fn nut_is_off_unless_enabled() {
    assert_eq!(nut_load("nutoff", "    listen: 0.0.0.0:3493\n"), Ok(None));
    let rig = Rig::new("nutnone", Some(DRY));
    let picked = config::pick(&rig.paths()).unwrap();
    let c = config::load(&rig.paths(), picked, HostKind::Plain, Some("box")).unwrap();
    assert!(c.nut.is_none());
}

#[test]
fn nut_settings_resolve_with_defaults_and_overrides() {
    let n = nut_load("nutdef", "    enabled: true\n").unwrap().unwrap();
    assert_eq!(n.listen, "127.0.0.1:3493".parse().unwrap());
    assert!(n.allow.is_empty() && n.users.is_empty());
    assert_eq!(n.limits, rupsd_output_nut::Limits::default());
    let n = nut_load(
        "nutset",
        "    enabled: true\n    listen: 0.0.0.0:3500\n    allow: [10.0.0.0/8, 192.168.1.5]\n    limits:\n      connections: 10\n      per_address: 2\n      idle_timeout: 30s\n      max_line: 256\n    users:\n      upsmon:\n        password_file: /etc/rupsd/nut.pass\n",
    )
    .unwrap()
    .unwrap();
    assert_eq!(n.listen.port(), 3500);
    assert_eq!(n.allow.len(), 2);
    assert_eq!(n.users["upsmon"], "/etc/rupsd/nut.pass");
    assert_eq!(
        (
            n.limits.connections,
            n.limits.per_address,
            n.limits.max_line
        ),
        (10, 2, 256)
    );
    assert_eq!(n.limits.idle_timeout, Duration::from_secs(30));
    assert!(n.warnings().is_empty());
}

#[test]
fn nut_hostsync_is_15_s_by_default_and_bounded_0_to_120_s() {
    let n = nut_load("nuths-def", "    enabled: true\n")
        .unwrap()
        .unwrap();
    assert_eq!(n.hostsync, Duration::from_secs(15));
    for (v, want) in [("0s", 0), ("120s", 120), ("30s", 30)] {
        let n = nut_load(
            &format!("nuths-{want}"),
            &format!("    enabled: true\n    hostsync: {v}\n"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(n.hostsync, Duration::from_secs(want), "{v}");
    }
    let e = nut_load("nuths-big", "    enabled: true\n    hostsync: 121s\n").unwrap_err();
    assert!(e.contains("outputs.nut.hostsync"), "{e}");
}

#[test]
fn hostsync_joins_the_budget_in_the_floors_and_is_named() {
    let load = |tag: &str, yaml: &str| {
        let rig = Rig::new(tag, Some(&format!("{DRY}{yaml}")));
        let picked = config::pick(&rig.paths()).unwrap();
        config::load(&rig.paths(), picked, HostKind::Plain, Some("box")).unwrap()
    };
    // The chain is 4 * 15 + 7 = 67 s, host_stop_time 60 s: 127 s, and
    // 60 s of host sync on top is 187 s, above a runtime_low of 150 s.
    let policy = "policy:\n  runtime_low: 150s\n  deadtime: 30s\nactions:\n  poweroff:\n    attempt_timeout: 15s\n    host_stop_time: 60s\n";
    let cfg = load(
        "hs-floor",
        &format!("{policy}outputs:\n  nut:\n    enabled: true\n    hostsync: 60s\n"),
    );
    let w = hooks::budget_warnings(&cfg);
    assert_eq!(w.len(), 1, "{w:?}");
    assert_eq!(w[0].key, "policy.runtime_low");
    assert!(
        w[0].message.contains("187s") && w[0].message.contains("outputs.nut.hostsync"),
        "{}",
        w[0].message
    );
    // Off, or the output off: nothing joins the floor.
    for (tag, nut) in [
        (
            "hs-zero",
            "outputs:\n  nut:\n    enabled: true\n    hostsync: 0s\n",
        ),
        ("hs-off", "outputs:\n  nut:\n    hostsync: 60s\n"),
    ] {
        let cfg = load(tag, &format!("{policy}{nut}"));
        assert!(hooks::budget_warnings(&cfg).is_empty(), "{tag}");
    }
}

#[test]
fn the_hold_floor_is_the_whole_time_a_shutdown_takes() {
    let load = |tag: &str, yaml: &str| {
        let rig = Rig::new(tag, Some(&format!("{DRY}{yaml}")));
        let picked = config::pick(&rig.paths()).unwrap();
        config::load(&rig.paths(), picked, HostKind::Plain, Some("box"))
            .unwrap()
            .policy
            .hold_floor
    };
    let base = "policy:\n  runtime_low: 600s\n  grace: 20s\n  threshold_hold: 10s\nactions:\n  poweroff:\n    attempt_timeout: 15s\n    host_stop_time: 60s\n";
    // The chain 4 * 15 + 7 = 67 s, host_stop_time 60 s, grace 20 s and
    // threshold_hold 10 s: 157 s.
    assert_eq!(load("hf-none", base), Duration::from_secs(157));
    // A 30 s shutdown hook: 187 s.
    let hook =
        "  hooks:\n    s:\n      on: shutdown\n      command: [/bin/true]\n      timeout: 30s\n";
    assert_eq!(
        load("hf-hook", &format!("{base}{hook}")),
        Duration::from_secs(187)
    );
    // Host sync longer than the hook takes its place: 50 s, 207 s.
    let sync = "outputs:\n  nut:\n    enabled: true\n    hostsync: 50s\n";
    assert_eq!(
        load("hf-sync", &format!("{base}{hook}{sync}")),
        Duration::from_secs(207)
    );
    // A 30 s unit hook: its 30 s budget, and twice its timeout for
    // systemd to stop the unit, as the load check counts it: 247 s.
    let unit = "  hooks:\n    u:\n      on: shutdown\n      unit:\n        name: u.service\n      timeout: 30s\n";
    assert_eq!(
        load("hf-unit", &format!("{base}{unit}")),
        Duration::from_secs(247)
    );
}

#[test]
fn bad_nut_settings_fail_the_load_with_the_key_named() {
    for (nut, key) in [
        (
            "    enabled: true\n    listen: nonsense\n",
            "outputs.nut.listen",
        ),
        (
            "    enabled: true\n    allow: [nope]\n",
            "outputs.nut.allow",
        ),
        (
            "    enabled: true\n    users:\n      a: {}\n",
            "outputs.nut.users.a",
        ),
        (
            "    enabled: true\n    limits:\n      max_line: 3\n",
            "max_line",
        ),
    ] {
        let e = nut_load("nutbad", nut).unwrap_err();
        assert!(e.contains(key), "{nut}: {e}");
    }
}

#[test]
fn a_nut_reserved_count_that_leaves_no_reader_place_fails_the_load() {
    let e = nut_load(
        "nutres",
        "    enabled: true\n    limits:\n      connections: 4\n      reserved: 4\n",
    )
    .unwrap_err();
    assert!(e.contains("outputs.nut.limits.reserved"), "{e}");
}

#[test]
fn a_nut_password_file_with_loose_mode_fails_the_start_with_the_path() {
    use std::os::unix::fs::PermissionsExt;
    let f = std::env::temp_dir().join(format!("rupsd-nutpw-{}", std::process::id()));
    std::fs::write(&f, "pw\n").unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
    let n = nut_load(
        "nutpw",
        &format!(
            "    enabled: true\n    users:\n      mon:\n        password_file: {}\n",
            f.display()
        ),
    )
    .unwrap()
    .unwrap();
    let (_tx, rx) = watch::channel(Vec::new());
    let e = start_nut(&n, rx).err().unwrap();
    assert!(e.contains(&f.display().to_string()), "{e}");
    std::fs::remove_file(&f).unwrap();
}

// ---- per-value stamps count from boot ----------------------------

/// A `WorkerView` whose values carry worker-epoch stamps: the charge read
/// at 9 s, the runtime read at `runtime_at` s since the worker started.
fn worker_view_of(charge_at: u64, runtime_at: u64) -> WorkerView {
    let field = |v: i64, at: u64| RawField {
        value: RawValue::Int(v),
        scaled: None,
        out_of_range: false,
        read_at: BootTime(Duration::from_secs(at)),
    };
    let mut raw = RawSnapshot::default();
    for (path, v, at) in [
        ("UPS.PowerSummary.RemainingCapacity", 100, charge_at),
        ("UPS.PowerSummary.RunTimeToEmpty", 1800, runtime_at),
    ] {
        raw.fields.insert(FieldPath(path.into()), field(v, at));
    }
    WorkerView {
        state: LifecycleState::Online,
        snapshot: Some(raw),
        last_ok: Some(BootTime(Duration::from_secs(charge_at.max(runtime_at)))),
        error: None,
    }
}

/// The pipeline of the PowerWalker profile chain.
fn powerwalker_pipeline() -> rupsd_model::variables::Pipeline {
    let cfg = load_with_profiles("pwpipe", &[]);
    let db = cfg.db.get();
    let chain = db.chain("powerwalker-vi-1200-shl").unwrap();
    let layers: Vec<_> = chain
        .iter()
        .map(|p| rupsd_model::variables::Layer::from_profile(p))
        .collect();
    rupsd_model::variables::Pipeline::load(
        &layers,
        rupsd_model::registry::Registry::builtin(),
        None,
    )
    .unwrap()
}

fn view_through_build_view(wv: &WorkerView, epoch_boot: BootTime) -> DeviceView {
    let pipeline = powerwalker_pipeline();
    let clock: Arc<dyn ClockSource> = Arc::new(TokioClock::new(1_800_000_000));
    let mut stamp = devices::Stamp::new(clock.clone(), epoch_boot, clock.suspended());
    devices::build_view(
        &Arc::from("ups"),
        &DeviceKey("hid:1-5".into()),
        &None,
        &pipeline,
        &mut stamp,
        wv,
    )
}

#[test]
fn every_value_stamp_is_rebased_onto_the_boot_clock() {
    let epoch = BootTime(Duration::from_secs(3600));
    let raw = worker_view_of(9, 9).snapshot.unwrap();
    let clock: Arc<dyn ClockSource> = Arc::new(TokioClock::new(1_800_000_000));
    let mut stamp = devices::Stamp::new(clock.clone(), epoch, clock.suspended());
    let out = stamp.raw(&raw, None);
    for f in out.fields.values() {
        assert_eq!(f.read_at, BootTime(Duration::from_secs(3609)));
    }
}

#[test]
fn a_view_carries_boot_stamps_and_a_value_not_re_read_keeps_its_old_one() {
    let epoch = BootTime(Duration::from_secs(3600));
    // Charge re-read at 40 s, runtime stuck since 9 s.
    let view = view_through_build_view(&worker_view_of(40, 9), epoch);
    let snap = view.snapshot.expect("a snapshot");
    let ts = |k: &str| snap.values.get(k).unwrap_or_else(|| panic!("no {k}")).ts;
    assert_eq!(ts("battery.charge"), BootTime(Duration::from_secs(3640)));
    assert_eq!(ts("battery.runtime"), BootTime(Duration::from_secs(3609)));
    assert_eq!(view.last_ok, Some(BootTime(Duration::from_secs(3640))));
}

/// `ppc_outage` with the battery healthy: mains gone, no low flag.
fn ppc_outage_healthy() -> String {
    ppc_outage().replace("01 00 01 00 01 01 00 00", "01 00 00 00 01 01 00 00")
}

#[tokio::test(start_paused = true)]
async fn a_healthy_outage_never_turns_into_comms_lost_on_a_long_up_host() {
    // The test boot clock starts at 3600 s, far above stale_after.
    let mut rig = Rig::new("healthyob", Some(DRY));
    let task = rig.start(FakeHost::new());
    rig.advance(4).await;
    rig.bus.add("1-5", sim_device(&ppc_outage_healthy()));
    // ob_confirm + stale_after + deadtime + full_every, default polling.
    rig.advance(150).await;
    let names = rig.names();
    assert!(names.contains(&"on_battery"), "{names:?}");
    for bad in ["comms_lost", "source_critical", "shutdown_committed"] {
        assert!(!names.contains(&bad), "unexpected {bad}: {names:?}");
    }
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn failed_opens_do_not_age_the_values_of_a_healthy_outage() {
    // Five opens fail (about 25 s of retries) before one works; every
    // stamp must still count from the worker's start.
    let mut rig = Rig::new("failedopens", Some(DRY));
    rig.bus.add(
        "1-5",
        SimDevice::new(
            HidFixture::parse(&ppc_outage_healthy()).unwrap(),
            Script::new().with(Fault::Timeouts {
                at: Duration::ZERO,
                count: 5,
            }),
        ),
    );
    let task = rig.start(FakeHost::new());
    rig.advance(150).await;
    let names = rig.names();
    assert!(names.contains(&"on_battery"), "{names:?}");
    for bad in ["comms_lost", "source_critical", "shutdown_committed"] {
        assert!(!names.contains(&bad), "unexpected {bad}: {names:?}");
    }
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn the_quick_set_of_the_powerwalker_is_the_status_and_the_charge_runtime_report() {
    use rupsd_driver_hid::driver::{HidDriver, HidSettings};
    use rupsd_types::{Connection, Driver};
    let pipeline = powerwalker_pipeline();
    let bus = SimBus::new();
    bus.add("1-5", sim_device(&ppc()));
    let driver = HidDriver::new(bus, HidSettings::default(), |_, _| true);
    let mut conn = driver
        .open(&DeviceKey("hid:06da:ffff@1-5".into()))
        .await
        .unwrap();
    // Before a pipeline is known: the status report alone.
    assert_eq!(conn.quick_reports(), [(ReportKind::Feature, 1)]);
    conn.set_quick_paths(pipeline.quick_paths());
    // 0x01 status and 0x06 charge and runtime, the policy's inputs, come
    // first; then what tells a self-test from an outage: 0x24 the test
    // result, 0x31 the input voltage. Boost and buck (0x2d) are flags the
    // policy never reads, so they stay on the slow read.
    assert_eq!(
        conn.quick_reports(),
        [
            (ReportKind::Feature, 1),
            (ReportKind::Feature, 6),
            (ReportKind::Feature, 0x24),
            (ReportKind::Feature, 0x31)
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_falling_charge_reaches_the_charge_rule_through_a_quick_read() {
    let mut rig = Rig::new("chargefall", Some(DRY));
    // One full read at connect and none after: only the quick read of
    // each poll can carry the new charge.
    shadow_profile(
        &rig,
        "status:\n  ignore_device_lb: true\nsettings:\n  poll.full_every: 1h\n",
    );
    let task = rig.start(FakeHost::new());
    rig.advance(4).await;
    rig.bus.add("1-5", sim_device(&ppc_outage_healthy()));
    // Past ob_confirm + stale_after + deadtime: still healthy and quiet.
    rig.advance(60).await;
    assert!(!rig.names().contains(&"comms_lost"), "{:?}", rig.names());
    assert!(!rig.names().contains(&"source_critical"));
    // The charge falls to 20 % (limit 30 %), seen by the next poll.
    for kind in [ReportKind::Feature, ReportKind::Input] {
        rig.bus.set_report("1-5", kind, 6, &[6, 0x14, 0xff, 9]);
    }
    let at = tokio::time::Instant::now();
    let crit = rig.until(EventName::SourceCritical, 30).await;
    assert_eq!(rule_of(&crit), "charge", "{crit:?}");
    // Two poll intervals on battery (2 s each) plus the threshold hold (5 s).
    let took = at.elapsed();
    assert!(took <= Duration::from_secs(9), "{took:?}");
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_charge_report_that_always_stalls_leaves_the_device_online() {
    let mut rig = Rig::new("chargestall", Some(DRY));
    let task = rig.start(FakeHost::new());
    rig.advance(4).await;
    rig.bus.add("1-5", sim_device(&ppc_outage_healthy()));
    for kind in [ReportKind::Feature, ReportKind::Input] {
        rig.bus.fail_report("1-5", kind, 6, true);
    }
    rig.advance(100).await;
    let names = rig.names();
    assert!(names.contains(&"outage_confirmed"), "{names:?}");
    // Status flags are fresh, so the outage is a plain outage: no
    // comms_lost, nothing critical on a charge nobody can read.
    for bad in ["comms_lost", "source_critical", "shutdown_committed"] {
        assert!(!names.contains(&bad), "unexpected {bad}: {names:?}");
    }
    let st = rig.status().await;
    assert_eq!(
        st["result"]["devices"][0]["lifecycle"],
        json!("online"),
        "{st}"
    );
    let src = &st["result"]["policy"]["sources"][0];
    assert_eq!(src["comms"], json!("ok"), "{src}");
    let inactive = src["inactive_thresholds"].as_array().unwrap();
    assert!(inactive.contains(&json!("battery.charge")), "{src}");
    rig.finish(task).await;
}
// ---- a matched profile's poll.* reaches the worker ---------------

/// Collects what the tracing macros write on this thread.
#[derive(Clone, Default)]
struct LogSink(Arc<Mutex<Vec<u8>>>);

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

/// Status and full reads the PPC at 1-5 saw in `secs` of virtual time,
/// after identification settled.
async fn reads_in(rig: &mut Rig, secs: u64) -> u64 {
    rig.advance(10).await;
    let before = rig.bus.reads("1-5");
    rig.advance(secs).await;
    rig.bus.reads("1-5") - before
}

#[tokio::test(start_paused = true)]
async fn a_profile_poll_interval_changes_the_poll_rate_after_identification() {
    let mut base = Rig::new("pollbase", Some(DRY));
    let task = base.start(FakeHost::new());
    let slow = reads_in(&mut base, 20).await;
    base.finish(task).await;

    let mut rig = Rig::new("pollprof", Some(DRY));
    shadow_profile(&rig, "settings:\n  poll.interval: 2s\n");
    let task = rig.start(FakeHost::new());
    let fast = reads_in(&mut rig, 20).await;
    rig.finish(task).await;
    assert!(
        fast >= slow * 2,
        "profile 2s: {fast} reads, default: {slow}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_profile_that_breaks_the_stale_rule_keeps_the_defaults_and_logs() {
    let sink = LogSink::default();
    // With one scoped subscriber alive, tracing computes the interest of
    // a callsite first hit on another thread from that thread's (empty)
    // default and caches it as disabled. A second one makes it ask every
    // live subscriber, this test's included.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _g = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(sink.clone())
            .with_ansi(false)
            .finish(),
    );
    // Other tests may have cached these callsites as disabled.
    tracing::callsite::rebuild_interest_cache();
    let mut base = Rig::new("stalebase", Some(DRY));
    let task = base.start(FakeHost::new());
    let want = reads_in(&mut base, 20).await;
    base.finish(task).await;

    // A device name no other test uses, so the log line is this test's.
    let mut rig = Rig::new(
        "stalebad",
        Some(
            "schema: 1\nnode: testnode\ndevices:\n  stalecase:\n    match: { hid: { port: \"1-5\" } }\n",
        ),
    );
    // 6 s > stale_after (15 s) / 3.
    shadow_profile(&rig, "settings:\n  poll.interval: 6s\n");
    let task = rig.start(FakeHost::new());
    let got = reads_in(&mut rig, 20).await;
    rig.finish(task).await;
    assert_eq!(got, want);
    let log = sink.text();
    assert!(
        log.lines()
            .any(|l| l.contains("ERROR") && l.contains("stalecase") && l.contains("poll.interval")),
        "{log}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_profile_on_battery_interval_applies_while_on_battery() {
    let run = |tag: &'static str, extra: &'static str| async move {
        let mut rig = Rig::new(tag, Some(DRY));
        if !extra.is_empty() {
            shadow_profile(&rig, extra);
        }
        let task = rig.start(FakeHost::new());
        rig.advance(4).await;
        rig.bus.add("1-5", sim_device(&ppc_outage()));
        let n = reads_in(&mut rig, 20).await;
        rig.finish(task).await;
        n
    };
    let base = run("obbase", "").await;
    let fast = run(
        "obprof",
        "settings:\n  poll.on_battery_interval: 1s\n  poll.cycle_budget: 1s\n",
    )
    .await;
    assert!(
        fast * 3 >= base * 4,
        "profile 1s: {fast}, default 2s: {base}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_reopen_keeps_the_profile_values() {
    let mut rig = Rig::new("reopen", Some(DRY));
    shadow_profile(&rig, "settings:\n  poll.interval: 2s\n");
    let stall = rupsd_driver_hid::sim::Fault::Stall {
        at: Duration::from_secs(8),
        count: 6,
    };
    rig.bus.add(
        "1-5",
        SimDevice::new(
            HidFixture::parse(&ppc()).unwrap(),
            Script::new().with(stall),
        ),
    );
    let task = rig.start(FakeHost::new());
    // Past the stall and the reopen.
    rig.advance(60).await;
    let before = rig.bus.reads("1-5");
    rig.advance(20).await;
    let n = rig.bus.reads("1-5") - before;
    rig.finish(task).await;
    assert!(n >= 8, "{n} reads in 20 s after the reopen");
}

// ---- dump over the control socket ----------------------------

const DUMP_UPS: &str = r#"{"v":1,"id":"d","op":"dump","args":{"device":"ups"}}"#;

#[tokio::test(start_paused = true)]
async fn dump_over_the_socket_round_trips_through_the_worker_with_default_settings() {
    let mut rig = Rig::new("dump", Some(DRY));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(3).await;
    let r = rig.ask(DUMP_UPS).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    let text = r["result"]["fixture"].as_str().unwrap();
    let got = HidFixture::parse(text).unwrap();
    let want = HidFixture::parse(&ppc()).unwrap();
    assert_eq!(got.descriptor, want.descriptor);
    assert_eq!(got.feature, want.feature);
    assert_eq!(got.usb, want.usb);
    assert!(text.contains("# host kernel test-kernel\n"), "{text}");
    assert!(text.contains("# host node testnode\n"), "{text}");
    assert_eq!(r["result"]["host"]["node_id"], json!("testnode"));
    assert_eq!(r["result"]["host"]["distro"], json!("testix"));
    // The host summary never carries a hostname or the machine id.
    assert!(!r["result"].to_string().contains("machine"), "{r}");
    // The device is still polled and online afterwards.
    rig.advance(10).await;
    let st = rig.status().await;
    assert_eq!(
        st["result"]["devices"][0]["lifecycle"],
        json!("online"),
        "{st}"
    );
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn dump_of_an_unknown_device_is_no_such_device() {
    let mut rig = Rig::new("dumpnone", Some(DRY));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    let r = rig
        .ask(r#"{"v":1,"id":"d","op":"dump","args":{"device":"nope"}}"#)
        .await;
    assert_eq!(r["error"]["code"], json!("no_such_device"), "{r}");
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn dump_of_a_device_that_left_is_no_such_device() {
    let mut rig = Rig::new("dumpgone", Some(DRY));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(3).await;
    rig.bus.remove("1-5");
    rig.advance(5).await;
    let r = rig.ask(DUMP_UPS).await;
    assert_eq!(r["error"]["code"], json!("no_such_device"), "{r}");
    rig.finish(task).await;
}

// ---- device commands -------------------------------------------

fn command_line(device: &str, command: &str) -> String {
    format!(
        r#"{{"v":1,"id":"c","op":"device_command","args":{{"device":"{device}","command":"{command}"}}}}"#
    )
}

fn commands_of(r: &Value) -> Vec<(String, String)> {
    r["result"]["commands"]
        .as_array()
        .unwrap_or_else(|| panic!("no commands in {r}"))
        .iter()
        .map(|c| {
            (
                c["name"].as_str().unwrap().to_owned(),
                c["state"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn device_commands_lists_every_command_with_its_state() {
    let mut rig = Rig::new("cmdlist", Some(DRY));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(3).await;
    let r = rig
        .ask(r#"{"v":1,"id":"c","op":"device_commands","args":{"device":"ups"}}"#)
        .await;
    assert_eq!(r["ok"], json!(true), "{r}");
    let l = commands_of(&r);
    let names: Vec<_> = l.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        [
            "beeper.enable",
            "beeper.disable",
            "beeper.mute",
            "test.battery.start.quick",
            "test.battery.stop"
        ]
    );
    // The profile offers all five and the descriptor carries them.
    for (n, want) in [
        ("beeper.enable", "allowed"),
        ("beeper.disable", "allowed"),
        ("beeper.mute", "allowed"),
        ("test.battery.start.quick", "allowed"),
        ("test.battery.stop", "allowed"),
    ] {
        assert!(l.contains(&(n.to_owned(), want.to_owned())), "{n}: {l:?}");
    }
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn an_offered_command_goes_on_to_the_device_without_config() {
    let mut rig = Rig::new("cmdallow", Some(DRY));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(3).await;
    // A real write and read-back through the simulated bus.
    let r = rig.ask(&command_line("ups", "test.battery.stop")).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    assert_eq!(r["result"]["result"], json!("ok"));
    rig.advance(1).await;
    let e = rig.until(EventName::DeviceCommand, 2).await;
    assert_eq!(payload(&e, "result"), "ok");
    assert_eq!(payload(&e, "command"), "test.battery.stop");
    assert!(
        payload(&e, "origin")
            .as_str()
            .unwrap()
            .starts_with("control:uid="),
        "{e:?}"
    );
    // Other names keep their own reasons.
    let r = rig.ask(&command_line("ups", "shutdown.now")).await;
    assert_eq!(r["error"]["code"], json!("unknown_command"), "{r}");
    let r = rig.ask(&command_line("nope", "beeper.mute")).await;
    assert_eq!(r["error"]["code"], json!("no_such_device"), "{r}");
    // The next status read followed: the device is still read and online.
    let r = rig.ask(&command_line("ups", "test.battery.stop")).await;
    assert_eq!(r["ok"], json!(true), "a second write reads back too: {r}");
    let r = rig
        .ask(r#"{"v":1,"id":"c","op":"device_commands","args":{"device":"ups"}}"#)
        .await;
    let l = commands_of(&r);
    assert!(
        l.contains(&("test.battery.stop".to_owned(), "allowed".to_owned())),
        "{l:?}"
    );
    // The device is still polled afterwards.
    rig.advance(10).await;
    let st = rig.status().await;
    assert_eq!(
        st["result"]["devices"][0]["lifecycle"],
        json!("online"),
        "{st}"
    );
    rig.finish(task).await;
}

// ---- reload -------------------------------------------------------

const RELOAD: &str = r#"{"v":1,"id":"r","op":"reload"}"#;

fn write_cfg(rig: &Rig, text: &str) {
    std::fs::write(rig.dir.path().join("config/rupsd.yaml"), text).unwrap();
}

fn keys(r: &Value, list: &str) -> Vec<String> {
    r["result"][list]
        .as_array()
        .unwrap_or_else(|| panic!("no {list} in {r}"))
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect()
}

const LB_OFF: &str = "status:\n  ignore_device_lb: true\n";

#[tokio::test(start_paused = true)]
async fn a_good_reload_applies_a_new_charge_low_and_rewrites_the_copy() {
    let first = "schema: 1\nnode: testnode\npolicy:\n  charge_low: 10\n";
    let second = "schema: 1\nnode: testnode\npolicy:\n  charge_low: 40\n";
    let mut rig = Rig::new("rl-charge", Some(first));
    shadow_profile(&rig, LB_OFF);
    let task = rig.start(FakeHost::new());
    rig.advance(4).await;
    rig.bus.add("1-5", sim_device(&ppc_outage_charge(25)));
    rig.advance(8).await;
    assert_eq!(rig.count(EventName::SourceCritical), 0, "{:?}", rig.names());
    write_cfg(&rig, second);
    let r = rig.ask(RELOAD).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    assert!(
        keys(&r, "applied").contains(&"policy.charge_low".to_owned()),
        "{r}"
    );
    assert!(keys(&r, "restart_needed").is_empty(), "{r}");
    assert_eq!(
        explain_line(&rig, "policy.charge_low").await["value"],
        json!("40")
    );
    assert_eq!(std::fs::read_to_string(copy_path(&rig)).unwrap(), second);
    let crit = rig.until(EventName::SourceCritical, 30).await;
    assert_eq!(rule_of(&crit), "charge", "{crit:?}");
    assert_eq!(payload(&crit, "limit"), &json!(40));
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_bad_reload_changes_nothing_and_says_so_once() {
    let first = "schema: 1\nnode: testnode\npolicy:\n  charge_low: 10\n";
    let mut rig = Rig::new("rl-bad", Some(first));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(2).await;
    write_cfg(&rig, BAD_LINE3);
    for _ in 0..2 {
        let r = rig.ask(RELOAD).await;
        assert_eq!(r["ok"], json!(false), "{r}");
        assert_eq!(r["error"]["code"], json!("config_invalid"), "{r}");
        assert!(
            r["error"]["msg"].as_str().unwrap().contains("line 3"),
            "{r}"
        );
    }
    rig.advance(1).await;
    assert_eq!(
        rig.count(EventName::ConfigInvalid),
        1,
        "one event per error"
    );
    let st = rig.status().await;
    assert_eq!(
        st["result"]["policy"]["health"]["config"]["state"],
        json!("degraded"),
        "{st}"
    );
    assert_eq!(std::fs::read_to_string(copy_path(&rig)).unwrap(), first);
    assert_eq!(
        explain_line(&rig, "policy.charge_low").await["value"],
        json!("10")
    );
    // A fixed file clears the health entry and rewrites the copy.
    let fixed = "schema: 1\nnode: testnode\npolicy:\n  charge_low: 20\n";
    write_cfg(&rig, fixed);
    let r = rig.ask(RELOAD).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    let st = rig.status().await;
    assert!(
        st["result"]["policy"]["health"].get("config").is_none(),
        "{st}"
    );
    assert_eq!(std::fs::read_to_string(copy_path(&rig)).unwrap(), fixed);
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_reload_of_the_error_the_daemon_started_with_stays_silent() {
    let mut rig = Rig::new("rl-same", Some(BAD_LINE3));
    std::fs::write(copy_path(&rig), GOOD_COPY).unwrap();
    let task = rig.start(FakeHost::new());
    rig.until(EventName::ConfigInvalid, 5).await;
    rig.advance(2).await;
    let r = rig.ask(RELOAD).await;
    assert_eq!(r["error"]["code"], json!("config_invalid"), "{r}");
    rig.advance(1).await;
    assert_eq!(rig.count(EventName::ConfigInvalid), 1);
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn disabling_the_action_by_reload_returns_to_dry_run_at_once() {
    let mut rig = Rig::new("rl-off", Some(ENABLED));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::ActionCheckPassed, 20).await;
    rig.advance(3).await;
    let st = rig.status().await;
    assert_eq!(st["result"]["policy"]["actions"][0]["enabled"], json!(true));
    write_cfg(&rig, DRY);
    let r = rig.ask(RELOAD).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    assert!(
        keys(&r, "applied").contains(&"actions.poweroff.enabled".to_owned()),
        "{r}"
    );
    let st = rig.status().await;
    assert_eq!(
        st["result"]["policy"]["actions"][0]["enabled"],
        json!(false),
        "{st}"
    );
    rig.bus.add("1-5", sim_device(&ppc_outage()));
    let done = rig.until(EventName::ShutdownCommitted, 60).await;
    assert_eq!(payload(&done, "mode"), &json!("dry_run"));
    rig.advance(5).await;
    assert_eq!(rig.logind.power_offs(), 0);
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn enabling_the_action_by_reload_runs_the_check_before_going_live() {
    let mut rig = Rig::new("rl-on", Some(DRY));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(3).await;
    assert_eq!(rig.count(EventName::ActionCheckPassed), 0);
    write_cfg(&rig, ENABLED);
    let r = rig.ask(RELOAD).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    rig.until(EventName::ActionCheckPassed, 20).await;
    rig.advance(3).await;
    rig.bus.add("1-5", sim_device(&ppc_outage()));
    let done = rig.until(EventName::ShutdownCommitted, 60).await;
    assert_eq!(payload(&done, "mode"), &json!("live"));
    rig.advance(5).await;
    assert_eq!(rig.logind.power_offs(), 1);
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn enabling_by_reload_with_a_failing_check_stays_in_dry_run() {
    let mut rig = Rig::new("rl-on-fail", Some(DRY));
    rig.logind.answer(LogindAnswer::No);
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    write_cfg(&rig, ENABLED);
    let r = rig.ask(RELOAD).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    rig.until(EventName::ActionCheckFailed, 20).await;
    rig.bus.add("1-5", sim_device(&ppc_outage()));
    let done = rig.until(EventName::ShutdownCommitted, 60).await;
    assert_eq!(payload(&done, "mode"), &json!("dry_run"));
    rig.advance(5).await;
    assert_eq!(rig.logind.power_offs(), 0);
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_reload_during_a_countdown_is_busy_and_applies_nothing() {
    let first = "schema: 1\nnode: testnode\npolicy:\n  charge_low: 10\n  grace: 60s\n";
    let mut rig = Rig::new("rl-busy", Some(first));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(2).await;
    let s = rig
        .ask(r#"{"v":1,"id":"s","op":"shutdown","args":{"reason":"test"}}"#)
        .await;
    assert_eq!(s["ok"], json!(true), "{s}");
    rig.until(EventName::ShutdownPending, 10).await;
    write_cfg(
        &rig,
        "schema: 1\nnode: testnode\npolicy:\n  charge_low: 20\n  grace: 60s\n",
    );
    let r = rig.ask(RELOAD).await;
    assert_eq!(r["error"]["code"], json!("busy"), "{r}");
    assert!(
        r["error"]["msg"]
            .as_str()
            .unwrap()
            .contains("shutdown pending"),
        "{r}"
    );
    assert_eq!(
        explain_line(&rig, "policy.charge_low").await["value"],
        json!("10")
    );
    assert_eq!(std::fs::read_to_string(copy_path(&rig)).unwrap(), first);
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn what_needs_a_restart_is_listed_and_not_applied() {
    let dev = "devices:\n  ups:\n    match: { hid: { port: \"1-5\" } }\n    power_value: ";
    let first = format!(
        "schema: 1\nnode: testnode\noutputs:\n  mqtt:\n    host: a.example\npolicy:\n  charge_low: 10\n{dev}2\n"
    );
    let second = format!(
        "schema: 1\nnode: testnode\noutputs:\n  mqtt:\n    host: b.example\npolicy:\n  charge_low: 20\n  min_supplies: 1\n{dev}3\n"
    );
    let mut rig = Rig::new("rl-restart", Some(&first));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(2).await;
    write_cfg(&rig, &second);
    let r = rig.ask(RELOAD).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    let restart = keys(&r, "restart_needed");
    assert!(
        restart.contains(&"devices.ups.power_value".to_owned()),
        "{r}"
    );
    assert!(restart.contains(&"outputs.mqtt.host".to_owned()), "{r}");
    assert!(restart.contains(&"policy.min_supplies".to_owned()), "{r}");
    let applied = keys(&r, "applied");
    assert_eq!(applied, vec!["policy.charge_low".to_owned()], "{r}");
    let st = rig.status().await;
    assert_eq!(
        st["result"]["policy"]["min_supplies"],
        json!(2),
        "unchanged: {st}"
    );
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn new_profiles_wait_for_a_reconnect_and_the_reply_says_which_devices() {
    let mut rig = Rig::new("rl-profiles", Some(DRY));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(2).await;
    let r = rig.ask(RELOAD).await;
    assert_eq!(r["result"]["profiles"]["changed"], json!(false), "{r}");
    shadow_profile(&rig, "settings:\n  policy.charge_low: 90\n");
    let r = rig.ask(RELOAD).await;
    assert_eq!(r["result"]["profiles"]["changed"], json!(true), "{r}");
    assert_eq!(
        r["result"]["profiles"]["joined_keep"],
        json!(["ups"]),
        "{r}"
    );
    // The joined device keeps the profile it was identified with.
    assert_eq!(
        explain_line(&rig, "policy.charge_low").await["value"],
        json!("30")
    );
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn per_device_settings_of_a_joined_device_follow_the_reload() {
    let first = "schema: 1\nnode: testnode\ndevices:\n  ups:\n    match: { hid: { port: \"1-5\" } }\n    policy.charge_low: 10\n";
    let second = first.replace("charge_low: 10", "charge_low: 55");
    let mut rig = Rig::new("rl-device", Some(first));
    shadow_profile(&rig, LB_OFF);
    let task = rig.start(FakeHost::new());
    rig.advance(4).await;
    rig.bus.add("1-5", sim_device(&ppc_outage_charge(40)));
    rig.advance(8).await;
    assert_eq!(rig.count(EventName::SourceCritical), 0, "{:?}", rig.names());
    write_cfg(&rig, &second);
    let r = rig.ask(RELOAD).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    let crit = rig.until(EventName::SourceCritical, 30).await;
    assert_eq!(payload(&crit, "limit"), &json!(55), "{crit:?}");
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn the_worker_poll_timing_follows_the_reload() {
    let mut rig = Rig::new("rl-poll", Some(DRY));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(2).await;
    write_cfg(
        &rig,
        "schema: 1\nnode: testnode\ndevice_defaults:\n  poll:\n    interval: 2s\n",
    );
    let r = rig.ask(RELOAD).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    assert!(
        keys(&r, "applied").contains(&"poll.interval".to_owned()),
        "{r}"
    );
    assert_eq!(
        explain_line(&rig, "poll.interval").await["value"],
        json!("2s")
    );
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn the_sighup_trigger_runs_the_same_reload() {
    let first = "schema: 1\nnode: testnode\npolicy:\n  charge_low: 10\n";
    let mut rig = Rig::new("rl-hup", Some(first));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(2).await;
    write_cfg(
        &rig,
        "schema: 1\nnode: testnode\npolicy:\n  charge_low: 20\n",
    );
    rig.hup.send(()).unwrap();
    rig.advance(2).await;
    assert_eq!(
        explain_line(&rig, "policy.charge_low").await["value"],
        json!("20")
    );
    write_cfg(&rig, BAD_LINE3);
    rig.hup.send(()).unwrap();
    rig.advance(2).await;
    assert_eq!(rig.count(EventName::ConfigInvalid), 1);
    assert_eq!(
        explain_line(&rig, "policy.charge_low").await["value"],
        json!("20")
    );
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn disabling_by_reload_makes_a_commit_the_new_thresholds_cause_dry_run() {
    let first = format!("{ENABLED}policy:\n  deadtime: 300s\n  max_on_battery: 600s\n");
    let second = format!("{DRY}policy:\n  deadtime: 300s\n  max_on_battery: 60s\n");
    let mut rig = Rig::new("rl-off-cross", Some(&first));
    shadow_profile(&rig, LB_OFF);
    let task = rig.start(FakeHost::new());
    rig.until(EventName::ActionCheckPassed, 20).await;
    rig.advance(3).await;
    rig.bus.add("1-5", sim_device(&ppc_outage_charge(90)));
    rig.advance(76).await;
    assert_eq!(rig.count(EventName::SourceCritical), 0, "{:?}", rig.names());
    write_cfg(&rig, &second);
    let r = rig.ask(RELOAD).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    let done = rig.until(EventName::ShutdownCommitted, 30).await;
    assert_eq!(payload(&done, "mode"), &json!("dry_run"));
    rig.advance(3).await;
    assert_eq!(read_state(&rig)["commit"]["mode"], json!("dry_run"));
    assert_eq!(rig.logind.power_offs(), 0);
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_reload_after_a_dry_run_commit_is_accepted_and_can_enable() {
    let mut rig = Rig::new("rl-after-dry", Some(DRY));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(2).await;
    rig.ask(r#"{"v":1,"id":"s","op":"shutdown"}"#).await;
    rig.until(EventName::ShutdownCommitted, 30).await;
    write_cfg(&rig, ENABLED);
    let r = rig.ask(RELOAD).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    rig.until(EventName::ActionCheckPassed, 20).await;
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn explain_keeps_running_values_and_shows_the_pending_ones() {
    let dev = "devices:\n  ups:\n    match: { hid: { port: \"1-5\" } }\n    power_value: 2\n";
    let first = format!("schema: 1\nnode: testnode\npolicy:\n  min_supplies: 2\n{dev}");
    let second = format!("schema: 1\nnode: testnode\npolicy:\n  min_supplies: 1\n{dev}");
    let mut rig = Rig::new("rl-pending", Some(&first));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(2).await;
    write_cfg(&rig, &second);
    let r = rig.ask(RELOAD).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    let l = explain_line(&rig, "policy.min_supplies").await;
    assert_eq!(l["value"], json!("2"), "{l}");
    assert_eq!(l["pending_restart"], json!("1"), "{l}");
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_refused_reload_keeps_the_actual_config_source() {
    let mut rig = Rig::new("rl-source", Some(DRY));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(2).await;
    write_cfg(&rig, BAD_LINE3);
    rig.ask(RELOAD).await;
    let r = rig
        .ask(r#"{"v":1,"id":"e","op":"explain","args":{"device":"ups"}}"#)
        .await;
    assert_eq!(r["result"]["config"]["source"], json!("file"), "{r}");
    assert!(
        r["result"]["config"]["error"]
            .as_str()
            .unwrap()
            .contains("line 3")
    );
    rig.finish(task).await;
}

#[tokio::test]
async fn a_reload_the_caller_gave_up_on_is_never_applied() {
    // Sent before the caller closes: applied, and the caller sees it.
    let (tx, mut rx) = oneshot::channel::<Result<(), crate::control::Refusal>>();
    tx.send(Ok(())).unwrap();
    assert!(matches!(reload::settle(&mut rx), Some(Ok(()))));
    // Not sent: the caller closes, and the loop must see that.
    let (tx, mut rx) = oneshot::channel::<Result<(), crate::control::Refusal>>();
    assert!(reload::settle(&mut rx).is_none());
    assert!(tx.is_closed());
}

mod staged_hooks;

mod host_sync;

// ---- staged actions --------------------------------------------

mod staged {
    use super::*;
    use rupsd_types::{Action, ActionError, BootTime, CheckResult};

    #[derive(Clone, Copy)]
    enum How {
        Fast(u64),
        Hang,
        Fail,
        Panic,
    }

    /// A test-only action for the earlier stages.
    struct Fake {
        name: &'static str,
        stage: Stage,
        how: How,
        runs: Arc<AtomicU32>,
        /// Counts the runs that got to their end.
        ends: Arc<AtomicU32>,
    }

    impl Action for Fake {
        fn name(&self) -> &str {
            self.name
        }
        fn stage(&self) -> Stage {
            self.stage
        }
        async fn check(&self) -> CheckResult {
            CheckResult {
                ok: true,
                detail: "fake".into(),
                checked_at: Rfc3339("2026-12-10T10:00:00Z".into()),
            }
        }
        async fn run(&self, _deadline: BootTime) -> Result<(), ActionError> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            match self.how {
                How::Fast(s) => {
                    tokio::time::sleep(Duration::from_secs(s)).await;
                    self.ends.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
                How::Hang => std::future::pending().await,
                How::Fail => Err(ActionError {
                    detail: "nope".into(),
                }),
                How::Panic => panic!("a panicking action"),
            }
        }
    }

    struct Rigged {
        cmd: mpsc::UnboundedSender<RunnerCmd>,
        cancel: CancellationToken,
        logind: FakeLogind,
        runs: Arc<AtomicU32>,
        ends: Arc<AtomicU32>,
        /// The newest state the fake store was given.
        saved: Arc<Mutex<Option<PersistedState>>>,
    }

    /// A store that acks at once, so only the stage budget can delay.
    fn rig(how: Option<How>, budget: u64) -> Rigged {
        match how {
            Some(h) => rig_many(&[("pre", h)], budget),
            None => rig_many(&[], budget),
        }
    }

    fn rig_many(hows: &[(&'static str, How)], budget: u64) -> Rigged {
        let (tx, mut rx) = mpsc::channel::<crate::state::CommitMsg>(16);
        let saved = Arc::new(Mutex::new(None));
        let s = saved.clone();
        tokio::spawn(async move {
            while let Some(m) = rx.recv().await {
                if let crate::state::CommitMsg::Set(w) | crate::state::CommitMsg::Supersede(w) = m {
                    *s.lock().unwrap() = Some(w.state);
                    let _ = w.ack.send(());
                }
            }
        });
        let logind = FakeLogind::default();
        let runs = Arc::new(AtomicU32::new(0));
        let ends = Arc::new(AtomicU32::new(0));
        let (events, _rx) = broadcast::channel(64);
        std::mem::forget(_rx);
        let clock: Arc<dyn ClockSource> = Arc::new(TokioClock::new(1_800_000_000));
        let (_ptx, persist_rx) = watch::channel(PersistedState::new(BOOT));
        std::mem::forget(_ptx);
        let (to_loop, _lrx) = mpsc::unbounded_channel();
        std::mem::forget(_lrx);
        let mut runner = runner::Runner::new(
            enabled_cfg(),
            logind.clone(),
            None,
            runner::Wiring {
                clock: clock.clone(),
                events: Events { tx: events, clock },
                commit_tx: tx,
                persist_rx,
                to_loop,
            },
        );
        for (name, how) in hows {
            runner = runner.with_early(Fake {
                name,
                stage: Stage::PreShutdown,
                how: *how,
                runs: runs.clone(),
                ends: ends.clone(),
            });
        }
        if !hows.is_empty() {
            runner = runner.with_budget(Duration::from_secs(budget));
        }
        let (cmd, cmd_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        tokio::spawn(runner.run(cmd_rx, cancel.clone()));
        Rigged {
            cmd,
            cancel,
            logind,
            runs,
            ends,
            saved,
        }
    }

    fn record(attempts: u32, pre_done: Option<bool>) -> CommitRecord {
        let mut actions = BTreeMap::from([(
            "poweroff".to_owned(),
            ActionProgress {
                stage: Stage::PowerOff,
                attempts,
                done: false,
                last_error: None,
            },
        )]);
        if let Some(done) = pre_done {
            actions.insert(
                "pre".to_owned(),
                ActionProgress {
                    stage: Stage::PreShutdown,
                    attempts: 0,
                    done,
                    last_error: None,
                },
            );
        }
        CommitRecord::Live {
            boot_id: BOOT.into(),
            reason: "t".into(),
            committed_at: Rfc3339("2026-12-10T10:00:00Z".into()),
            committed_boottime: None,
            hook_budget_ms: None,
            early_starts: 0,
            actions,
        }
    }

    fn commit(r: &Rigged, record: CommitRecord, mode: CommitMode) {
        r.cmd
            .send(RunnerCmd::Commit {
                record,
                mode,
                reason: "t".into(),
                boot_id: BOOT.into(),
            })
            .unwrap();
    }

    async fn at_ms(ms: u64) {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn power_off_waits_for_a_fast_action() {
        let r = rig(Some(How::Fast(2)), 10);
        commit(&r, record(0, None), CommitMode::Live);
        at_ms(1500).await;
        assert_eq!(r.runs.load(Ordering::SeqCst), 1);
        assert_eq!(r.logind.power_offs(), 0, "still waiting");
        at_ms(1000).await;
        assert_eq!(r.logind.power_offs(), 1, "went when the action finished");
        let saved = r.saved.lock().unwrap().clone().unwrap();
        let Some(CommitRecord::Live { actions, .. }) = saved.commit else {
            panic!("no live record")
        };
        assert!(actions["pre"].done);
        r.cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn power_off_starts_at_the_budget_when_the_action_hangs() {
        let r = rig(Some(How::Hang), 5);
        commit(&r, record(0, None), CommitMode::Live);
        at_ms(4500).await;
        assert_eq!(r.logind.power_offs(), 0);
        at_ms(1000).await;
        assert_eq!(r.logind.power_offs(), 1);
        at_ms(20_000).await;
        assert_eq!(r.runs.load(Ordering::SeqCst), 1);
        r.cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn a_failing_or_panicking_action_does_not_stop_power_off() {
        for how in [How::Fail, How::Panic] {
            let r = rig(Some(how), 5);
            commit(&r, record(0, None), CommitMode::Live);
            at_ms(1000).await;
            assert_eq!(r.runs.load(Ordering::SeqCst), 1);
            assert_eq!(r.logind.power_offs(), 1);
            r.cancel.cancel();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_empty_earlier_stage_adds_no_delay() {
        let r = rig(None, 0);
        commit(&r, record(0, None), CommitMode::Live);
        at_ms(10).await;
        assert_eq!(r.logind.power_offs(), 1);
        r.cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn a_finished_action_is_skipped_after_a_restart() {
        let r = rig(Some(How::Fast(1)), 5);
        commit(&r, record(0, Some(true)), CommitMode::Live);
        at_ms(100).await;
        assert_eq!(r.runs.load(Ordering::SeqCst), 0);
        assert_eq!(r.logind.power_offs(), 1);
        r.cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_earlier_runs_once_power_off_was_attempted() {
        let r = rig(Some(How::Fast(1)), 5);
        commit(&r, record(1, Some(false)), CommitMode::Live);
        at_ms(100).await;
        assert_eq!(r.runs.load(Ordering::SeqCst), 0);
        assert_eq!(r.logind.power_offs(), 1);
        r.cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn a_dry_run_commit_runs_no_earlier_action() {
        let r = rig(Some(How::Fast(1)), 5);
        let rec = CommitRecord::DryRun {
            boot_id: BOOT.into(),
            reason: "t".into(),
            committed_at: Rfc3339("2026-12-10T10:00:00Z".into()),
        };
        commit(&r, rec, CommitMode::DryRun);
        at_ms(10_000).await;
        assert_eq!(r.runs.load(Ordering::SeqCst), 0);
        assert_eq!(r.logind.power_offs(), 0);
        r.cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn disabling_goes_to_dry_run_before_anything_runs() {
        let r = rig(Some(How::Fast(1)), 5);
        r.cmd.send(RunnerCmd::SetEnabled(false, 1)).unwrap();
        commit(&r, record(0, None), CommitMode::Live);
        at_ms(10_000).await;
        assert_eq!(r.runs.load(Ordering::SeqCst), 0);
        assert_eq!(r.logind.power_offs(), 0);
        r.cancel.cancel();
    }

    fn progress(r: &Rigged, name: &str) -> ActionProgress {
        let saved = r.saved.lock().unwrap().clone().unwrap();
        let Some(CommitRecord::Live { actions, .. }) = saved.commit else {
            panic!("no live record")
        };
        actions[name].clone()
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_and_a_panic_are_recorded() {
        for how in [How::Fail, How::Panic] {
            let r = rig(Some(how), 5);
            commit(&r, record(0, None), CommitMode::Live);
            at_ms(1000).await;
            let p = progress(&r, "pre");
            assert!(p.done);
            assert!(p.last_error.is_some(), "{p:?}");
            r.cancel.cancel();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_action_past_the_budget_is_dropped() {
        let r = rig(Some(How::Fast(20)), 2);
        commit(&r, record(0, None), CommitMode::Live);
        at_ms(3000).await;
        assert_eq!(r.logind.power_offs(), 1);
        at_ms(60_000).await;
        assert_eq!(r.ends.load(Ordering::SeqCst), 0, "it must not complete");
        let p = progress(&r, "pre");
        assert!(!p.done, "nothing wrote after the budget");
        r.cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn the_stage_ends_when_the_slower_action_does() {
        let r = rig_many(&[("a", How::Fast(1)), ("b", How::Fast(3))], 10);
        commit(&r, record(0, None), CommitMode::Live);
        at_ms(2500).await;
        assert_eq!(r.runs.load(Ordering::SeqCst), 2, "both started together");
        assert_eq!(r.logind.power_offs(), 0);
        at_ms(1000).await;
        assert_eq!(r.ends.load(Ordering::SeqCst), 2);
        assert_eq!(r.logind.power_offs(), 1);
        r.cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_live_commit_starts_nothing_twice() {
        let r = rig(Some(How::Fast(2)), 10);
        commit(&r, record(0, None), CommitMode::Live);
        at_ms(500).await;
        commit(&r, record(0, None), CommitMode::Live);
        at_ms(10_000).await;
        assert_eq!(r.runs.load(Ordering::SeqCst), 1);
        assert_eq!(r.logind.power_offs(), 1);
        r.cancel.cancel();
    }
}

// ---- notify hooks ----------------------------------------------------

const HOOK_NODE: &str = "schema: 1\nnode: testnode\n";

/// A script in the rig's dir; the path.
fn hook_script(rig: &Rig, name: &str, body: &str) -> String {
    let p = rig.dir.path().join(name);
    std::fs::write(&p, format!("{body}\n")).unwrap();
    p.display().to_string()
}

fn hook_yaml(prefix: &str, name: &str, on: &str, script: &str, more: &str) -> String {
    let actions = if prefix.contains("actions:") {
        String::new()
    } else {
        "actions:\n".to_owned()
    };
    format!(
        "{prefix}{actions}  hooks:\n    {name}:\n      on: {on}\n      command: [/bin/sh, {script}]\n{more}"
    )
}

fn marker(rig: &Rig, name: &str) -> String {
    std::fs::read_to_string(rig.dir.path().join(name)).unwrap_or_default()
}

#[tokio::test(start_paused = true)]
async fn a_bad_hook_is_an_ordinary_config_error_with_the_last_good_path() {
    for (tag, hook, want) in [
        (
            "notbuilt",
            "  hooks:\n    h:\n      on: sunrise\n      command: [/bin/sh]\n",
            "actions.hooks.h.on",
        ),
        (
            "backend",
            "  hooks:\n    h:\n      on: on_line\n      unit: a.service\n",
            "actions.hooks.h.unit",
        ),
    ] {
        // No copy: the daemon does not start.
        let bad = format!("{HOOK_NODE}actions:\n{hook}");
        let rig = Rig::new(&format!("hk-{tag}-none"), Some(&bad));
        let err = rig.start(FakeHost::new()).await.unwrap().unwrap_err();
        assert_eq!(err.daemon_exit_code(), 78, "{tag}: {err}");
        assert!(err.to_string().contains(want), "{tag}: {err}");
        // A good copy: it runs on the copy and says why.
        let mut rig = Rig::new(&format!("hk-{tag}-copy"), Some(&bad));
        std::fs::write(copy_path(&rig), GOOD_COPY).unwrap();
        let task = rig.start(FakeHost::new());
        let e = rig.until(EventName::ConfigInvalid, 5).await;
        assert!(
            payload(&e, "error").as_str().unwrap().contains(want),
            "{tag}: {e:?}"
        );
        rig.finish(task).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_reload_applies_hooks_and_a_bad_hook_changes_nothing() {
    let mut rig = Rig::new("hk-reload", Some(HOOK_NODE));
    let s = hook_script(&rig, "h.sh", "exit 0");
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(2).await;
    // Added.
    write_cfg(&rig, &hook_yaml(HOOK_NODE, "h", "on_battery", &s, ""));
    let r = rig.ask(RELOAD).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    assert_eq!(keys(&r, "applied"), ["actions.hooks.h"], "{r}");
    assert!(keys(&r, "restart_needed").is_empty(), "{r}");
    // Changed.
    write_cfg(
        &rig,
        &hook_yaml(HOOK_NODE, "h", "on_line", &s, "      timeout: 20s\n"),
    );
    let r = rig.ask(RELOAD).await;
    assert_eq!(keys(&r, "applied"), ["actions.hooks.h"], "{r}");
    // Nothing changed.
    let r = rig.ask(RELOAD).await;
    assert!(keys(&r, "applied").is_empty(), "{r}");
    // A bad one is refused whole.
    write_cfg(&rig, &hook_yaml(HOOK_NODE, "h", "sunrise", &s, ""));
    let r = rig.ask(RELOAD).await;
    assert_eq!(r["error"]["code"], json!("config_invalid"), "{r}");
    assert!(
        r["error"]["msg"]
            .as_str()
            .unwrap()
            .contains("actions.hooks.h.on"),
        "{r}"
    );
    rig.collect();
    assert_eq!(rig.count(EventName::ConfigInvalid), 1);
    // Removed.
    write_cfg(&rig, HOOK_NODE);
    let r = rig.ask(RELOAD).await;
    assert_eq!(keys(&r, "applied"), ["actions.hooks.h"], "{r}");
    rig.finish(task).await;
}

#[tokio::test]
async fn an_outage_runs_the_on_battery_hook_once_through_the_daemon() {
    let mut rig = Rig::new("hk-outage", None);
    let s = hook_script(
        &rig,
        "h.sh",
        &format!(
            "echo \"$RUPSD_TRIGGER $RUPSD_NODE $RUPSD_DEVICE $RUPSD_POWER\" >> {0}/ran; echo hello",
            rig.dir.path().display()
        ),
    );
    write_cfg(&rig, &hook_yaml(HOOK_NODE, "tell-me", "on_battery", &s, ""));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(2).await;
    rig.bus.add("1-5", sim_device(&ppc_outage()));
    let e = rig.until(EventName::HookFinished, 30).await;
    assert_eq!(payload(&e, "hook"), &json!("tell-me"));
    assert_eq!(payload(&e, "trigger"), &json!("on_battery"));
    assert_eq!(payload(&e, "result"), &json!("ok"));
    assert_eq!(payload(&e, "exit"), &json!(0));
    rig.advance(3).await;
    assert_eq!(marker(&rig, "ran"), "on_battery testnode ups on_battery\n");
    assert_eq!(rig.count(EventName::HookFinished), 1, "{:?}", rig.names());
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_hanging_hook_delays_neither_the_commit_nor_the_power_off_and_dies_with_the_daemon() {
    let mut rig = Rig::new("hk-hang", Some(ENABLED));
    let pid = rig.dir.path().join("hang.pid");
    let s = hook_script(
        &rig,
        "h.sh",
        &format!("sleep 3600 & echo $! > {}; wait", pid.display()),
    );
    write_cfg(
        &rig,
        &hook_yaml(ENABLED, "slow", "on_battery", &s, "      timeout: 1m\n"),
    );
    let task = rig.start(FakeHost::new());
    rig.until(EventName::ActionCheckPassed, 20).await;
    rig.advance(3).await;
    rig.bus.add("1-5", sim_device(&ppc_outage()));
    let done = rig.until(EventName::ShutdownCommitted, 60).await;
    assert_eq!(payload(&done, "mode"), &json!("live"));
    rig.advance(5).await;
    assert_eq!(
        rig.logind.power_offs(),
        1,
        "the hook held the power-off back"
    );
    assert_eq!(rig.count(EventName::HookFinished), 0, "it is still hanging");
    // The file exists before it has its content: retry in real time.
    let mut found = None;
    for _ in 0..400 {
        if let Ok(p) = std::fs::read_to_string(&pid)
            .unwrap_or_default()
            .trim()
            .parse::<i32>()
        {
            found = Some(p);
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let pid = found.expect("the hook started");
    rig.finish(task).await;
    let gone = |pid: i32| match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(s) => s
            .rsplit(')')
            .next()
            .is_some_and(|r| r.trim_start().starts_with('Z')),
        Err(_) => true,
    };
    for _ in 0..100 {
        if gone(pid) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(gone(pid), "the hook outlived the daemon");
}

#[tokio::test]
async fn hook_test_over_the_socket_runs_the_hook_and_returns_its_output() {
    let mut rig = Rig::new("hk-test", None);
    let s = hook_script(
        &rig,
        "h.sh",
        "echo \"test=$RUPSD_TEST\"; echo bad >&2; exit 4",
    );
    write_cfg(
        &rig,
        &hook_yaml(HOOK_NODE, "h", "on_battery", &s, "      enabled: false\n"),
    );
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    let r = rig
        .ask(r#"{"v":1,"id":"t","op":"hook_test","args":{"name":"h"}}"#)
        .await;
    assert_eq!(r["ok"], json!(true), "{r}");
    assert_eq!(r["result"]["result"], json!("failed"));
    assert_eq!(r["result"]["exit"], json!(4));
    assert_eq!(r["result"]["stdout"], json!("test=1\n"));
    assert_eq!(r["result"]["stderr"], json!("bad\n"));
    rig.collect();
    assert_eq!(rig.count(EventName::HookFinished), 1);
    let r = rig
        .ask(r#"{"v":1,"id":"t","op":"hook_test","args":{"name":"nope"}}"#)
        .await;
    assert_eq!(r["error"]["code"], json!("bad_request"), "{r}");
    let r = rig
        .ask(r#"{"v":1,"id":"t","op":"hook_test","args":{}}"#)
        .await;
    assert_eq!(r["error"]["code"], json!("bad_request"), "{r}");
    rig.finish(task).await;
}

// ---- a failed device pipeline is visible ----------------------------

/// The user drops `ups.load`, which the parent profile's `ups.realpower`
/// derives from, so the pipeline loads only under a profile that drops
/// `ups.realpower` too.
const PIPE_CFG: &str = "schema: 1\nnode: testnode\ndevices:\n  pipe:\n    match: { hid: { port: \"1-5\" } }\n    variables:\n      ups.load: { remove: true }\n";

fn shadow_without_realpower(rig: &Rig) {
    let pd = rig.dir.path().join("profiles.d");
    std::fs::create_dir_all(&pd).unwrap();
    let text = shadowed("").replacen(
        "variables:\n",
        "variables:\n  ups.realpower: { remove: true }\n",
        1,
    );
    std::fs::write(pd.join("shadow.yaml"), text).unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_device_whose_pipeline_fails_is_a_visible_problem_until_it_loads() {
    let mut rig = Rig::new("pipe-bad", Some(PIPE_CFG));
    shadow_profile(&rig, "");
    let task = rig.start(FakeHost::new());
    let e = rig.until(EventName::DeviceConfigInvalid, 30).await;
    assert!(
        payload(&e, "error").as_str().unwrap().contains("ups.load"),
        "{e:?}"
    );
    // The worker reopens and rescans: still one event.
    rig.advance(60).await;
    assert_eq!(rig.count(EventName::DeviceConfigInvalid), 1);
    assert_eq!(rig.count(EventName::DeviceAdded), 0);
    let st = rig.status().await;
    let h = &st["result"]["policy"]["health"]["device.pipe"];
    assert_eq!(h["state"], json!("degraded"), "{st}");
    assert!(h["detail"].as_str().unwrap().contains("ups.load"));
    // Configured but never joined: no view, no data, comms lost.
    assert!(
        st["result"]["devices"].as_array().unwrap().is_empty(),
        "{st}"
    );
    assert_eq!(st["result"]["policy"]["sources"][0]["comms"], json!("lost"));
    // A profile that drops `ups.realpower` and a reload load it: the
    // health entry clears.
    shadow_without_realpower(&rig);
    let r = rig.ask(RELOAD).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    rig.advance(5).await;
    let st = rig.status().await;
    assert!(
        st["result"]["policy"]["health"]
            .get("device.pipe")
            .is_none(),
        "{st}"
    );
    rig.until(EventName::DeviceAdded, 30).await;
    rig.finish(task).await;
}

async fn pipe_health(rig: &Rig) -> Value {
    rig.status().await["result"]["policy"]["health"]["device.pipe"].clone()
}

#[tokio::test(start_paused = true)]
async fn a_re_enumeration_keeps_the_failure_and_raises_nothing_new() {
    let mut rig = Rig::new("pipe-flap", Some(PIPE_CFG));
    shadow_profile(&rig, "");
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceConfigInvalid, 30).await;
    let h = pipe_health(&rig).await;
    assert!(h["detail"].as_str().unwrap().contains("restart"), "{h}");
    for _ in 0..2 {
        rig.bus.add("1-5", sim_device(&ppc_outage()));
        rig.advance(10).await;
        assert_eq!(pipe_health(&rig).await["state"], json!("degraded"));
    }
    assert_eq!(rig.count(EventName::DeviceConfigInvalid), 1);
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn an_unplugged_device_keeps_its_failure() {
    let mut rig = Rig::new("pipe-gone", Some(PIPE_CFG));
    shadow_profile(&rig, "");
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceConfigInvalid, 30).await;
    rig.bus.remove("1-5");
    rig.advance(10).await;
    assert_eq!(pipe_health(&rig).await["state"], json!("degraded"));
    assert_eq!(rig.count(EventName::DeviceConfigInvalid), 1);
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_reload_raises_an_event_only_for_a_different_error() {
    let mut rig = Rig::new("pipe-twice", Some(PIPE_CFG));
    shadow_profile(&rig, "");
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceConfigInvalid, 30).await;
    // Same error after a reload: no second event.
    write_cfg(&rig, &format!("{PIPE_CFG}policy:\n  charge_low: 20\n"));
    let r = rig.ask(RELOAD).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    rig.advance(5).await;
    assert_eq!(rig.count(EventName::DeviceConfigInvalid), 1);
    // A profile that fails differently: a second event.
    let pd = rig.dir.path().join("profiles.d");
    let text = shadowed("").replacen(
        "variables:\n",
        "variables:\n  ups.realpower: { derive: { product: [ups.no_such_input, ups.load], scale: 1 } }\n",
        1,
    );
    std::fs::write(pd.join("shadow.yaml"), text).unwrap();
    let r = rig.ask(RELOAD).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    rig.advance(5).await;
    assert_eq!(rig.count(EventName::DeviceConfigInvalid), 2);
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_command_the_file_system_refuses_degrades_a_health_entry_and_never_stops_the_daemon() {
    let mut rig = Rig::new("hk-health", None);
    let cmd = rig.dir.path().join("later");
    let yaml = format!(
        "{HOOK_NODE}actions:\n  hooks:\n    h:\n      on: on_line\n      command: [{}]\n",
        cmd.display()
    );
    write_cfg(&rig, &yaml);
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(3).await;
    let st = rig.status().await;
    let h = &st["result"]["policy"]["health"]["hook.h"];
    assert_eq!(h["state"], json!("degraded"), "{st}");
    assert!(h["detail"].as_str().unwrap().contains("later"), "{st}");
    // The same file is accepted by a reload.
    write_cfg(&rig, &format!("{yaml}      timeout: 20s\n"));
    let r = rig.ask(RELOAD).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    // Fixing the file clears the entry at the next check.
    std::fs::write(&cmd, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&cmd, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    for _ in 0..70 {
        rig.advance(1).await;
        let st = rig.status().await;
        if st["result"]["policy"]["health"].get("hook.h").is_none() {
            rig.finish(task).await;
            return;
        }
    }
    panic!("the entry was never cleared");
}

mod initial_policy_state {
    use super::*;

    fn record(live: bool) -> CommitRecord {
        let committed_at = rupsd_types::Rfc3339("2026-12-10T10:00:00Z".into());
        if live {
            CommitRecord::Live {
                boot_id: "b".into(),
                reason: "r".into(),
                committed_at,
                committed_boottime: None,
                hook_budget_ms: None,
                early_starts: 0,
                actions: BTreeMap::new(),
            }
        } else {
            CommitRecord::DryRun {
                boot_id: "b".into(),
                reason: "r".into(),
                committed_at,
            }
        }
    }

    #[test]
    fn a_restored_live_commit_is_in_the_first_state_outputs_see() {
        let e = rupsd_policy::Engine::new(rupsd_policy::PolicyConfig::default());
        let p = initial_policy(&e, Some(&record(true)));
        assert!(matches!(p.commit, Some(CommitRecord::Live { .. })));
        assert!(p.armed, "a live commit means live mode");
        let overlay = rupsd_output_nut::Overlay::from_policy(&p);
        assert!(overlay.fsd());
    }

    #[test]
    fn a_restored_dry_run_commit_shows_nothing() {
        let e = rupsd_policy::Engine::new(rupsd_policy::PolicyConfig::default());
        let p = initial_policy(&e, Some(&record(false)));
        assert!(!p.armed);
        assert!(!rupsd_output_nut::Overlay::from_policy(&p).fsd());
        let p = initial_policy(&e, None);
        assert!(!rupsd_output_nut::Overlay::from_policy(&p).fsd());
    }
}

mod resume;

// ---- device commands over MQTT -------------------------------------

#[derive(Default, Clone)]
struct Wired {
    sent: Vec<Publish>,
    subs: Vec<String>,
}

impl Wired {
    fn snapshot(&self) -> Wired {
        self.clone()
    }
}

struct FakeLink(mpsc::UnboundedReceiver<Result<Wire, String>>);

impl Link for FakeLink {
    async fn poll(&mut self) -> Result<Wire, String> {
        match self.0.recv().await {
            Some(r) => r,
            None => std::future::pending().await,
        }
    }
}

struct FakeOut(Arc<Mutex<Wired>>);

impl Outbox for FakeOut {
    fn publish(&mut self, m: &Publish) -> Result<(), SendError> {
        self.0.lock().unwrap().sent.push(m.clone());
        Ok(())
    }
    fn subscribe(&mut self, f: &str) -> Result<(), SendError> {
        self.0.lock().unwrap().subs.push(f.to_owned());
        Ok(())
    }
    fn unsubscribe(&mut self, _: &str) -> Result<(), SendError> {
        Ok(())
    }
}

type FakeMqtt = (
    mpsc::UnboundedSender<Result<Wire, String>>,
    Arc<Mutex<Wired>>,
    MqttFactory<FakeLink, FakeOut>,
);

fn fake_mqtt() -> FakeMqtt {
    let (tx, rx) = mpsc::unbounded_channel();
    let wired = Arc::new(Mutex::new(Wired::default()));
    let w = wired.clone();
    let factory: MqttFactory<FakeLink, FakeOut> = Box::new(move |_, _| (FakeLink(rx), FakeOut(w)));
    (tx, wired, factory)
}

const MQTT_CMDS: &str = "schema: 1\nnode: testnode\noutputs:\n  mqtt:\n    host: b\n    commands: [beeper.mute]\ndevices:\n  ups:\n    match: { hid: { port: \"1-5\" } }\n";

fn results_of(w: &Arc<Mutex<Wired>>) -> Vec<Value> {
    w.lock()
        .unwrap()
        .sent
        .iter()
        .filter(|p| p.topic == "rupsd/testnode/ups/result")
        .map(|p| serde_json::from_str(&p.payload).unwrap())
        .collect()
}

#[tokio::test(start_paused = true)]
async fn an_mqtt_command_goes_through_the_seam_and_comes_back_as_a_result() {
    let mut rig = Rig::new("mqttcmd", Some(MQTT_CMDS));
    let (wire, wired, factory) = fake_mqtt();
    let task = tokio::spawn(run(
        rig.deps_with(FakeHost::new(), Some(factory)),
        rig.cancel.clone(),
    ));
    wire.send(Ok(Wire::ConnAck)).unwrap();
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(3).await;
    {
        let w = wired.lock().unwrap();
        assert!(
            w.subs.contains(&"rupsd/testnode/+/cmd".to_owned()),
            "{:?}",
            w.subs
        );
        assert!(w.subs.contains(&"rupsd/testnode/+/press/+".to_owned()));
    }
    let ts = rupsd_output_mqtt::adapter::rfc3339(rig.clock.wall_secs());
    let body = format!(r#"{{"command":"beeper.mute","id":"n1","ts":"{ts}"}}"#);
    wire.send(Ok(Wire::Message {
        topic: "rupsd/testnode/ups/cmd".into(),
        payload: body.into_bytes(),
        retained: false,
    }))
    .unwrap();
    rig.advance(2).await;
    let res = results_of(&wired);
    assert_eq!(res.len(), 1, "{res:?}");
    assert_eq!(res[0]["id"], "n1");
    assert_eq!(res[0]["ok"], true, "{:?}", res[0]);
    let e = rig.until(EventName::DeviceCommand, 2).await;
    assert_eq!(payload(&e, "command"), "beeper.mute");
    assert_eq!(payload(&e, "result"), "ok");
    assert!(
        payload(&e, "origin").as_str().unwrap().starts_with("mqtt:"),
        "{e:?}"
    );
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn an_empty_command_list_means_no_subscription_and_no_watch_task() {
    let yaml = "schema: 1\nnode: testnode\noutputs:\n  mqtt:\n    host: b\n";
    let mut rig = Rig::new("mqttnocmd", Some(yaml));
    let (wire, wired, factory) = fake_mqtt();
    let task = tokio::spawn(run(
        rig.deps_with(FakeHost::new(), Some(factory)),
        rig.cancel.clone(),
    ));
    wire.send(Ok(Wire::ConnAck)).unwrap();
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(3).await;
    let w = wired.lock().unwrap().snapshot();
    assert!(
        w.subs
            .iter()
            .all(|s| !s.contains("/cmd") && !s.contains("/press")),
        "{:?}",
        w.subs
    );
    // No buttons either: discovery only carries removal markers.
    let cfg = w
        .sent
        .iter()
        .rfind(|p| p.topic == "homeassistant/device/rupsd_testnode_ups/config")
        .expect("ups discovery");
    let v: Value = serde_json::from_str(&cfg.payload).unwrap();
    assert!(
        v["cmps"]
            .as_object()
            .unwrap()
            .values()
            .all(|c| c.get("command_topic").is_none())
    );
    rig.finish(task).await;
}

// ---- the hold on the first full read, and `rupsd dump` --------

/// Feature 0x2d (boost and buck) is read by the full read only.
fn full_reads_seen(rig: &Rig) -> u64 {
    rig.bus.attempts("1-5", ReportKind::Feature, 0x2d)
}

/// The connection holds its first full read until the profile's data
/// arrives. Every outcome of the profile step sends it: a profile
/// picked, a pin that fails selection, a pipeline that fails. Each full
/// read comes well before the hold would run out by itself.
#[tokio::test(start_paused = true)]
async fn every_profile_outcome_ends_the_hold_on_the_full_read() {
    use rupsd_driver_hid::driver::PROFILE_HOLD_MAX;
    let pinned = "schema: 1\nnode: testnode\ndevices:\n  ups:\n    match: { hid: { port: \"1-5\" } }\n    profile: no-such-profile\n";
    for (tag, yaml, shadow) in [
        ("hold-ok", DRY, false),
        ("hold-pin", pinned, false),
        ("hold-pipe", PIPE_CFG, true),
    ] {
        let mut rig = Rig::new(tag, Some(yaml));
        if shadow {
            shadow_profile(&rig, "");
        }
        let task = rig.start(FakeHost::new());
        let step = Duration::from_millis(50);
        let mut claimed = None;
        let mut full = None;
        for _ in 0..200 {
            tokio::time::sleep(step).await;
            std::thread::sleep(Duration::from_millis(1));
            let now = tokio::time::Instant::now();
            if claimed.is_none() && rig.bus.reads("1-5") > 0 {
                claimed = Some(now);
            }
            if full_reads_seen(&rig) > 0 {
                full = Some(now);
                break;
            }
        }
        let (claimed, full) = (claimed.unwrap(), full.unwrap_or_else(|| panic!("{tag}")));
        assert!(
            full - claimed < PROFILE_HOLD_MAX / 2,
            "{tag}: {:?}",
            full - claimed
        );
        rig.collect();
        if shadow {
            assert_eq!(rig.count(EventName::DeviceConfigInvalid), 1, "{tag}");
        } else {
            assert_eq!(rig.count(EventName::DeviceAdded), 1, "{tag}");
        }
        rig.finish(task).await;
    }
}

/// A standalone `rupsd dump` skips what the profile the daemon would pick
/// skips: `profiles.d` included and a `devices.<name>.profile` pin
/// honoured.
#[tokio::test(start_paused = true)]
async fn a_standalone_dump_skips_by_the_daemons_profile() {
    use rupsd_driver_hid::dump::{DumpOptions, dump};
    let yaml = "schema: 1\nnode: testnode\ndevices:\n  rack:\n    match: { hid: { port: \"1-5\" } }\n    profile: pw-skip\n";
    let rig = Rig::new("dump-pin", Some(yaml));
    let pd = rig.dir.path().join("profiles.d");
    std::fs::create_dir_all(&pd).unwrap();
    // Matches no device: only the pin selects it.
    std::fs::write(
        pd.join("pw-skip.yaml"),
        "schema: 1\nprofile_version: 1\nid: pw-skip\nextends: powerwalker-vi-1200-shl\n\
         driver: hid\nmatch:\n  hid:\n    usb:\n      vid: 0x06da\n      pid: [0x0001]\n\
         hid:\n  skip_reports: [0x2d]\n",
    )
    .unwrap();
    let opts = |profiles| DumpOptions {
        port: None,
        redact: true,
        host: HostSummary {
            kernel: "k".into(),
            distro: "d".into(),
            rupsd_version: "0".into(),
            node_id: "n".into(),
        },
        timeout: Duration::from_secs(1),
        pacing: Duration::ZERO,
        profiles,
    };
    let known = |_: u16, _: u16| true;
    // The embedded profiles alone: the device's own, nothing skipped.
    let out = dump(&rig.bus, &opts(None), known).await.unwrap();
    assert!(!out.text.contains("# skipped by profile"), "{}", out.text);
    assert!(full_reads_seen(&rig) > 0);
    let before = full_reads_seen(&rig);
    let profiles = config::dump_profiles(&rig.paths()).unwrap();
    let out = dump(&rig.bus, &opts(Some(profiles)), known).await.unwrap();
    assert_eq!(out.profile.as_deref(), Some("pw-skip"));
    assert!(
        out.text.contains("# host profile pw-skip\n"),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("# skipped by profile: 2d\n"),
        "{}",
        out.text
    );
    assert_eq!(full_reads_seen(&rig), before, "0x2d never requested");
}

mod self_test;
