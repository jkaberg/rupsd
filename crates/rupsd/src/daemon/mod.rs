//! `rupsd daemon`: assembles the tested pieces.
//! Everything that touches the host comes in through [`Deps`], so the
//! whole daemon runs against fakes in tests.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_core::Stream;
use rupsd_action_host::{Backend, Logind, PowerOffConfig, WakeAlarm};
use rupsd_driver_hid::discover::UsbBus;
use rupsd_output_mqtt::adapter::{
    AdapterConfig, AdapterInputs, Link, MqttAdapter, Outbox, TokioClock as MqttClock,
};
use rupsd_output_mqtt::client::ClientConfig;
use rupsd_output_mqtt::discovery::DiscoveryConfig;
use rupsd_output_mqtt::publisher::{CLEANUP_WINDOW, DEBOUNCE, Plan, PlanConfig};
use rupsd_output_mqtt::topics::Topics;
use rupsd_policy::Engine;
use rupsd_types::seam::{Output, OutputInput};
use rupsd_types::{
    BootTime, CommitRecord, DeviceView, Event, Health, HealthState, PolicyState, Rfc3339,
};
use serde_json::Value;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::control::ErrorCode;
use crate::control::requests::{EngineSink, Requests};
use crate::control::server::{ControlSocket, DumpFn, ExplainFn};
use crate::events;
use crate::hostenv::{Heartbeat, HostEnv, HostKind, Watchdog};
use crate::manager::{DeviceManager, NameStore};
use crate::state::{self, StoreConfig};
use rupsd_driver_hid::dump::HostSummary;

mod commands;
pub mod config;
mod devices;
mod dumps;
pub(crate) mod hooks;
mod hostsync;
mod policy;
pub mod real;
mod reload;
mod resume;
mod runner;
mod selftest;

/// Where the daemon reads and writes (all injectable).
#[derive(Debug, Clone)]
pub struct Paths {
    /// Holds `rupsd.yaml`.
    pub config_dir: PathBuf,
    /// `state.json`, `names.json`, `wake.json`, ring dumps.
    pub state_dir: PathBuf,
    pub socket: PathBuf,
    /// User profiles (`*.yaml`); may not exist.
    pub profiles_dir: PathBuf,
    /// The RTC alarm file of `wake_after`.
    pub rtc_alarm: PathBuf,
}

impl Paths {
    /// The production layout with `config_dir`
    /// replaced when `--config` is given.
    pub fn standard(config_dir: Option<PathBuf>) -> Self {
        let config_dir = config_dir.unwrap_or_else(|| PathBuf::from("/etc/rupsd"));
        Self {
            profiles_dir: config_dir.join("profiles.d"),
            config_dir,
            state_dir: PathBuf::from("/var/lib/rupsd"),
            socket: PathBuf::from(crate::control::DEFAULT_SOCKET),
            rtc_alarm: PathBuf::from("/sys/class/rtc/rtc0/wakealarm"),
        }
    }
}

/// Boot time and wall time, from one place.
pub trait ClockSource: Send + Sync + std::fmt::Debug + 'static {
    fn boot_now(&self) -> BootTime;
    /// Seconds since the Unix epoch.
    fn wall_secs(&self) -> u64;
    /// Total time this host has spent suspended since boot: the gap
    /// between the boot clock (counts suspend) and the monotonic clock
    /// (does not). It only grows; a jump of it is a resume.
    fn suspended(&self) -> Duration {
        Duration::ZERO
    }
}

/// Builds the broker connection from the resolved settings. Not called
/// when `outputs.mqtt.host` is unset.
pub type MqttFactory<L, O> = Box<dyn FnOnce(&ClientConfig, &Plan) -> (L, O) + Send>;

/// The parts the daemon is built from.
pub struct Deps<B, G, L, O> {
    pub bus: B,
    pub logind: G,
    /// systemd and polkit, for the `unit` hooks.
    pub systemd: Arc<dyn rupsd_action_host::Systemd>,
    pub host: Arc<dyn HostEnv>,
    pub paths: Paths,
    pub clock: Arc<dyn ClockSource>,
    /// The machine's hostname, the default `node` outside containers.
    pub hostname: Option<String>,
    /// What `dump` says about this host (kernel, distro, version). The
    /// daemon sets `node_id` from the `node` setting.
    pub host_summary: HostSummary,
    /// The settings `main` already read (for `runtime`); `None` reads them.
    pub picked: Option<config::Picked>,
    pub mqtt: Option<MqttFactory<L, O>>,
    /// Every event is sent here; the caller keeps a receiver to look at.
    pub events: broadcast::Sender<Event>,
    /// Ticked by the policy loop.
    pub heartbeat: Heartbeat,
    /// What the watchdog thread does when the loop stops ticking;
    /// `None` runs no watchdog thread.
    pub on_hang: Option<Box<dyn Fn() + Send + 'static>>,
    /// Each message asks for a reload, as `reload` on the control socket
    /// does. `real` feeds it from SIGHUP; tests inject.
    pub reload: Option<mpsc::UnboundedReceiver<()>>,
}

impl<B, G, L, O> std::fmt::Debug for Deps<B, G, L, O> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Deps")
            .field("paths", &self.paths)
            .field("hostname", &self.hostname)
            .finish_non_exhaustive()
    }
}

/// Why the daemon could not start.
#[derive(Debug, thiserror::Error)]
pub enum StartupError {
    #[error("{0}")]
    Config(String),
    #[error("{0}")]
    Profile(String),
}

impl StartupError {
    /// The `rupsd daemon` process exit: sysexits `EX_CONFIG`.
    pub fn daemon_exit_code(&self) -> u8 {
        match self {
            StartupError::Config(_) | StartupError::Profile(_) => 78,
        }
    }
}

/// Event publishing: the broadcast and the clock that stamps events.
#[derive(Clone)]
pub struct Events {
    tx: broadcast::Sender<Event>,
    clock: Arc<dyn ClockSource>,
}

impl Events {
    /// Boot and wall time now, for `events::from_decision`.
    pub fn clock(&self) -> events::Clock {
        events::Clock {
            boot_now: self.clock.boot_now(),
            wall_now_secs: self.clock.wall_secs(),
        }
    }

    pub fn at(&self) -> Rfc3339 {
        self.clock().at()
    }

    pub fn emit(&self, e: Event) {
        tracing::info!(event = e.name.as_str(), scope = ?e.scope, payload = ?e.payload, "event");
        // No receiver is not an error: nobody listens yet.
        let _ = self.tx.send(e);
    }
}

/// `CLOCK_BOOTTIME` and the wall clock.
#[derive(Debug, Default)]
pub struct BootClock;

impl ClockSource for BootClock {
    fn boot_now(&self) -> BootTime {
        let t = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
        BootTime(Duration::new(
            u64::try_from(t.tv_sec).unwrap_or(0),
            u32::try_from(t.tv_nsec).unwrap_or(0),
        ))
    }

    fn wall_secs(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }

    fn suspended(&self) -> Duration {
        let ts = |id| {
            let t = rustix::time::clock_gettime(id);
            Duration::new(
                u64::try_from(t.tv_sec).unwrap_or(0),
                u32::try_from(t.tv_nsec).unwrap_or(0),
            )
        };
        ts(rustix::time::ClockId::Boottime).saturating_sub(ts(rustix::time::ClockId::Monotonic))
    }
}

/// Boot time on tokio time (so paused-time tests work).
#[cfg(test)]
#[derive(Debug)]
pub struct TokioClock {
    start: tokio::time::Instant,
    wall: u64,
    /// Nanoseconds the host has been "suspended": boot and wall time
    /// moved on, tokio time (monotonic) did not.
    jumped: std::sync::atomic::AtomicU64,
}

#[cfg(test)]
impl TokioClock {
    /// A boot that started an hour before `new`.
    pub fn new(wall: u64) -> Self {
        Self {
            start: tokio::time::Instant::now(),
            wall,
            jumped: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// A resume: the host slept for `d`; no reading arrived meanwhile.
    pub fn jump(&self, d: Duration) {
        let n = u64::try_from(d.as_nanos()).unwrap();
        self.jumped
            .fetch_add(n, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(test)]
impl ClockSource for TokioClock {
    fn boot_now(&self) -> BootTime {
        BootTime(Duration::from_secs(3600) + self.start.elapsed() + self.suspended())
    }

    fn wall_secs(&self) -> u64 {
        self.wall + (self.start.elapsed() + self.suspended()).as_secs()
    }

    fn suspended(&self) -> Duration {
        Duration::from_nanos(self.jumped.load(std::sync::atomic::Ordering::SeqCst))
    }
}

/// The control socket's input: what the bridge task sends.
struct Feed(mpsc::Receiver<OutputInput>);

impl Stream for Feed {
    type Item = OutputInput;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<OutputInput>> {
        self.0.poll_recv(cx)
    }
}

/// Turn the daemon's watches and event broadcast into the `Output` seam's
/// stream: the policy first (so a view never outruns its source), then
/// the views, then whatever changes.
async fn bridge(
    mut views: watch::Receiver<Vec<DeviceView>>,
    mut policy: watch::Receiver<PolicyState>,
    mut events: broadcast::Receiver<Event>,
    tx: mpsc::Sender<OutputInput>,
    cancel: CancellationToken,
) {
    let mut sent: BTreeMap<Arc<str>, DeviceView> = BTreeMap::new();
    let first = policy.borrow_and_update().clone();
    if tx.send(OutputInput::Policy(first)).await.is_err() {
        return;
    }
    loop {
        let all = views.borrow_and_update().clone();
        for v in all {
            if sent.get(&v.name) != Some(&v) {
                sent.insert(v.name.clone(), v.clone());
                if tx.send(OutputInput::View(v)).await.is_err() {
                    return;
                }
            }
        }
        let item = tokio::select! {
            () = cancel.cancelled() => return,
            r = views.changed() => { if r.is_err() { return } continue }
            r = policy.changed() => {
                if r.is_err() { return }
                OutputInput::Policy(policy.borrow_and_update().clone())
            }
            e = events.recv() => match e {
                Ok(e) => OutputInput::Event(e),
                Err(broadcast::error::RecvError::Lagged(n)) => OutputInput::Lagged(n),
                Err(broadcast::error::RecvError::Closed) => return,
            },
        };
        if tx.send(item).await.is_err() {
            return;
        }
    }
}

/// State dir gate: `Err(why)` keeps the action
/// in dry-run.
fn check_state_dir(host: &dyn HostEnv, dir: &Path) -> Result<(), String> {
    use crate::hostenv::StateDirStatus as S;
    let mut status = host.state_dir_check(dir);
    if status == S::Missing && std::fs::create_dir_all(dir).is_ok() {
        status = host.state_dir_check(dir);
    }
    match status {
        S::Writable => Ok(()),
        S::Missing => Err(format!("state dir {} does not exist", dir.display())),
        S::ReadOnly(why) => Err(format!(
            "state dir {} is not writable: {why}",
            dir.display()
        )),
        S::NotPersistent(why) => Err(format!(
            "state dir {} does not survive a restart: {why}",
            dir.display()
        )),
    }
}

/// The policy state outputs see before the policy loop first publishes.
fn initial_policy(engine: &Engine, commit: Option<&CommitRecord>) -> rupsd_types::PolicyState {
    let mut p = engine.policy_state_with(commit.cloned());
    // A live commit exists only in live mode.
    p.armed = matches!(commit, Some(CommitRecord::Live { .. }));
    p
}

/// Read the password files; the port is bound (and retried) by the task.
fn start_nut(
    n: &rupsd_output_nut::NutConfig,
    views: watch::Receiver<Vec<DeviceView>>,
) -> Result<rupsd_output_nut::NutServer, String> {
    rupsd_output_nut::NutServer::new(n.clone(), views)
}

/// `outputs.mqtt.password_file`: mode 0600 or 0640, the first line.
fn read_password(path: &str) -> Result<String, String> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    let mode = meta.permissions().mode() & 0o7777;
    if mode & !0o640 != 0 {
        return Err(format!("{path} has mode {mode:o}; it must be 0600 or 0640"));
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    Ok(text.lines().next().unwrap_or("").to_owned())
}

fn dump_fn(hub: Arc<dumps::DumpHub>) -> DumpFn {
    Arc::new(move |device| {
        let hub = hub.clone();
        Box::pin(async move { hub.dump(&device).await })
    })
}

fn explain_fn(
    store: devices::ExplainStore,
    config: Arc<Mutex<Value>>,
    pending: Arc<Mutex<BTreeMap<String, String>>>,
) -> ExplainFn {
    Arc::new(move |device, key| {
        let g = store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let name = match (device, g.len()) {
            (Some(d), _) => d.to_owned(),
            (None, 1) => g.keys().next().cloned().unwrap_or_default(),
            (None, 0) => return Err((ErrorCode::NoSuchDevice, "no device yet".into())),
            (None, _) => {
                return Err((
                    ErrorCode::BadRequest,
                    "several devices: pass `device`".into(),
                ));
            }
        };
        let Some(mut rep) = g.get(&name).cloned() else {
            return Err((ErrorCode::NoSuchDevice, format!("no device named {name}")));
        };
        if let Some(k) = key {
            rep.filter(k);
        }
        let mut v = serde_json::to_value(&rep).map_err(|e| (ErrorCode::Internal, e.to_string()))?;
        if let Some(o) = v.as_object_mut() {
            let c = config
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            o.insert("config".into(), c);
        }
        // A key changed in the file that needs a restart: the line shows the
        // running value, this the file's.
        let pend = pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(lines) = v.get_mut("settings").and_then(Value::as_array_mut) {
            for l in lines {
                let want = l["key"].as_str().and_then(|k| pend.get(k)).cloned();
                if let (Some(p), Some(o)) = (want, l.as_object_mut()) {
                    o.insert("pending_restart".into(), Value::String(p));
                }
            }
        }
        Ok(v)
    })
}

/// Run until `cancel` fires or startup fails.
pub async fn run<B, G, L, O>(
    deps: Deps<B, G, L, O>,
    cancel: CancellationToken,
) -> Result<(), StartupError>
where
    B: UsbBus + Clone,
    G: Logind,
    L: Link,
    O: Outbox,
{
    let Deps {
        bus,
        logind,
        systemd,
        host,
        paths,
        clock,
        hostname,
        host_summary,
        picked,
        mqtt,
        events: events_tx,
        heartbeat,
        on_hang,
        reload,
    } = deps;
    let ev = Events {
        tx: events_tx.clone(),
        clock: clock.clone(),
    };
    // The context files of the `unit` hooks live beside the control
    // socket, in the runtime directory.
    let units = hooks::Units::new(
        systemd,
        paths
            .socket
            .parent()
            .map_or_else(|| PathBuf::from("/run/rupsd"), Path::to_path_buf)
            .join("hooks"),
    );

    // Settings first: nothing starts on a bad config (exit 3).
    let picked = match picked {
        Some(p) => p,
        None => config::pick(&paths)?,
    };
    let cfg = Arc::new(config::load(
        &paths,
        picked,
        host.kind(),
        hostname.as_deref(),
    )?);
    tracing::info!(node = %cfg.node, kind = ?host.kind(), "settings loaded");
    for w in hooks::budget_warnings(&cfg) {
        tracing::warn!(key = %w.key, "{}", w.message);
    }
    let mut health = BTreeMap::new();
    if let Some(h) = config::report_fallback(&cfg.source, &ev) {
        health.insert("config".to_owned(), h);
    }

    // Boot id and state dir.
    let boot_id = host.boot_id().unwrap_or_else(|e| {
        tracing::error!(error = %e, "no boot id: state restore is disabled");
        String::new()
    });
    let state_ok = check_state_dir(&*host, &paths.state_dir);
    if let Err(why) = &state_ok {
        tracing::error!("{why}; the action will not leave dry-run");
    }
    // The last-good copy follows every clean load of the file, never the
    // fallback itself. Best effort.
    if let Some(text) = &cfg.raw
        && let Err(e) = config::write_last_good(&paths.state_dir, text)
    {
        tracing::warn!(error = %e, "cannot write the last-good copy of rupsd.yaml");
    }

    // StateStore load and restore.
    let mut restored = state::load(&paths.state_dir, &boot_id, clock.boot_now());
    tracing::info!(
        new_boot = restored.new_boot,
        newer = restored.newer,
        "state loaded"
    );
    for e in std::mem::take(&mut restored.events) {
        ev.emit(e);
    }
    let live_commit = match &restored.state.commit {
        Some(r @ CommitRecord::Live { .. }) => Some(r.clone()),
        _ => None,
    };
    let attempts_done = match &live_commit {
        Some(CommitRecord::Live { actions, .. }) => {
            actions.get("poweroff").map_or(0, |a| a.attempts)
        }
        _ => 0,
    };

    let mut pc = cfg.policy.clone();
    pc.boot_id.clone_from(&boot_id);
    let engine = Engine::new(pc);

    let (names_store, names_warning) = NameStore::load(&paths.state_dir.join("names.json"));
    if let Some(w) = names_warning {
        tracing::error!("names.json: {w}");
    }
    let manager = Arc::new(Mutex::new(DeviceManager::new(
        names_store,
        cfg.matches.clone(),
    )));
    let known = manager
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .known_names();
    let (names_tx, names_rx) = watch::channel(known);
    let (device_health_tx, device_health_rx) = watch::channel(BTreeMap::new());
    let (hook_health_tx, hook_health_rx) = watch::channel(BTreeMap::new());
    let (hook_states_tx, hook_states_rx) = watch::channel(Vec::new());

    // Channels.
    let (dev_tx, dev_rx) = mpsc::channel(64);
    let (h8_tx, h8_rx) = mpsc::channel(8);
    // The MQTT adapter holds a clone of the port when commands are on.
    let (output_port, output_rx) = crate::control::requests::OutputPort::channel();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (msg_tx, msg_rx) = mpsc::unbounded_channel();
    let (views_tx, views_rx) = watch::channel(Vec::<DeviceView>::new());
    let (policy_tx, policy_rx) =
        watch::channel(initial_policy(&engine, restored.state.commit.as_ref()));
    let (persist_tx, persist_rx) = watch::channel(restored.state.clone());
    let (commit_tx, commit_rx) = mpsc::channel(8);
    let (hook_state_tx, hook_state_rx) = watch::channel(restored.state.hooks.clone());
    // What the staged hooks keep, shared by the scheduler and the runner.
    let (staged_log, staged_rx) = hooks::StagedLog::new(restored.state.staged.clone());
    // The config's hooks, for both: a reload changes them while idle.
    let (live_tx, live_rx) = watch::channel(Arc::new(hooks::Live::of(&cfg)));
    let (scan_tx, scan_rx) = oneshot::channel();
    let mut tasks: Vec<JoinHandle<()>> = Vec::new();

    // StateStore.
    tasks.push(tokio::spawn(state::run_with_staged(
        StoreConfig {
            dir: paths.state_dir.clone(),
            trace: None,
            commit: live_commit.clone(),
            blocked: restored.write_blocked,
        },
        persist_rx.clone(),
        commit_rx,
        events_tx.clone(),
        hook_state_rx,
        staged_rx,
    )));

    // Action runner.
    let po = &cfg.poweroff;
    let po_cfg = PowerOffConfig {
        enabled: po.enabled,
        backend: if po.command_backend {
            Backend::Command
        } else {
            Backend::Logind
        },
        command: po.command.clone(),
        systemctl_fallback: host.kind() != HostKind::Docker,
        host_stop_time: po.host_stop_time,
        attempt_timeout: po.attempt_timeout,
        attempts_done,
        ..PowerOffConfig::default()
    };
    let wake = po.wake_after.map(|after| {
        (
            WakeAlarm::new(paths.rtc_alarm.clone(), paths.state_dir.join("wake.json")),
            after,
        )
    });
    let hook_actions_tx = msg_tx.clone();
    // The NUT server is built before the runner: host sync joins the
    // budget only when the output really runs.
    let nut = cfg.nut.as_ref().map(|n| {
        (
            n,
            start_nut(n, views_rx.clone()).map(|s| s.with_policy(policy_rx.clone())),
        )
    });
    let hostsync = match &nut {
        Some((n, Ok(_))) => n.hostsync,
        _ => Duration::ZERO,
    };
    let (sync_tx, sync_rx) = watch::channel(None);
    let runner = runner::Runner::new(
        po_cfg,
        logind,
        wake,
        runner::Wiring {
            clock: clock.clone(),
            events: ev.clone(),
            commit_tx: commit_tx.clone(),
            persist_rx: persist_rx.clone(),
            to_loop: msg_tx,
        },
    )
    .with_staged(hostsync::HostSync::wrap(
        Arc::new(
            hooks::HookStaged::new(
                live_rx.clone(),
                staged_log.clone(),
                ev.clone(),
                clock.clone(),
            )
            .with_units(units.clone()),
        ),
        hostsync,
        sync_rx,
    ));
    tasks.push(tokio::spawn(runner.run(cmd_rx, cancel.clone())));

    // NUT-protocol server (read-only; a failure degrades, never exits). A
    // taken port is retried with backoff and health `nut` follows.
    let mut nut_health = None;
    if let Some((n, built)) = nut {
        for w in n.warnings() {
            tracing::warn!("nut: {w}");
        }
        match built {
            Ok(server) => {
                if !hostsync.is_zero() {
                    tasks.push(tokio::spawn(rupsd_output_nut::host_sync(
                        server.handle(),
                        policy_rx.clone(),
                        Arc::new(output_port.clone()),
                        cancel.clone(),
                    )));
                }
                let (htx, hrx) = watch::channel(Health {
                    state: HealthState::Ok,
                    detail: String::new(),
                });
                tasks.push(tokio::spawn(server.run_retrying(
                    htx,
                    Duration::from_secs(1),
                    Duration::from_secs(60),
                    cancel.clone(),
                )));
                nut_health = Some(hrx);
            }
            Err(why) => {
                tracing::error!("nut: {why}; the output stays off");
                health.insert(
                    "nut".to_owned(),
                    Health {
                        state: HealthState::Degraded,
                        detail: why,
                    },
                );
            }
        }
    }

    // Control socket (an adapter: a failure degrades, never exits).
    let explain: devices::ExplainStore = Arc::default();
    let explain_config = Arc::new(Mutex::new(cfg.source.explain_json()));
    let pending: Arc<Mutex<BTreeMap<String, String>>> = Arc::default();
    let (cfg_tx, cfg_rx) = watch::channel(cfg.clone());
    let (reload_tx, reload_rx) = mpsc::channel(4);
    let reloader = Arc::new(reload::Reloader {
        paths: paths.clone(),
        kind: host.kind(),
        hostname: hostname.clone(),
        events: ev.clone(),
        cfg: cfg_tx,
        to_loop: reload_tx,
        explain_config: explain_config.clone(),
        explain: explain.clone(),
        pending: pending.clone(),
        reported: Mutex::new(cfg.fallback_error()),
        gate: tokio::sync::Mutex::new(()),
    });
    if let Some(mut rx) = reload {
        let (r, stop) = (reloader.clone(), cancel.clone());
        tasks.push(tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = stop.cancelled() => break,
                    m = rx.recv() => if m.is_none() { break },
                }
                match r.reload().await {
                    Ok(_) => {}
                    Err((code, msg)) => tracing::warn!(code = code.as_str(), "reload: {msg}"),
                }
            }
        }));
    }
    // The self-test record the command gate and the policy loop share.
    let self_tests = selftest::Shared::restore(restored.state.self_test.starts.clone());
    let dump_hub = dumps::DumpHub::new(HostSummary {
        node_id: cfg.node.clone(),
        ..host_summary
    });
    let command_hub = commands::CommandHub::with_tests(
        ev.clone(),
        Some(commands::SelfTestInputs {
            views: views_rx.clone(),
            shared: self_tests.clone(),
        }),
    );
    // MQTT adapter (never in the safety path).
    let mut mqtt_health = None;
    if let (Some(m), Some(factory)) = (&cfg.mqtt, mqtt) {
        match start_mqtt(&cfg.node, m, factory) {
            Ok((adapter, link, outbox, plan_health)) => {
                let inputs = AdapterInputs {
                    views: views_rx.clone(),
                    policy: policy_rx.clone(),
                    events: events_tx.subscribe(),
                    known_names: names_rx.clone(),
                };
                let (htx, hrx) = plan_health;
                let mclock = MqttClock::new(clock.wall_secs());
                let adapter = if m.commands.is_empty() {
                    adapter
                } else {
                    let (atx, arx) = watch::channel(commands::Accepted::new());
                    tasks.push(tokio::spawn(commands::accepted_watch(
                        command_hub.clone(),
                        views_rx.clone(),
                        m.commands.clone(),
                        atx,
                        cancel.clone(),
                    )));
                    adapter.with_commands(rupsd_output_mqtt::commands::CommandIo {
                        port: Arc::new(output_port.clone()),
                        opt_in: m.commands.clone(),
                        accepted: arx,
                        label: m.client_id.clone(),
                        // Read live: the clock may be set after start.
                        wall: {
                            let c = clock.clone();
                            Arc::new(move || i64::try_from(c.wall_secs()).unwrap_or(0))
                        },
                    })
                };
                tasks.push(tokio::spawn(adapter.run(
                    link,
                    outbox,
                    mclock,
                    inputs,
                    htx,
                    cancel.clone(),
                )));
                mqtt_health = Some(hrx);
            }
            Err(why) => {
                tracing::error!("mqtt: {why}; the output stays off");
                health.insert(
                    "mqtt".to_owned(),
                    Health {
                        state: HealthState::Down,
                        detail: why,
                    },
                );
            }
        }
    }

    let (hook_test_tx, hook_test_rx) = mpsc::channel(4);
    match ControlSocket::bind_output_with(
        &paths.socket,
        h8_tx,
        Some(explain_fn(explain.clone(), explain_config, pending)),
        Some(dump_fn(dump_hub.clone())),
        Some(reloader.hook()),
    ) {
        Ok(sock) => {
            let sock = sock
                .with_hook_test(hooks::test_fn(hook_test_tx))
                .with_command(commands::command_fn(command_hub.clone()))
                .with_hook_staged(hooks::staged_fn(live_rx.clone()));
            let (ftx, frx) = mpsc::channel(64);
            tasks.push(tokio::spawn(bridge(
                views_rx.clone(),
                policy_rx.clone(),
                events_tx.subscribe(),
                ftx,
                cancel.clone(),
            )));
            let stop = cancel.clone().cancelled_owned();
            tasks.push(tokio::spawn(sock.run(Feed(frx), stop)));
        }
        Err(e) => {
            tracing::error!(path = %paths.socket.display(), error = %e, "cannot bind the control socket");
            health.insert(
                "control".to_owned(),
                Health {
                    state: HealthState::Down,
                    detail: format!("cannot bind {}: {e}", paths.socket.display()),
                },
            );
        }
    }

    // Hooks: they listen, and never sit in the policy's path.
    tasks.push(tokio::spawn(hooks::follow(
        cfg_rx.clone(),
        live_tx,
        cancel.clone(),
    )));
    let scheduler = hooks::Scheduler::new(
        hooks::Inputs {
            live: live_rx,
            events: events_tx.subscribe(),
            views: views_rx.clone(),
            policy: policy_rx.clone(),
            tests: hook_test_rx,
            health: hook_health_tx,
        },
        ev.clone(),
        clock.clone(),
    )
    .with_state(restored.state.hooks.clone(), hook_state_tx)
    .with_staged(staged_log, hook_actions_tx)
    .with_units(units)
    .with_states(hook_states_tx);
    tasks.push(tokio::spawn(scheduler.run(cancel.clone())));

    // Devices.
    let supervisor = devices::Supervisor {
        cfg: cfg_rx,
        manager: manager.clone(),
        bus,
        clock: clock.clone(),
        events: ev.clone(),
        out: dev_tx,
        ring_dir: paths.state_dir.join("rings"),
        explain,
        dumps: dump_hub,
        commands: command_hub.clone(),
        names: names_tx,
        health: device_health_tx,
        first_scan: Some(scan_tx),
    };
    tasks.push(tokio::spawn(supervisor.run(cancel.clone())));

    // The policy loop.
    let sink_clock = clock.clone();
    let sink = EngineSink::new(
        engine,
        Box::new(move || sink_clock.boot_now()) as policy::ClockFn,
    );
    let pl = policy::PolicyLoop {
        requests: Requests::shared(sink, manager)
            .with_commands(commands::runner(command_hub))
            .with_host_sync(sync_tx),
        clock: clock.clone(),
        events: ev,
        host: host.clone(),
        heartbeat: heartbeat.clone(),
        views_tx,
        policy_tx,
        persist_tx,
        commit_tx,
        runner_tx: cmd_tx,
        mqtt_health,
        nut_health,
        trace: None,
        device_health: device_health_rx,
        hook_health: hook_health_rx,
        hook_states: hook_states_rx,
        health,
        enabled: cfg.poweroff.enabled,
        state_ok,
        boot_id,
        restored: policy::Restored {
            inputs: restored.inputs,
            commit: live_commit,
            sources: restored.state.sources,
        },
        self_test: selftest::Tracker::new(self_tests, restored.state.self_test.holds),
    };
    tasks.push(tokio::spawn(pl.run(
        dev_rx,
        h8_rx,
        output_rx,
        msg_rx,
        reload_rx,
        cancel.clone(),
    )));

    // The watchdog thread watches the loop's heartbeat.
    let _watchdog = match on_hang {
        Some(on_hang) => {
            let period = host.watchdog_interval().unwrap_or(Duration::from_secs(10));
            match Watchdog::spawn(period, &heartbeat, on_hang) {
                Ok(w) => Some(w),
                Err(e) => {
                    tracing::error!(error = %e, "no watchdog thread");
                    None
                }
            }
        }
        None => None,
    };

    // READY after the settings and the first device scan.
    tokio::select! {
        () = cancel.cancelled() => {}
        r = scan_rx => {
            if r.is_ok() {
                host.notify_ready();
                tracing::info!("ready");
            }
            cancel.cancelled().await;
        }
    }
    for t in tasks {
        let _ = tokio::time::timeout(Duration::from_secs(10), t).await;
    }
    Ok(())
}

type MqttStart<L, O> = (
    MqttAdapter,
    L,
    O,
    (watch::Sender<Health>, watch::Receiver<Health>),
);

fn start_mqtt<L: Link, O: Outbox>(
    node: &str,
    m: &config::MqttSettings,
    factory: MqttFactory<L, O>,
) -> Result<MqttStart<L, O>, String> {
    if m.ca_file.is_some() && !m.tls {
        tracing::warn!("outputs.mqtt.ca_file is set but outputs.mqtt.tls is false; ignoring it");
    }
    let tls = if m.tls {
        Some(rupsd_output_mqtt::tls::client_config(m.ca_file.as_deref())?)
    } else {
        None
    };
    let topics = Topics::new(node).map_err(|e| format!("node {:?} is not a topic name", e.0))?;
    let credentials = match (&m.username, &m.password_file) {
        (Some(u), Some(f)) => Some((u.clone(), read_password(f)?)),
        (Some(u), None) => Some((u.clone(), String::new())),
        _ => None,
    };
    let client = ClientConfig {
        host: m.host.clone(),
        port: m.port,
        client_id: m.client_id.clone(),
        credentials,
        keep_alive: Duration::from_secs(30),
        tls,
    };
    let mut plan = Plan::new(PlanConfig {
        topics: topics.clone(),
        debounce: DEBOUNCE,
        heartbeat: m.heartbeat,
        cleanup_window: CLEANUP_WINDOW,
    });
    plan.enable_discovery(DiscoveryConfig {
        topics,
        entity_prefix: m.entity_prefix.clone(),
        heartbeat: m.heartbeat,
    });
    let (link, outbox) = factory(&client, &plan);
    let health = watch::channel(Health {
        state: HealthState::Down,
        detail: "connecting".into(),
    });
    Ok((
        MqttAdapter::new(plan, AdapterConfig::default()),
        link,
        outbox,
        health,
    ))
}

#[cfg(test)]
mod tests;
