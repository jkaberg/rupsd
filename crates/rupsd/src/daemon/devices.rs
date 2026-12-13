//! Discovery, workers and the mapping from worker views to the policy's
//! sources.
//!
//! One task owns the workers. A discovery event starts a worker; when the
//! worker has opened the device its identity comes back (through
//! [`Identifying`]), the name is chosen, the profile selected and the
//! pipeline built, and a mapper task turns each `WorkerView` into a
//! `DeviceView` for the policy loop.

use std::collections::{BTreeMap, BTreeSet};
use std::future::poll_fn;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_core::Stream;
use rupsd_driver_hid::discover::UsbBus;
use rupsd_driver_hid::driver::{HidConnection, HidDriver};
use rupsd_driver_hid::dump::known_ups;
use rupsd_driver_hid::profiles::{HidIdentity, HidMatcher};
use rupsd_model::explain::{ExplainInput, ExplainReport, SpecLayer, report};
use rupsd_model::profile_db::{How, SelectionError, select};
use rupsd_model::registry::Registry;
use rupsd_model::settings::{Layer, SettingValue};
use rupsd_model::variables::{Layer as VarLayer, Pipeline};
use rupsd_policy::Input;
use rupsd_types::{
    BootTime, DeviceKey, DeviceView, DiscoverEvent, Driver, DriverError, Health, HealthState,
    Identity, LifecycleState, Power, ProfileId, RawSnapshot, Rfc3339, SourceInput, SourceSettings,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::config::{
    CONFIG_FILE, Config, resolve_or_user_layer, source_settings, worker_settings,
    worker_settings_of,
};
use super::{ClockSource, Events};
use crate::events;
use crate::manager::{DeviceManager, Intent};
use crate::worker::{self, Handle, Stop, WorkerEvent, WorkerSettings, WorkerView};

/// What the policy loop gets from the devices.
#[derive(Debug)]
pub struct DevMsg {
    pub input: Input,
    pub view: DeviceView,
}

/// The reports `explain` serves, by device name.
pub type ExplainStore = Arc<Mutex<BTreeMap<String, ExplainReport>>>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone)]
struct Identified {
    key: DeviceKey,
    identity: Identity,
    hid: HidIdentity,
}

/// The `hid` driver, reporting the identity of every connection it opens
/// (the worker owns the connection; the manager needs the identity to
/// name the device).
struct Identifying<B> {
    inner: HidDriver<B>,
    tx: mpsc::UnboundedSender<Identified>,
}

impl<B: UsbBus + Clone> Driver for Identifying<B> {
    type Conn = HidConnection<B>;

    fn discover(&self) -> impl Stream<Item = DiscoverEvent> + Send {
        self.inner.discover()
    }

    async fn open(&self, key: &DeviceKey) -> Result<HidConnection<B>, DriverError> {
        use rupsd_types::Connection;
        let mut conn = self.inner.open(key).await?;
        // The full read waits for the profile, which may skip reports;
        // `on_identified` sends every device its profile data.
        conn.hold_until_profile();
        // A closed receiver only means the daemon is stopping.
        let _ = self.tx.send(Identified {
            key: key.clone(),
            identity: conn.identity().clone(),
            hid: conn.hid_identity().clone(),
        });
        Ok(conn)
    }
}

/// Everything the mapper needs once the device has a name.
struct Mapping {
    name: Arc<str>,
    profile: Option<ProfileId>,
    pipeline: Arc<Pipeline>,
    respawn: bool,
}

/// What a joined device was identified with: its profile and the config
/// whose profile db found it. A reload re-resolves the device's settings
/// with the new user and host layers and this profile chain; the profile
/// itself changes only when the device reconnects.
struct Ident {
    cfg: Arc<Config>,
    name: Arc<str>,
    profile: Option<String>,
    how: How,
}

struct Running {
    handle: Handle,
    mapper: JoinHandle<()>,
    view: watch::Receiver<WorkerView>,
    settings: watch::Sender<WorkerSettings>,
    /// The policy values the mapper sends with each source update.
    source: watch::Sender<SourceSettings>,
    ident: Option<Ident>,
    mapping: Option<oneshot::Sender<Mapping>>,
    pipeline: Arc<Mutex<Option<Arc<Pipeline>>>>,
    dumps: mpsc::Sender<worker::DumpRequest>,
    commands: mpsc::Sender<worker::CommandMsg>,
}

pub struct Supervisor<B: UsbBus + Clone> {
    /// The running config: a reload publishes a new one.
    pub cfg: watch::Receiver<Arc<Config>>,
    pub manager: Arc<Mutex<DeviceManager>>,
    pub bus: B,
    pub clock: Arc<dyn ClockSource>,
    pub events: Events,
    pub out: mpsc::Sender<DevMsg>,
    pub ring_dir: PathBuf,
    pub explain: ExplainStore,
    pub dumps: Arc<super::dumps::DumpHub>,
    pub commands: Arc<super::commands::CommandHub>,
    pub names: watch::Sender<BTreeSet<String>>,
    /// `device.<name>` health of devices whose pipeline failed to load.
    pub health: watch::Sender<BTreeMap<String, Health>>,
    /// Sent once: the first scan is done (or one rescan has passed).
    pub first_scan: Option<oneshot::Sender<()>>,
}

/// Worker offsets (counted from the worker's start, monotonic, so without
/// the time the host slept) as boot time: the one place stamps enter the
/// model. An offset is mapped when first seen, with the sleep so far
/// added, and keeps its stamp: an old read mapped again after a resume
/// must not look newer.
pub(super) struct Stamp {
    clock: Arc<dyn ClockSource>,
    epoch_boot: BootTime,
    epoch_suspended: Duration,
    seen: BTreeMap<BootTime, BootTime>,
}

impl Stamp {
    pub(super) fn new(
        clock: Arc<dyn ClockSource>,
        epoch_boot: BootTime,
        epoch_suspended: Duration,
    ) -> Self {
        Self {
            clock,
            epoch_boot,
            epoch_suspended,
            seen: BTreeMap::new(),
        }
    }

    fn of(&mut self, offset: BootTime) -> Option<BootTime> {
        if let Some(at) = self.seen.get(&offset) {
            return Some(*at);
        }
        let slept = self.clock.suspended().saturating_sub(self.epoch_suspended);
        let at = self.epoch_boot.checked_add(offset.0)?.checked_add(slept)?;
        self.seen.insert(offset, at);
        Some(at)
    }

    /// The raw snapshot with every field's `read_at` as boot time. Stamps
    /// of reads that are gone are forgotten.
    pub(super) fn raw(&mut self, raw: &RawSnapshot, last_ok: Option<BootTime>) -> RawSnapshot {
        let mut out = raw.clone();
        let mut keep: BTreeSet<BootTime> = last_ok.into_iter().collect();
        for f in out.fields.values_mut() {
            keep.insert(f.read_at);
            if let Some(at) = self.of(f.read_at) {
                f.read_at = at;
            }
        }
        self.seen.retain(|o, _| keep.contains(o));
        out
    }
}

/// Build the mapper's `DeviceView` from a worker view.
pub(super) fn build_view(
    name: &Arc<str>,
    key: &DeviceKey,
    profile: &Option<ProfileId>,
    pipeline: &Pipeline,
    stamp: &mut Stamp,
    wv: &WorkerView,
) -> DeviceView {
    let last_ok = wv.last_ok.and_then(|t| stamp.of(t));
    // The snapshot is stamped with the time of the last good read, so a
    // republished old read never looks fresh.
    let snapshot = match (&wv.snapshot, last_ok) {
        (Some(raw), Some(at)) => {
            let raw = stamp.raw(raw, wv.last_ok);
            Some(Arc::new(pipeline.evaluate(&raw, "hid", at)))
        }
        _ => None,
    };
    DeviceView {
        name: name.clone(),
        key: key.clone(),
        lifecycle: wv.state.clone(),
        snapshot,
        last_ok,
        profile: profile.clone(),
    }
}

async fn mapper(
    key: DeviceKey,
    mut rx: watch::Receiver<WorkerView>,
    ident: oneshot::Receiver<Mapping>,
    mut settings: watch::Receiver<SourceSettings>,
    out: mpsc::Sender<DevMsg>,
    mut stamp: Stamp,
) {
    let Ok(m) = ident.await else { return };
    let mut first = true;
    let mut last: Option<(DeviceView, SourceSettings)> = None;
    loop {
        let wv = rx.borrow_and_update().clone();
        let set = settings.borrow_and_update().clone();
        let view = build_view(&m.name, &key, &m.profile, &m.pipeline, &mut stamp, &wv);
        if last.as_ref() != Some(&(view.clone(), set.clone())) {
            let src = SourceInput {
                name: m.name.clone(),
                view: view.clone(),
                settings: set.clone(),
            };
            let input = match (first, m.respawn) {
                (true, true) => Input::SourceRespawned(src),
                (true, false) => Input::SourceJoined(src),
                (false, _) => Input::SourceUpdated(src),
            };
            first = false;
            last = Some((view.clone(), set));
            if out.send(DevMsg { input, view }).await.is_err() {
                return;
            }
        }
        tokio::select! {
            r = rx.changed() => if r.is_err() { return },
            // A closed settings channel only means no more reloads.
            Ok(()) = settings.changed() => {}
        }
    }
}

/// The `explain` report of one device: host settings from `cfg`, the
/// variables of the config the device was identified under (`vars`), so the
/// report agrees with the running pipeline.
fn explain_of(
    cfg: &Config,
    vars: &Config,
    name: &str,
    profile: Option<&str>,
    how: How,
    chain: &[&rupsd_model::profile::Profile],
    eff: &rupsd_model::settings::EffectiveSettings,
) -> ExplainReport {
    let entry = vars.user.devices.get(name).cloned().unwrap_or_default();
    let profile_layers: Vec<VarLayer> = chain.iter().map(|p| VarLayer::from_profile(p)).collect();
    let user_layer = VarLayer::from_device(&entry);
    let mut spec_layers: Vec<SpecLayer<'_>> = chain
        .iter()
        .zip(&profile_layers)
        .map(|(p, v)| SpecLayer {
            label: &p.id,
            layer: Layer::Profile,
            vars: v,
        })
        .collect();
    spec_layers.push(SpecLayer {
        label: CONFIG_FILE,
        layer: Layer::User,
        vars: &user_layer,
    });
    let mut rep = report(&ExplainInput {
        device: name,
        profile,
        how,
        host: &cfg.host,
        settings: eff,
        spec_layers: &spec_layers,
    });
    // The budget of the `shutdown` hooks raises the static floors.
    rep.flags.extend(
        super::hooks::warnings_for_device(
            super::hooks::budget_warnings(cfg),
            name,
            cfg.policy.source_runtime_low.contains_key(name),
        )
        .into_iter()
        .map(|w| rupsd_model::explain::Flag {
            severity: "warning".into(),
            code: w.code.into(),
            key: w.key,
            message: w.message,
        }),
    );
    rep
}

impl<B: UsbBus + Clone> Supervisor<B> {
    fn cfg(&self) -> Arc<Config> {
        self.cfg.borrow().clone()
    }

    pub async fn run(mut self, cancel: CancellationToken) {
        let first_scan = self.first_scan.take();
        let mut cfg_rx = self.cfg.clone();
        let boot_cfg = self.cfg();
        let (id_tx, mut id_rx) = mpsc::unbounded_channel();
        let (we_tx, mut we_rx) = mpsc::unbounded_channel::<WorkerEvent>();
        let driver = Arc::new(Identifying {
            inner: HidDriver::new(self.bus.clone(), boot_cfg.hid, known_ups),
            tx: id_tx,
        });
        let mut discovery = pin!(driver.discover());
        let mut state = State {
            sup: &self,
            driver: &driver,
            we_tx: &we_tx,
            running: BTreeMap::new(),
            names: BTreeMap::new(),
            joined: BTreeSet::new(),
            failed: BTreeMap::new(),
            first_scan,
        };
        let mut scan_timer = pin!(tokio::time::sleep(boot_cfg.hid.rescan));
        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                ev = poll_fn(|cx| discovery.as_mut().poll_next(cx)) => {
                    let Some(ev) = ev else { break };
                    state.on_discover(ev).await;
                    state.scanned();
                }
                Some(id) = id_rx.recv() => state.on_identified(id),
                Some(we) = we_rx.recv() => state.on_worker_event(&we),
                Ok(()) = cfg_rx.changed() => state.on_reconfigured(),
                () = &mut scan_timer, if state.first_scan.is_some() => state.scanned(),
            }
        }
        state.stop_all().await;
    }
}

struct State<'a, B: UsbBus + Clone> {
    sup: &'a Supervisor<B>,
    driver: &'a Arc<Identifying<B>>,
    we_tx: &'a mpsc::UnboundedSender<WorkerEvent>,
    running: BTreeMap<DeviceKey, Running>,
    names: BTreeMap<DeviceKey, Arc<str>>,
    /// Names that have been a source before: a new worker is a respawn.
    joined: BTreeSet<Arc<str>>,
    /// Devices whose pipeline did not load, by key: the identity to try
    /// again with on a reload, the name and the error already reported.
    failed: BTreeMap<DeviceKey, (Identified, Arc<str>, String)>,
    first_scan: Option<oneshot::Sender<()>>,
}

impl<B: UsbBus + Clone> State<'_, B> {
    fn scanned(&mut self) {
        if let Some(tx) = self.first_scan.take() {
            let _ = tx.send(());
        }
    }

    async fn on_discover(&mut self, ev: DiscoverEvent) {
        let intents = lock(&self.sup.manager).on_event(ev);
        for i in intents {
            match i {
                Intent::Start { key, .. } => {
                    // A new instance of a running key replaces its worker.
                    self.stop(&key, Stop::NewInstance, false).await;
                    self.start(key);
                }
                Intent::Stop { key } => self.stop(&key, Stop::Removed, true).await,
            }
        }
    }

    fn start(&mut self, key: DeviceKey) {
        let name_hint = self
            .names
            .get(&key)
            .map_or_else(|| key.0.clone(), |n| n.to_string());
        let (settings_tx, settings_rx) =
            watch::channel(worker_settings(&self.sup.cfg(), &name_hint));
        let (source_tx, source_rx) = watch::channel(SourceSettings::default());
        let epoch = Instant::now();
        let stamp = Stamp::new(
            self.sup.clock.clone(),
            self.sup.clock.boot_now(),
            self.sup.clock.suspended(),
        );
        let (stop_tx, stop_rx) = oneshot::channel();
        let (dumps_tx, dumps_rx) = mpsc::channel(1);
        let (cmds_tx, cmds_rx) = mpsc::channel(worker::COMMAND_QUEUE);
        let (view_tx, view_rx) = watch::channel(WorkerView {
            state: LifecycleState::Connecting,
            snapshot: None,
            last_ok: None,
            error: None,
        });
        let pipeline: Arc<Mutex<Option<Arc<Pipeline>>>> = Arc::default();
        let on_battery = {
            let pipeline = pipeline.clone();
            move |raw: &RawSnapshot| {
                let p = lock(&pipeline).clone();
                p.is_some_and(|p| {
                    p.evaluate(raw, "hid", BootTime(Duration::ZERO))
                        .status
                        .power
                        == Power::OnBattery
                })
            }
        };
        let quick = {
            let pipeline = pipeline.clone();
            move || lock(&pipeline).as_ref().map(|p| p.quick_paths().clone())
        };
        let task = tokio::spawn(worker::run(
            self.driver.clone(),
            key.clone(),
            epoch,
            settings_rx,
            on_battery,
            quick,
            view_tx,
            self.we_tx.clone(),
            Some(self.sup.ring_dir.clone()),
            stop_rx,
            dumps_rx,
            cmds_rx,
        ));
        let (map_tx, map_rx) = oneshot::channel();
        let mapper = tokio::spawn(mapper(
            key.clone(),
            view_rx.clone(),
            map_rx,
            source_rx,
            self.sup.out.clone(),
            stamp,
        ));
        self.running.insert(
            key,
            Running {
                handle: Handle::new(stop_tx, task),
                mapper,
                view: view_rx,
                settings: settings_tx,
                source: source_tx,
                ident: None,
                mapping: Some(map_tx),
                pipeline,
                dumps: dumps_tx,
                commands: cmds_tx,
            },
        );
    }

    /// Stop the worker of `key` and wait until its last view reached the
    /// policy, so a successor's first view comes after it.
    async fn stop(&mut self, key: &DeviceKey, why: Stop, announce: bool) {
        let Some(r) = self.running.remove(key) else {
            return;
        };
        // The failure record stays through a re-enumeration (the sim and
        // real hubs report one as remove plus add), so a flapping link
        // raises nothing new. It goes when the device loads.
        let last_state = r.view.borrow().state.clone();
        // A removed device cannot be dumped: no_such_device, not a hang.
        if let Some(name) = self.names.get(key) {
            self.sup.dumps.remove(name);
            self.sup.commands.remove(name);
        }
        r.handle.stop(why).await;
        let _ = r.mapper.await;
        if announce && let Some(name) = self.names.get(key) {
            let at = self.sup.events.at();
            self.sup
                .events
                .emit(events::device_removed(name, &at, &key.0, &last_state));
        }
    }

    async fn stop_all(&mut self) {
        let keys: Vec<_> = self.running.keys().cloned().collect();
        for k in keys {
            self.stop(&k, Stop::Shutdown, false).await;
        }
    }

    fn on_worker_event(&mut self, we: &WorkerEvent) {
        let name = self.names.get(&we.key);
        tracing::debug!(key = %we.key.0, name = ?name, from = we.from.as_str(), to = we.to.as_str(), "worker state");
        if let (LifecycleState::NeedsIntervention { hint }, Some(name)) = (&we.to, name) {
            let at = self.sup.events.at();
            self.sup
                .events
                .emit(events::needs_intervention(name, &at, &we.key.0, hint));
        }
    }

    /// A reload published a new config: every joined device re-resolves
    /// its settings with the profile it was identified with, and the worker,
    /// the policy and `explain` follow. A device not yet identified gets the
    /// user-layer worker timing; its profile is applied when it identifies.
    fn on_reconfigured(&mut self) {
        let new = self.sup.cfg();
        // Holds each profile db built below for the whole pass, so devices
        // of one config share a build.
        let mut dbs = Vec::new();
        for (key, run) in &mut self.running {
            let Some(id) = &run.ident else {
                let hint = self
                    .names
                    .get(key)
                    .map_or_else(|| key.0.clone(), ToString::to_string);
                run.settings.send_replace(worker_settings(&new, &hint));
                continue;
            };
            let db = id.cfg.db.get();
            dbs.push(db.clone());
            let chain = match &id.profile {
                Some(p) => db.chain(p).unwrap_or_default(),
                None => Vec::new(),
            };
            let eff = resolve_or_user_layer(&new, &id.name, &chain, id.profile.as_deref());
            run.settings.send_replace(worker_settings_of(&new, &eff));
            run.source.send_replace(source_settings(&eff));
            let rep = explain_of(
                &new,
                &id.cfg,
                &id.name,
                id.profile.as_deref(),
                id.how,
                &chain,
                &eff,
            );
            lock(&self.sup.explain).insert(id.name.to_string(), rep);
        }
        // A device whose pipeline failed tries again with the new config.
        let again: Vec<Identified> = self.failed.values().map(|(i, _, _)| i.clone()).collect();
        for id in again {
            self.on_identified(id);
        }
    }

    /// The device joins nothing. Say so once per distinct error: an event,
    /// a degraded `device.<name>` health entry, and a log line.
    fn pipeline_failed(&mut self, name: &Arc<str>, at: &Rfc3339, id: Identified, error: String) {
        let seen = self
            .failed
            .get(&id.key)
            .is_some_and(|(_, _, e)| *e == error);
        if !seen {
            tracing::error!(device = %name, "variables: {error}");
            self.sup
                .events
                .emit(events::device_config_invalid(name, at, &error));
        }
        self.failed
            .insert(id.key.clone(), (id, name.clone(), error));
        self.publish_failed();
    }

    fn publish_failed(&self) {
        let cfg = self.sup.cfg();
        let h = self
            .failed
            .values()
            .map(|(_, name, e)| {
                // `devices.<name>.variables` is read once, at start.
                let own = cfg
                    .user
                    .devices
                    .get(&**name)
                    .is_some_and(|d| d.structured.contains_key("variables"));
                let fix = if own {
                    format!("; a change to devices.{name}.variables needs a restart")
                } else {
                    String::new()
                };
                (
                    format!("device.{name}"),
                    Health {
                        state: HealthState::Degraded,
                        detail: format!("variables: {e}; the device joins nothing{fix}"),
                    },
                )
            })
            .collect();
        self.sup.health.send_replace(h);
    }

    /// The worker opened the device: name it, pick the profile, build the
    /// pipeline and hand the mapper what it needs.
    fn on_identified(&mut self, id: Identified) {
        let Some(run) = self.running.get_mut(&id.key) else {
            return;
        };
        let assigned = lock(&self.sup.manager).identified(&id.identity);
        if let Some(w) = &assigned.warning {
            tracing::warn!(key = %id.key.0, "{w}");
        }
        let name: Arc<str> = Arc::from(assigned.name.as_str());
        let cfg = self.sup.cfg();
        let cfg = &cfg;
        let entry = cfg.user.devices.get(&*name).cloned().unwrap_or_default();
        let at = self.sup.events.at();
        let db = cfg.db.get();
        let sel = select(
            &db,
            &HidMatcher::new(id.hid.clone()),
            entry.profile.as_deref(),
        );
        match &sel.error {
            // Once: not again on every retry of a device that keeps failing.
            Some(SelectionError::Tie { a, b }) if !self.failed.contains_key(&id.key) => {
                self.sup.events.emit(events::profile_tie(&name, &at, a, b));
            }
            Some(SelectionError::Tie { .. }) => {}
            Some(e) => tracing::warn!(device = %name, "profile selection: {e}"),
            None => {}
        }
        let profile_id = sel.profile.map(|p| p.id.clone());
        let how = sel.how;
        let chain = match &profile_id {
            Some(p) => db.chain(p).unwrap_or_default(),
            None => Vec::new(),
        };
        // The driver's own data of each layer (descriptor patches and
        // skipped reports, for `hid`) first: the driver applies it before
        // the next read. Sent even without a profile or with a pipeline
        // that fails below: it ends the connection's hold on the full read.
        let data = chain.iter().filter_map(|p| p.driver_data.clone()).collect();
        let _ = run.commands.try_send(worker::CommandMsg::DriverData(data));
        let eff = resolve_or_user_layer(cfg, &name, &chain, profile_id.as_deref());
        let settings = source_settings(&eff);
        let means: Option<Vec<String>> = match eff.get("status.online_discharging_means") {
            Some(r) if r.layer != Layer::Builtin => match &r.value {
                SettingValue::List(v) => Some(v.clone()),
                _ => None,
            },
            _ => None,
        };
        let profile_layers: Vec<VarLayer> =
            chain.iter().map(|p| VarLayer::from_profile(p)).collect();
        let user_layer = VarLayer::from_device(&entry);
        let mut layers = profile_layers.clone();
        layers.push(user_layer.clone());
        let pipeline = match Pipeline::load(&layers, Registry::builtin(), means.as_deref()) {
            Ok(p) => Arc::new(p),
            Err(e) => {
                self.pipeline_failed(&name, &at, id, e.to_string());
                return;
            }
        };
        let rep = explain_of(cfg, cfg, &name, profile_id.as_deref(), how, &chain, &eff);
        lock(&self.sup.explain).insert(name.to_string(), rep);
        self.sup
            .dumps
            .register(&name, run.dumps.clone(), profile_id.clone());
        // The worker takes the profile's command mappings before any
        // command, then the control socket and the outputs may send some.
        if let Some(p) = &profile_id
            && let Ok(m) = db.effective_commands(p)
        {
            let _ = run.commands.try_send(worker::CommandMsg::Mappings(m));
        }
        self.sup.commands.register(&name, run.commands.clone());

        // A change applies from the worker's next cycle.
        run.settings.send_replace(worker_settings_of(cfg, &eff));
        run.source.send_replace(settings);
        run.ident = Some(Ident {
            cfg: self.sup.cfg(),
            name: name.clone(),
            profile: profile_id.clone(),
            how,
        });
        *lock(&run.pipeline) = Some(pipeline.clone());
        let respawn = !self.joined.insert(name.clone());
        self.names.insert(id.key.clone(), name.clone());
        self.sup.events.emit(events::device_added(
            &name,
            &at,
            &id.key.0,
            profile_id.as_deref(),
        ));
        self.sup.names.send_modify(|n| {
            n.insert(name.to_string());
        });
        if let Some(tx) = run.mapping.take() {
            let _ = tx.send(Mapping {
                name,
                profile: profile_id.map(|p| ProfileId(Arc::from(p.as_str()))),
                pipeline,
                respawn,
            });
        }
        if self.failed.remove(&id.key).is_some() {
            self.publish_failed();
        }
    }
}
