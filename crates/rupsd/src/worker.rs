//! `DeviceWorker`: the generic lifecycle state machine,
//! run for one device over the `Driver` seam. It knows no protocol: the
//! driver decides when a read fails or a device is gone, the worker owns
//! the states, the timers and what it publishes.
//!
//! The manager's `Stop` intent (and a new instance of the same key)
//! sends a [`Stop`] reason; every await in `run` is raced against it. On
//! `Removed` or `NewInstance` the worker goes to `Lost` (event, ring
//! hook) and returns, so the caller can await the task and the old
//! handle is released before a new worker opens the key
//! ([`Handle::stop`]). Abort is only the fallback after a timeout.
//!
//! A failing `open` loops in `Connecting`, shown as `Recovering`, and
//! never resets: there is no handle to reset, and a claim that fails
//! is retried after `poll_interval`. Resets belong to `recover()`.

use std::fmt::Write as _;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rupsd_types::command::{CommandMapping, Sent};
use rupsd_types::device::{
    DeviceKey, DriverError, ErrorClass, LifecycleState, RawSnapshot, Recovery,
};
use rupsd_types::{BootTime, Connection, Driver, DumpStep};

use crate::commands::{CommandRefusal, CommandState, SelfTestCtx, gate, gate_with, listing};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};

/// How often a `NeedsIntervention` device is probed.
const PROBE_EVERY: Duration = Duration::from_secs(60);

/// How long [`Handle::stop`] waits for the task before it aborts it.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// Why a worker is asked to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// The device left the bus.
    Removed,
    /// A newer instance of the same key replaces this worker.
    NewInstance,
    /// The daemon exits.
    Shutdown,
}

/// One diagnostic dump asked of a worker (`Connection::diagnostic_dump`).
#[derive(Debug)]
pub struct DumpRequest {
    /// Counted from the request; past it the answer is a `Timeout`.
    pub budget: Duration,
    pub reply: oneshot::Sender<Result<String, DriverError>>,
}

/// The most device commands queued per worker; one more is `busy`.
pub const COMMAND_QUEUE: usize = 4;

/// What the daemon asks of a worker about device commands.
#[derive(Debug)]
pub enum CommandMsg {
    /// The matched profile's mappings, sent once the daemon has picked it.
    Mappings(Vec<CommandMapping>),
    /// The matched profile chain's data for the device's driver (each
    /// profile's `<driver>:` block, lowest first), sent before `Mappings`.
    DriverData(Vec<serde_json::Value>),
    /// Run one command, through the gate, between status reads.
    Run {
        name: String,
        /// What the daemon knows for the self-test rules; the worker puts
        /// in its own on-battery reading.
        self_test: SelfTestCtx,
        reply: oneshot::Sender<Result<(), CommandRefusal>>,
    },
    /// List the compiled-in commands with their state on this device.
    List {
        reply: oneshot::Sender<Result<Vec<(String, CommandState)>, CommandRefusal>>,
    },
}

/// A running worker: its stop signal and task.
pub struct Handle {
    stop: oneshot::Sender<Stop>,
    task: JoinHandle<()>,
}

impl Handle {
    pub fn new(stop: oneshot::Sender<Stop>, task: JoinHandle<()>) -> Self {
        Self { stop, task }
    }

    /// Ask the worker to stop and wait until its task is done, so the
    /// device handle is released. Aborts only after [`STOP_GRACE`].
    pub async fn stop(self, why: Stop) {
        let Self { stop, mut task } = self;
        // A finished worker has dropped its receiver: nothing to tell.
        let _ = stop.send(why);
        if timeout(STOP_GRACE, &mut task).await.is_err() {
            task.abort();
            let _ = task.await;
        }
    }
}

/// The settings the worker uses (`policy.stale_after`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerSettings {
    pub reopen_after_failures: u32,
    pub poll_interval: Duration,
    pub on_battery_interval: Duration,
    pub full_every: Duration,
    pub cycle_budget: Duration,
    pub stale_after: Duration,
}

impl Default for WorkerSettings {
    fn default() -> Self {
        Self {
            reopen_after_failures: 4,
            poll_interval: Duration::from_secs(5),
            on_battery_interval: Duration::from_secs(2),
            full_every: Duration::from_secs(60),
            cycle_budget: Duration::from_secs(2),
            stale_after: Duration::from_secs(30),
        }
    }
}

/// What the worker publishes on its `watch`. The canonical `DeviceView`
/// is built from this by the pipeline, not here.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkerView {
    pub state: LifecycleState,
    /// Every field read so far, newest value per field.
    pub snapshot: Option<RawSnapshot>,
    /// Time of the last good read, since the worker's epoch.
    pub last_ok: Option<BootTime>,
    /// The last driver error: class plus detail.
    pub error: Option<DriverError>,
}

/// One lifecycle transition.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkerEvent {
    pub key: DeviceKey,
    pub from: LifecycleState,
    pub to: LifecycleState,
    pub error: Option<DriverError>,
}

struct Out {
    key: DeviceKey,
    epoch: Instant,
    view: watch::Sender<WorkerView>,
    events: mpsc::UnboundedSender<WorkerEvent>,
    state: LifecycleState,
    snapshot: Option<RawSnapshot>,
    last_ok: Option<Instant>,
    error: Option<DriverError>,
}

impl Out {
    fn publish(&self) {
        self.view.send_replace(WorkerView {
            state: self.state.clone(),
            snapshot: self.snapshot.clone(),
            last_ok: self.last_ok.map(|t| BootTime(t.duration_since(self.epoch))),
            error: self.error.clone(),
        });
    }

    fn set(&mut self, to: LifecycleState, error: Option<DriverError>) {
        if to != self.state {
            let from = std::mem::replace(&mut self.state, to.clone());
            // A closed receiver only means nobody listens.
            let _ = self.events.send(WorkerEvent {
                key: self.key.clone(),
                from,
                to,
                error: error.clone(),
            });
        }
        self.error = error;
        self.publish();
    }

    /// A good read: merge it in and stamp `last_ok`.
    fn ok(&mut self, snap: RawSnapshot) {
        self.snapshot
            .get_or_insert_with(RawSnapshot::default)
            .fields
            .extend(snap.fields);
        self.last_ok = Some(Instant::now());
        self.error = None;
    }

    fn on_battery<F: Fn(&RawSnapshot) -> bool>(&self, f: &F) -> bool {
        self.snapshot.as_ref().is_some_and(f)
    }
}

/// Race `f` against the stop signal; the signal wins ties. A dropped
/// sender counts as `Shutdown`.
async fn race<T>(
    stop: &mut oneshot::Receiver<Stop>,
    f: impl Future<Output = T>,
) -> Result<T, Stop> {
    tokio::select! {
        biased;
        why = stop => Err(why.unwrap_or(Stop::Shutdown)),
        v = f => Ok(v),
    }
}

/// The request channel of dumps, plus whether its sender is still there.
struct Dumps {
    rx: mpsc::Receiver<DumpRequest>,
    open: bool,
    cmds: mpsc::Receiver<CommandMsg>,
    cmds_open: bool,
    /// Mappings that arrived before the connection could take them.
    mappings: Option<Vec<CommandMapping>>,
    /// Driver data that arrived before the connection could take it.
    driver_data: Option<Vec<serde_json::Value>>,
}

/// The answer to a dump asked of a worker that cannot read the device.
fn refusal(state: &str) -> DriverError {
    DriverError {
        class: ErrorClass::Busy,
        detail: format!("the device is {state}, not readable"),
    }
}

/// What woke the wait between two status reads.
enum Wake {
    Dump(DumpRequest),
    Command(CommandMsg),
    /// The matched profile's data arrived: hand it over now.
    Profile,
}

impl Dumps {
    /// Wait for `f`, answering every dump and command asked meanwhile
    /// with an error: this worker is not in a state that reads the device.
    async fn refusing<T>(&mut self, state: &str, f: impl Future<Output = T>) -> T {
        let mut f = std::pin::pin!(f);
        loop {
            tokio::select! {
                v = &mut f => return v,
                r = self.rx.recv(), if self.open => match r {
                    Some(req) => {
                        let _ = req.reply.send(Err(refusal(state)));
                    }
                    None => self.open = false,
                },
                c = self.cmds.recv(), if self.cmds_open => match c {
                    Some(m) => self.refuse_command(m),
                    None => self.cmds_open = false,
                },
            }
        }
    }

    /// The next request, or `None` once `wake` is reached.
    async fn next_until(&mut self, wake: Instant) -> Option<Wake> {
        loop {
            tokio::select! {
                () = tokio::time::sleep_until(wake) => return None,
                r = self.rx.recv(), if self.open => match r {
                    Some(req) => return Some(Wake::Dump(req)),
                    None => self.open = false,
                },
                c = self.cmds.recv(), if self.cmds_open => match c {
                    Some(m) => {
                        return Some(match self.keep_mappings(m) {
                            Some(m) => Wake::Command(m),
                            None => Wake::Profile,
                        });
                    }
                    None => self.cmds_open = false,
                },
            }
        }
    }

    /// Answer the dumps and commands already queued with an error.
    fn refuse_queued(&mut self, state: &str) {
        while let Ok(req) = self.rx.try_recv() {
            let _ = req.reply.send(Err(refusal(state)));
        }
        while let Ok(m) = self.cmds.try_recv() {
            self.refuse_command(m);
        }
    }

    /// Mappings and driver data are kept for the connection; a run or a
    /// listing goes on.
    fn keep_mappings(&mut self, m: CommandMsg) -> Option<CommandMsg> {
        match m {
            CommandMsg::Mappings(v) => {
                self.mappings = Some(v);
                None
            }
            CommandMsg::DriverData(v) => {
                self.driver_data = Some(v);
                None
            }
            other => Some(other),
        }
    }

    /// The device cannot be read: a command is refused with a reason the
    /// gate gives, `unknown_command` first, then `device_offline`.
    fn refuse_command(&mut self, m: CommandMsg) {
        match self.keep_mappings(m) {
            None => {}
            Some(CommandMsg::Run { name, reply, .. }) => {
                let why = gate(&name, false, false, &[]).err();
                let _ = reply.send(Err(why.unwrap_or(CommandRefusal::DeviceOffline)));
            }
            Some(CommandMsg::List { reply, .. }) => {
                let _ = reply.send(Err(CommandRefusal::DeviceOffline));
            }
            Some(CommandMsg::Mappings(_) | CommandMsg::DriverData(_)) => {}
        }
    }

    /// Hand the connection what the daemon sent of the matched profile:
    /// its driver data first, then the command mappings, so a command's
    /// range check sees the patched descriptor. `true` when the driver
    /// says its reads change: the next read is a full one.
    fn give_profile<C: Connection>(&mut self, conn: &mut C) -> bool {
        let changed = self
            .driver_data
            .take()
            .is_some_and(|d| conn.set_driver_data(&d));
        if let Some(m) = self.mappings.take() {
            conn.set_commands(m);
        }
        changed
    }

    /// The next queued command, without waiting.
    fn try_command(&mut self) -> Option<CommandMsg> {
        while let Ok(m) = self.cmds.try_recv() {
            if let Some(m) = self.keep_mappings(m) {
                return Some(m);
            }
        }
        None
    }
}

/// A dump being served: the caller's reply and its deadline.
struct Pending {
    reply: oneshot::Sender<Result<String, DriverError>>,
    deadline: Instant,
}

impl Pending {
    fn of(req: DumpRequest) -> Self {
        Self {
            reply: req.reply,
            deadline: Instant::now() + req.budget,
        }
    }
}

#[allow(clippy::too_many_arguments)]
/// Run the state machine for `key` until `stop` fires. `epoch` is the
/// instant the worker started, the one every stamp counts from;
/// `on_battery` tells the worker from the last snapshot whether to poll
/// at `on_battery_interval`; `quick` gives the driver paths the policy
/// needs on every poll, once the pipeline is known.
pub async fn run<D, F, Q>(
    driver: Arc<D>,
    key: DeviceKey,
    epoch: Instant,
    mut settings: watch::Receiver<WorkerSettings>,
    on_battery: F,
    quick: Q,
    view: watch::Sender<WorkerView>,
    events: mpsc::UnboundedSender<WorkerEvent>,
    ring_dir: Option<PathBuf>,
    mut stop: oneshot::Receiver<Stop>,
    dumps: mpsc::Receiver<DumpRequest>,
    commands: mpsc::Receiver<CommandMsg>,
) where
    D: Driver,
    F: Fn(&RawSnapshot) -> bool + Send,
    Q: Fn() -> Option<rupsd_types::QuickPaths> + Send,
{
    let mut dumps = Dumps {
        rx: dumps,
        open: true,
        cmds: commands,
        cmds_open: true,
        mappings: None,
        driver_data: None,
    };
    let mut pending: Option<Pending> = None;
    // The channel starts with the pre-match values; the daemon sends the matched ones.
    let mut o = Out {
        key: key.clone(),
        epoch,
        view,
        events,
        state: LifecycleState::Connecting,
        snapshot: None,
        last_ok: None,
        error: None,
    };
    o.publish();

    // Before a connection exists there is no ring to dump.
    macro_rules! w0 {
        ($f:expr) => {
            match race(&mut stop, $f).await {
                Ok(v) => v,
                Err(why) => return stopped(&mut o, why, None, ring_dir.as_deref()).await,
            }
        };
    }

    // Connecting: the driver's deadline bounds open; failures retry.
    let mut conn = loop {
        match w0!(dumps.refusing(o.state.as_str(), driver.open(&key))) {
            Ok(mut c) => {
                c.set_epoch_age(epoch.elapsed());
                break c;
            }
            Err(e) if e.class == ErrorClass::Gone => {
                return lost(&mut o, Some(e), None, ring_dir.as_deref(), stop, &mut dumps).await;
            }
            Err(e) => {
                o.set(LifecycleState::Recovering { cause: e.class }, Some(e));
                let wait = settings.borrow_and_update().poll_interval;
                w0!(dumps.refusing(o.state.as_str(), sleep(wait)));
            }
        }
    };
    // Every await goes through `w!`: a stop returns from `run` and dumps
    // the connection's ring.
    macro_rules! w {
        ($f:expr) => {
            match race(&mut stop, $f).await {
                Ok(v) => v,
                Err(why) => {
                    return stopped(&mut o, why, conn.ring_dump(), ring_dir.as_deref()).await;
                }
            }
        };
    }
    let budget = settings.borrow().cycle_budget;
    match w!(conn.read_status(budget)) {
        Ok(snap) => {
            o.ok(snap);
            o.set(LifecycleState::Online, None);
        }
        Err(e) => o.set(LifecycleState::Recovering { cause: e.class }, Some(e)),
    }

    let mut failures = 0u32;
    let mut seen_state = o.state.clone();
    // Online entry is followed at once by a full read.
    let mut last_full: Option<Instant> = None;
    loop {
        // A change applies from this cycle on.
        let mut s = *settings.borrow_and_update();
        // A walk started in another state never continues in this one.
        if o.state != seen_state {
            seen_state = o.state.clone();
            conn.diagnostic_abort();
        }
        if !matches!(o.state, LifecycleState::Online | LifecycleState::Degraded) {
            let why = refusal(o.state.as_str());
            if let Some(p) = pending.take() {
                let _ = p.reply.send(Err(why));
            }
            dumps.refuse_queued(o.state.as_str());
        }
        match o.state.clone() {
            LifecycleState::Online | LifecycleState::Degraded => {
                let wait = match last_full {
                    None => Duration::ZERO,
                    Some(_) if o.on_battery(&on_battery) => s.on_battery_interval,
                    Some(_) => s.poll_interval,
                };
                // The wait also serves a dump, one step at a time. A step
                // starts only when its worst case ends before the next
                // status read, and a started step is never cut off, so
                // the read is not late and no transfer is aborted in
                // flight. When a step could never fit (its worst case is
                // above the interval) one runs per gap, right after a
                // status read.
                let wake = Instant::now() + wait;
                let mut stepped = false;
                loop {
                    // Patched reads start with a full one, at once.
                    // Draining the queue may take profile data sent during
                    // the last read: it goes to the connection before the
                    // command, and patched reads start with a full one.
                    let cmd = dumps.try_command();
                    if dumps.give_profile(&mut conn) {
                        last_full = None;
                        if cmd.is_none() {
                            break;
                        }
                    }
                    // A device command goes between two reads, one at a
                    // time; the status read follows at once.
                    if let Some(m) = cmd {
                        if w!(serve_command(
                            &mut conn,
                            m,
                            o.on_battery(&on_battery),
                            command_budget(&s, o.last_ok, o.on_battery(&on_battery))
                        )) {
                            break;
                        }
                        continue;
                    }
                    if pending.is_none()
                        && let Ok(req) = dumps.rx.try_recv()
                    {
                        pending = Some(Pending::of(req));
                    }
                    let Some(p) = pending.take() else {
                        match w!(dumps.next_until(wake)) {
                            Some(Wake::Dump(req)) => {
                                pending = Some(Pending::of(req));
                                continue;
                            }
                            Some(Wake::Profile) => continue,
                            Some(Wake::Command(m)) => {
                                if dumps.give_profile(&mut conn) {
                                    last_full = None;
                                }
                                if w!(serve_command(
                                    &mut conn,
                                    m,
                                    o.on_battery(&on_battery),
                                    command_budget(&s, o.last_ok, o.on_battery(&on_battery))
                                )) {
                                    break;
                                }
                                continue;
                            }
                            None => break,
                        }
                    };
                    // Nobody waits for it any more.
                    if p.reply.is_closed() {
                        conn.diagnostic_abort();
                        continue;
                    }
                    // Status freshness matters most on battery.
                    if o.on_battery(&on_battery) {
                        let _ = p.reply.send(Err(DriverError {
                            class: ErrorClass::Busy,
                            detail: "the device is on battery; a dump waits for mains so status \
                                     reads stay fresh"
                                .into(),
                        }));
                        conn.diagnostic_abort();
                        continue;
                    }
                    let now = Instant::now();
                    if now >= p.deadline {
                        let _ = p.reply.send(Err(DriverError {
                            class: ErrorClass::Timeout,
                            detail: "the dump did not finish in time".into(),
                        }));
                        conn.diagnostic_abort();
                        continue;
                    }
                    let left = wake.saturating_duration_since(now);
                    let cost = conn.diagnostic_step_cost();
                    // An oversize step can delay the next status read by
                    // up to its cost: only while interval + cost stays
                    // under two thirds of `stale_after`.
                    if cost >= wait
                        && wait.saturating_add(cost) >= s.stale_after.saturating_mul(2) / 3
                    {
                        let _ = p.reply.send(Err(DriverError {
                            class: ErrorClass::Config,
                            detail: format!(
                                "one dump step can take {cost:?}, too long beside a status read \
                                 every {wait:?}; lower the device's timeout or retries, or raise \
                                 policy.stale_after (now {:?})",
                                s.stale_after
                            ),
                        }));
                        conn.diagnostic_abort();
                        continue;
                    }
                    let fits = left > cost || (!stepped && cost >= wait && !left.is_zero());
                    if !fits {
                        pending = Some(p);
                        break;
                    }
                    stepped = true;
                    match w!(conn.diagnostic_step(p.deadline.duration_since(now))) {
                        Ok(DumpStep::Done(t)) => {
                            let _ = p.reply.send(Ok(t));
                        }
                        Ok(DumpStep::More) => pending = Some(p),
                        Err(e) => {
                            let _ = p.reply.send(Err(e));
                            conn.diagnostic_abort();
                        }
                    }
                }
                if let Some(paths) = quick() {
                    conn.set_quick_paths(&paths);
                }
                let full = last_full.is_none_or(|t| t.elapsed() >= s.full_every);
                if full {
                    last_full = Some(Instant::now());
                    // A full read over budget is skipped, never queued;
                    // the next status read finds a dead device.
                    match w!(conn.read_all(s.cycle_budget)) {
                        Ok(snap) => o.ok(snap),
                        Err(e) => o.error = Some(e),
                    }
                    o.publish();
                    continue;
                }
                match w!(conn.read_status(s.cycle_budget)) {
                    Ok(snap) => {
                        o.ok(snap);
                        failures = 0;
                        o.set(LifecycleState::Online, None);
                    }
                    Err(e) => {
                        failures = failures.saturating_add(1);
                        let stale = o.last_ok.is_none_or(|t| t.elapsed() >= s.stale_after);
                        let to = if failures >= s.reopen_after_failures || stale {
                            LifecycleState::Recovering { cause: e.class }
                        } else {
                            LifecycleState::Degraded
                        };
                        o.set(to, Some(e));
                    }
                }
            }
            LifecycleState::Recovering { .. } => {
                let budget = settings.borrow().cycle_budget;
                match w!(dumps.refusing(o.state.as_str(), conn.recover())) {
                    Recovery::Reopened => match w!(conn.read_status(budget)) {
                        Ok(snap) => {
                            o.ok(snap);
                            failures = 0;
                            last_full = None;
                            o.set(LifecycleState::Online, None);
                        }
                        Err(e) => {
                            o.set(LifecycleState::Recovering { cause: e.class }, Some(e));
                            s = *settings.borrow_and_update();
                            w!(dumps.refusing(o.state.as_str(), sleep(s.poll_interval)));
                        }
                    },
                    Recovery::Gone => {
                        return lost(
                            &mut o,
                            None,
                            conn.ring_dump(),
                            ring_dir.as_deref(),
                            stop,
                            &mut dumps,
                        )
                        .await;
                    }
                    Recovery::NeedsIntervention { hint } => {
                        let err = o.error.clone();
                        o.set(LifecycleState::NeedsIntervention { hint }, err);
                    }
                }
            }
            // Slow probe read: no recover, no reset.
            LifecycleState::NeedsIntervention { .. } => {
                w!(dumps.refusing(o.state.as_str(), sleep(PROBE_EVERY)));
                let budget = settings.borrow().cycle_budget;
                match w!(dumps.refusing(o.state.as_str(), conn.read_status(budget))) {
                    Ok(snap) => {
                        o.ok(snap);
                        failures = 0;
                        last_full = None;
                        o.set(LifecycleState::Online, None);
                    }
                    Err(e) if e.class == ErrorClass::Gone => {
                        return lost(
                            &mut o,
                            Some(e),
                            conn.ring_dump(),
                            ring_dir.as_deref(),
                            stop,
                            &mut dumps,
                        )
                        .await;
                    }
                    Err(e) => {
                        o.error = Some(e);
                        o.publish();
                    }
                }
            }
            // Not reachable from here: Lost returns, Connecting is left above.
            LifecycleState::Connecting | LifecycleState::Absent | LifecycleState::Lost => return,
        }
    }
}

/// What a command write may spend: inside two thirds of `stale_after`
/// counted from the last good read, as the dump path does, so a write
/// never makes a device look silent.
///
/// On battery a fast value must also stay fresh: the load check proves
/// it ages at most `fast_value_worst` when every poll takes at most a
/// cycle, and a write stretches one poll by its whole length, so it gets
/// at most the slack `stale_after` leaves over that.
fn command_budget(s: &WorkerSettings, last_ok: Option<Instant>, on_battery: bool) -> Duration {
    let cap = s.stale_after.saturating_mul(2) / 3;
    let budget = cap.saturating_sub(last_ok.map_or(Duration::ZERO, |t| t.elapsed()));
    if on_battery {
        let worst = rupsd_model::settings::fast_value_worst(s.on_battery_interval, s.cycle_budget);
        budget.min(s.stale_after.saturating_sub(worst))
    } else {
        budget
    }
}

/// Serve one command message on an online connection. `true` when a
/// write went out, so the caller reads the device at once.
async fn serve_command<C: Connection>(
    conn: &mut C,
    m: CommandMsg,
    on_battery: bool,
    budget: Duration,
) -> bool {
    match m {
        // Kept by `Dumps::keep_mappings`, handed over by `give_profile`.
        CommandMsg::Mappings(_) | CommandMsg::DriverData(_) => false,
        CommandMsg::List { reply } => {
            let _ = reply.send(Ok(listing(&conn.offered_commands())));
            false
        }
        CommandMsg::Run {
            name,
            self_test,
            reply,
        } => {
            let ctx = SelfTestCtx {
                on_battery,
                ..self_test
            };
            if let Err(why) = gate_with(&name, true, &ctx, &conn.offered_commands()) {
                let _ = reply.send(Err(why));
                return false;
            }
            // Nobody waits for it any more: the write is not sent.
            if reply.is_closed() {
                return false;
            }
            if budget.is_zero() {
                let detail = if on_battery {
                    "no time on battery under this config: a write would let a fast value age \
                     past policy.stale_after (poll.on_battery_interval and poll.cycle_budget \
                     leave no slack)"
                } else {
                    "no time left before the next status read"
                };
                let _ = reply.send(Err(CommandRefusal::NotSent {
                    class: ErrorClass::Timeout,
                    detail: detail.into(),
                }));
                return false;
            }
            let r = conn
                .write_command(&name, budget)
                .await
                .map_err(|f| match f.sent {
                    Sent::No => CommandRefusal::NotSent {
                        class: f.error.class,
                        detail: f.error.detail,
                    },
                    Sent::Maybe => CommandRefusal::OutcomeUnknown {
                        class: f.error.class,
                        detail: f.error.detail,
                    },
                });
            let _ = reply.send(r);
            true
        }
    }
}

/// Lost: the device left. The view stays (a Lost device is still a
/// policy source). Parks until the manager's stop, so the task can be
/// awaited and replaced by the next `Start`.
async fn lost(
    o: &mut Out,
    error: Option<DriverError>,
    ring: Option<String>,
    ring_dir: Option<&Path>,
    stop: oneshot::Receiver<Stop>,
    dumps: &mut Dumps,
) {
    dump_ring(&o.key, ring, ring_dir).await;
    o.set(LifecycleState::Lost, error);
    let _ = dumps.refusing("lost", stop).await;
}

/// A stop arrived mid-flight: the device is gone (`Removed`,
/// `NewInstance`) and goes to `Lost`; `Shutdown` leaves the state as is.
async fn stopped(o: &mut Out, why: Stop, ring: Option<String>, ring_dir: Option<&Path>) {
    if why != Stop::Shutdown {
        dump_ring(&o.key, ring, ring_dir).await;
        let error = o.error.clone();
        o.set(LifecycleState::Lost, error);
    }
}

/// Log the ring (one record per entry) and write it to
/// `<dir>/ring-<key>-<utc>.txt`. A write error is
/// logged and never stops the worker.
async fn dump_ring(key: &DeviceKey, ring: Option<String>, dir: Option<&Path>) {
    let Some(text) = ring.filter(|t| !t.is_empty()) else {
        return;
    };
    for line in text.lines() {
        tracing::warn!(device = %key.0, "ring {line}");
    }
    let Some(dir) = dir else { return };
    let (dir, key2) = (dir.to_owned(), key.clone());
    let at = SystemTime::now();
    let res = tokio::task::spawn_blocking(move || write_ring(&dir, &key2, &text, at)).await;
    match res {
        Ok(Ok(path)) => {
            tracing::info!(device = %key.0, path = %path.display(), "ring file written")
        }
        Ok(Err(e)) => tracing::error!(device = %key.0, "cannot write the ring file: {e}"),
        Err(e) => tracing::error!(device = %key.0, "ring file task failed: {e}"),
    }
}

/// Write `text` to a unique temp file, then link it to its final name,
/// so a reader never sees half a file and nothing is overwritten (a
/// name taken within the same millisecond gets `-1`, `-2`, ...).
fn write_ring(dir: &Path, key: &DeviceKey, text: &str, at: SystemTime) -> std::io::Result<PathBuf> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    std::fs::create_dir_all(dir)?;
    let name = ring_file_name(key, at);
    let tmp = dir.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&tmp, text)?;
    let stem = name.strip_suffix(".txt").unwrap_or(&name);
    let mut n = 0u32;
    let res = loop {
        let target = if n == 0 {
            dir.join(&name)
        } else {
            dir.join(format!("{stem}-{n}.txt"))
        };
        match std::fs::hard_link(&tmp, &target) {
            Ok(()) => break Ok(target),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 1000 => n += 1,
            Err(e) => break Err(e),
        }
    };
    let _ = std::fs::remove_file(&tmp);
    res
}

/// `ring-<key>-<yyyymmddThhmmss.mmmZ>.txt`; the key keeps `[A-Za-z0-9.-]`
/// and maps the rest (`/`, `:`, `@`, ...) to `_`.
fn ring_file_name(key: &DeviceKey, at: SystemTime) -> String {
    let safe: String = key
        .0
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let since = at.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = since.as_secs();
    let (days, rem) = (secs / 86_400, secs % 86_400);
    let (y, m, d) = civil(days);
    let mut n = format!("ring-{safe}-");
    let _ = write!(
        n,
        "{y:04}{m:02}{d:02}T{:02}{:02}{:02}.{:03}Z.txt",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        since.subsec_millis()
    );
    n
}

/// Days since 1970-01-01 to (year, month, day), proleptic Gregorian.
fn civil(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + u64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests;
