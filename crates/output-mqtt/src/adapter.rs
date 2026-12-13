//! The MQTT adapter task: drives the pure [`Plan`]
//! from the device views, the policy state and the events, against a
//! [`Transport`]. It never returns an error, never exits the process and
//! never awaits a full client queue; it ends only on cancellation.
use crate::discovery::{self, HA_STATUS_TOPIC};
use crate::publisher::{Plan, Publish};
use rupsd_types::{BootTime, DeviceView, Event, Health, HealthState, OutputInput, PolicyState};
use std::collections::BTreeSet;
use std::future::Future;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;

/// What came off the wire that the adapter cares about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wire {
    ConnAck,
    Message {
        topic: String,
        payload: Vec<u8>,
        retained: bool,
    },
    Other,
}

/// A request the client could not take right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    Full,
    Closed,
}

/// The receiving half of a broker connection. `poll` runs in its own task
/// (see [`MqttAdapter::run`]) so a slow connect is never cancelled by other
/// inputs; it need not be cancel-safe.
pub trait Link: Send + 'static {
    /// Next wire event; an error means the connection is down (the next call
    /// reconnects).
    fn poll(&mut self) -> impl Future<Output = Result<Wire, String>> + Send;
}

/// The sending half: a non-blocking request queue.
pub trait Outbox: Send + 'static {
    fn publish(&mut self, m: &Publish) -> Result<(), SendError>;
    fn subscribe(&mut self, filter: &str) -> Result<(), SendError>;
    fn unsubscribe(&mut self, filter: &str) -> Result<(), SendError>;
}

/// Boot-relative time on tokio time (so tests can pause it) and its
/// wall-clock rendering: the epoch seconds at construction plus the elapsed
/// time. Every adapter sleep is on the same clock.
#[derive(Debug)]
pub struct TokioClock {
    start: tokio::time::Instant,
    epoch_secs: u64,
}

impl TokioClock {
    pub fn new(epoch_secs: u64) -> TokioClock {
        TokioClock {
            start: tokio::time::Instant::now(),
            epoch_secs,
        }
    }

    /// Starts now, wall time from the system clock.
    pub fn system() -> TokioClock {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        TokioClock::new(secs)
    }

    pub fn now(&self) -> BootTime {
        BootTime(self.start.elapsed())
    }

    /// Unix seconds at `at`.
    pub fn wall_secs(&self, at: BootTime) -> u64 {
        self.epoch_secs + at.0.as_secs()
    }

    pub fn wall(&self, at: BootTime) -> String {
        rfc3339(self.epoch_secs + at.0.as_secs())
    }
}

/// UTC `YYYY-MM-DDTHH:MM:SSZ` of `secs` since the epoch.
pub fn rfc3339(secs: u64) -> String {
    let (days, rem) = (secs / 86_400, secs % 86_400);
    let z = i64::try_from(days).unwrap_or(0) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Capped exponential reconnect delay.
#[derive(Debug, Clone)]
pub struct Backoff {
    min: Duration,
    max: Duration,
    next: Duration,
}

impl Backoff {
    pub fn new(min: Duration, max: Duration) -> Backoff {
        Backoff {
            min,
            max,
            next: min,
        }
    }

    /// The delay to wait now; the following one doubles up to the cap.
    pub fn next_delay(&mut self) -> Duration {
        let d = self.next.min(self.max);
        self.next = d.saturating_mul(2).min(self.max);
        d
    }

    pub fn reset(&mut self) {
        self.next = self.min;
    }
}

/// Timing knobs; production uses [`AdapterConfig::default`].
#[derive(Debug, Clone)]
pub struct AdapterConfig {
    pub backoff_min: Duration,
    pub backoff_max: Duration,
    /// How soon to retry what a full queue refused.
    pub retry: Duration,
    /// Fixed delay before answering an HA birth; `None` draws a random one.
    pub birth_delay: Option<Duration>,
}

impl Default for AdapterConfig {
    fn default() -> AdapterConfig {
        AdapterConfig {
            backoff_min: Duration::from_secs(1),
            backoff_max: Duration::from_secs(30),
            retry: Duration::from_millis(500),
            birth_delay: None,
        }
    }
}

/// Everything the adapter listens to.
#[derive(Debug)]
pub struct AdapterInputs {
    pub views: watch::Receiver<Vec<DeviceView>>,
    pub policy: watch::Receiver<PolicyState>,
    pub events: broadcast::Receiver<Event>,
    /// Configured names plus those persisted in `names.json`: never cleared.
    pub known_names: watch::Receiver<BTreeSet<String>>,
}

/// Event loop of a real broker connection.
pub struct RumqttLink(rumqttc::EventLoop);

impl std::fmt::Debug for RumqttLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RumqttLink").finish_non_exhaustive()
    }
}

/// Request queue of a real broker connection.
#[derive(Debug)]
pub struct RumqttOutbox(crate::client::Client);

/// Not connected until the link is first polled.
pub fn rumqtt_transport(
    cfg: &crate::client::ClientConfig,
    plan: &Plan,
) -> (RumqttLink, RumqttOutbox) {
    let (client, events) = crate::client::new(cfg, &plan.last_will());
    (RumqttLink(events), RumqttOutbox(client))
}

fn send_err(e: &rumqttc::ClientError) -> SendError {
    match e {
        rumqttc::ClientError::TryRequest(_) => SendError::Full,
        rumqttc::ClientError::Request(_) => SendError::Closed,
    }
}

impl Link for RumqttLink {
    async fn poll(&mut self) -> Result<Wire, String> {
        use rumqttc::{Event as E, Packet};
        match self.0.poll().await {
            Ok(E::Incoming(Packet::ConnAck(_))) => Ok(Wire::ConnAck),
            Ok(E::Incoming(Packet::Publish(p))) => Ok(Wire::Message {
                topic: p.topic,
                payload: p.payload.to_vec(),
                retained: p.retain,
            }),
            Ok(_) => Ok(Wire::Other),
            Err(e) => Err(e.to_string()),
        }
    }
}

impl Outbox for RumqttOutbox {
    fn publish(&mut self, m: &Publish) -> Result<(), SendError> {
        self.0.try_publish(m).map_err(|e| send_err(&e))
    }

    fn subscribe(&mut self, filter: &str) -> Result<(), SendError> {
        self.0.try_subscribe(filter).map_err(|e| send_err(&e))
    }

    fn unsubscribe(&mut self, filter: &str) -> Result<(), SendError> {
        self.0.try_unsubscribe(filter).map_err(|e| send_err(&e))
    }
}

/// Aborts its task when dropped, so cancelling or aborting the adapter also
/// drops the connection (the broker then publishes the last will).
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Poll the link forever and forward what it yields over a bounded channel.
/// The reconnect backoff lives here: after an error this task sleeps before
/// polling (which reconnects) again, and a ConnAck resets it.
fn spawn_poll<L: Link>(
    mut link: L,
    mut backoff: Backoff,
) -> (mpsc::Receiver<Result<Wire, String>>, AbortOnDrop) {
    let (tx, rx) = mpsc::channel(64);
    let h = tokio::spawn(async move {
        loop {
            let r = link.poll().await;
            let delay = match &r {
                Err(_) => Some(backoff.next_delay()),
                Ok(Wire::ConnAck) => {
                    backoff.reset();
                    None
                }
                Ok(_) => None,
            };
            if tx.send(r).await.is_err() {
                return;
            }
            if let Some(d) = delay {
                tokio::time::sleep(d).await;
            }
        }
    });
    (rx, AbortOnDrop(h))
}

#[derive(Debug)]
enum Ctl {
    Sub(String),
    Unsub(String),
}

/// The adapter: a [`Plan`] and the timing config.
#[derive(Debug)]
pub struct MqttAdapter {
    plan: Plan,
    cfg: AdapterConfig,
    commands: Option<crate::commands::CommandIo>,
}

fn sample() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish()
}

/// Sleep until `at`, or forever without a deadline.
async fn sleep_until(now: BootTime, at: Option<BootTime>) {
    match at {
        Some(at) => tokio::time::sleep(at.0.saturating_sub(now.0)).await,
        None => std::future::pending().await,
    }
}

/// A watch receiver that may be gone: pending forever once it is.
async fn changed<T>(rx: &mut Option<watch::Receiver<T>>) -> bool {
    match rx {
        Some(r) => r.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

#[cfg(test)]
thread_local! {
    /// Wake-driven ticks on this thread, to catch a spinning loop.
    static TICKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// An answer to a command that went to the daemon.
struct Done {
    device: String,
    id: String,
    command: String,
    /// `None` is success, else the reason code.
    reason: Option<&'static str>,
}

/// Command handling of a running adapter (absent when the opt-in list is
/// empty).
struct Cmds {
    gate: crate::commands::CommandGate,
    port: std::sync::Arc<dyn rupsd_types::request::RequestPort>,
    label: String,
    done: mpsc::Sender<Done>,
    wall: std::sync::Arc<dyn Fn() -> i64 + Send + Sync>,
    /// Monotonic second of the last "unknown device" log line, and how
    /// many such messages were dropped since.
    unknown_logged: Option<u64>,
    unknown_dropped: u64,
}

struct Run<O> {
    cmds: Option<Cmds>,
    plan: Plan,
    cfg: AdapterConfig,
    outbox: O,
    clock: TokioClock,
    health: watch::Sender<Health>,
    connected: bool,
    last_error: String,
    pending: Vec<Ctl>,
    /// Something was refused by a full queue (or is still owed): retry at
    /// this time. Cleared only once everything refused has been sent.
    retry_at: Option<BootTime>,
    dropped: u64,
}

impl<O: Outbox> Run<O> {
    fn set_health(&self, state: HealthState, detail: String) {
        self.health.send_if_modified(|h| {
            if h.state == state && h.detail == detail {
                return false;
            }
            *h = Health { state, detail };
            true
        });
    }

    fn report(&self) {
        if !self.connected {
            self.set_health(HealthState::Down, self.last_error.clone());
        } else if self.retry_at.is_some() {
            self.set_health(
                HealthState::Degraded,
                format!("send queue full, {} events dropped", self.dropped),
            );
        } else {
            self.set_health(HealthState::Ok, String::new());
        }
    }

    /// Send what the plan produced. A full queue never waits: retained state
    /// goes back to the plan as unsent, events are dropped and counted.
    ///
    /// Subscriptions go first: the broker handles a client's packets in
    /// order, so the cleanup subscription after a connect must precede our
    /// own retained policy, or the broker hands back this run's policy and
    /// not the previous run's. An unsubscribe going out before the
    /// clears of the same tick only spares us their echo.
    fn dispatch(&mut self, out: Vec<Publish>, retry_tick: bool) {
        let mut refused = false;
        let mut sent = false;
        if let Some(f) = self.plan.take_subscription() {
            self.pending.push(Ctl::Sub(f));
        }
        if let Some(f) = self.plan.take_unsubscription() {
            self.pending.push(Ctl::Unsub(f));
        }
        while self.connected
            && let Some(c) = self.pending.first()
        {
            let r = match c {
                Ctl::Sub(f) => self.outbox.subscribe(f),
                Ctl::Unsub(f) => self.outbox.unsubscribe(f),
            };
            if r.is_err() {
                refused = true;
                break;
            }
            self.pending.remove(0);
        }
        for m in out {
            if self.outbox.publish(&m).is_ok() {
                sent = true;
            } else {
                refused = true;
                if !self.plan.on_dropped(&m) {
                    self.dropped += 1;
                }
            }
        }
        // Owed only while connected: a reconnect republishes everything.
        let owed =
            self.connected && (refused || self.plan.has_backlog() || !self.pending.is_empty());
        if owed {
            // Every retry tick pushes the next retry out, never leaves it past.
            if refused || retry_tick || self.retry_at.is_none() {
                self.retry_at = Some(BootTime(self.clock.now().0.saturating_add(self.cfg.retry)));
            }
        } else if sent || retry_tick || !self.connected {
            // An empty dispatch proves nothing about the queue.
            self.retry_at = None;
        }
        self.report();
    }

    fn feed(&mut self, input: OutputInput) {
        let now = self.clock.now();
        let ts = self.clock.wall(now);
        let out = self.plan.input(now, input, &ts, &|b| self.clock.wall(b));
        self.dispatch(out, false);
    }

    fn tick(&mut self) {
        #[cfg(test)]
        TICKS.with(|t| t.set(t.get() + 1));
        let now = self.clock.now();
        let ts = self.clock.wall(now);
        let retry_tick = self.retry_at.is_some_and(|r| now >= r);
        let out = self.plan.tick(now, &ts, &|b| self.clock.wall(b));
        self.dispatch(out, retry_tick);
    }

    /// The earlier of the plan's work and the retry of refused messages.
    fn wake(&self) -> Option<BootTime> {
        match (self.plan.next_wake(), self.retry_at) {
            (Some(p), Some(r)) => Some(p.min(r)),
            (p, r) => p.or(r),
        }
    }

    fn on_conn_ack(&mut self) {
        let now = self.clock.now();
        let ts = self.clock.wall(now);
        self.connected = true;
        self.last_error.clear();
        self.pending.clear();
        self.pending.push(Ctl::Sub(HA_STATUS_TOPIC.to_owned()));
        if self.cmds.is_some() {
            let t = self.plan.topics();
            let (c, p) = (t.cmd_filter(), t.press_filter());
            self.pending.push(Ctl::Sub(c));
            self.pending.push(Ctl::Sub(p));
        }
        let out = self.plan.on_connect(now, &ts, &|b| self.clock.wall(b));
        self.dispatch(out, false);
    }

    fn on_message(&mut self, topic: &str, payload: &[u8], retained: bool) {
        let now = self.clock.now();
        if discovery::is_birth(topic, payload) {
            let delay = self
                .cfg
                .birth_delay
                .unwrap_or_else(|| discovery::birth_delay(sample()));
            self.plan.on_ha_birth(now, delay);
        } else {
            self.plan.on_incoming(now, topic, payload, retained);
            self.on_command(now, topic, payload, retained);
        }
    }

    /// A message on a command topic: admit it, hand it to the daemon
    /// through the seam, and answer on `result`. Never waits for the
    /// daemon: the reply is awaited in its own task.
    fn on_command(&mut self, now: BootTime, topic: &str, payload: &[u8], retained: bool) {
        use crate::commands::{REPLY_BOUND, Source, reason_code};
        use crate::topics::CommandTopic;
        use rupsd_types::request::{
            CommandReply, Origin, OutputRequest, SubmitError, reply_channel,
        };
        let Some(c) = &mut self.cmds else {
            return;
        };
        let Some(ct) = self.plan.topics().parse_command(topic) else {
            return;
        };
        let name = match &ct {
            CommandTopic::Cmd { device } | CommandTopic::Press { device, .. } => device,
        };
        if !self.plan.knows(name) {
            // No result, no state: a name nobody configured costs nothing.
            c.unknown_dropped += 1;
            let secs = now.0.as_secs();
            if c.unknown_logged
                .is_none_or(|at| secs.saturating_sub(at) >= 60)
            {
                tracing::info!(
                    dropped = c.unknown_dropped,
                    suppressed = c.gate.suppressed(),
                    "mqtt command for an unknown device dropped"
                );
                c.unknown_logged = Some(secs);
            }
            return;
        }
        let (device, press) = match &ct {
            CommandTopic::Cmd { device } => (device.clone(), None),
            CommandTopic::Press { device, command } => (device.clone(), Some(command.as_str())),
        };
        let src = press.map_or(Source::Cmd(payload), Source::Press);
        let wall = (c.wall)();
        let admitted = c.gate.admit(&device, src, retained, now.0.as_secs(), wall);
        if let Some((expected, seen)) = c.gate.take_clock_notice() {
            tracing::warn!(
                expected,
                seen,
                "wall clock stepped back: mqtt commands wait one window"
            );
        }
        let a = match admitted {
            Ok(a) => a,
            Err(rej) if !rej.answer => return,
            Err(rej) => {
                tracing::info!(%device, reason = rej.reason, "mqtt command rejected");
                self.send_result(&device, rej.id, rej.command, Some(rej.reason));
                return;
            }
        };
        let (reply, rx) = reply_channel();
        let req = OutputRequest::DeviceCommand {
            device: device.clone(),
            command: a.command.clone(),
            request_id: a.id.clone(),
            origin: Origin {
                output: "mqtt".into(),
                label: Some(c.label.clone()),
            },
            reply,
        };
        if let Err(e) = c.port.submit(req) {
            c.gate.finish(&device);
            let reason = match e {
                SubmitError::Full => "busy",
                SubmitError::Closed => "not_sent",
            };
            self.send_result(&device, Some(a.id), Some(a.command), Some(reason));
            return;
        }
        let tx = c.done.clone();
        tokio::spawn(async move {
            let reason = match tokio::time::timeout(REPLY_BOUND, rx).await {
                Err(_) => Some("timeout"),
                Ok(None) => Some("not_sent"),
                Ok(Some(CommandReply::Refused(r))) => Some(reason_code(r)),
                Ok(Some(_)) => None,
            };
            let _ = tx
                .send(Done {
                    device,
                    id: a.id,
                    command: a.command,
                    reason,
                })
                .await;
        });
    }

    fn on_done(&mut self, d: Done) {
        if let Some(c) = &mut self.cmds {
            c.gate.finish(&d.device);
        }
        self.send_result(&d.device, Some(d.id), Some(d.command), d.reason);
    }

    /// Publish the outcome of a command on the device's `result` topic.
    fn send_result(
        &mut self,
        device: &str,
        id: Option<String>,
        command: Option<String>,
        reason: Option<&'static str>,
    ) {
        let Ok(dt) = self.plan.topics().device(device) else {
            return;
        };
        // The live wall clock when the command path has one.
        let live = self.cmds.as_ref().map(|c| (c.wall)());
        let at = live.map_or_else(
            || self.clock.wall(self.clock.now()),
            |w| rfc3339(u64::try_from(w).unwrap_or(0)),
        );
        let mut body = serde_json::json!({
            "id": id,
            "command": command,
            "ok": reason.is_none(),
            "reason": reason,
            "at": at,
        });
        // A clock problem shows on the operator's side: say what the
        // daemon thinks the time is.
        if matches!(reason, Some("expired" | "clock_changed")) {
            body["now"] = serde_json::json!(at);
        }
        let m = Publish {
            topic: dt.result,
            payload: body.to_string(),
            retained: false,
            qos: crate::publisher::Qos::AtLeastOnce,
        };
        self.dispatch(vec![m], false);
    }
}

impl MqttAdapter {
    pub fn new(plan: Plan, cfg: AdapterConfig) -> MqttAdapter {
        MqttAdapter {
            plan,
            cfg,
            commands: None,
        }
    }

    /// Take device commands and press buttons over MQTT. Without
    /// it, or with an empty opt-in list, nothing is subscribed.
    #[must_use]
    pub fn with_commands(mut self, io: crate::commands::CommandIo) -> MqttAdapter {
        self.commands = Some(io);
        self
    }

    /// Drive the plan until `cancel` fires. Reports `mqtt` health on
    /// `health`; the daemon folds it into the policy payload and `status`.
    /// The link is polled in its own task, which ends with this future.
    pub async fn run<L: Link, O: Outbox>(
        self,
        link: L,
        outbox: O,
        clock: TokioClock,
        inputs: AdapterInputs,
        health: watch::Sender<Health>,
        cancel: CancellationToken,
    ) {
        let AdapterInputs {
            views,
            policy,
            mut events,
            known_names,
        } = inputs;
        let mut views = Some(views);
        let mut policy = Some(policy);
        let (done_tx, mut done_rx) = mpsc::channel::<Done>(64);
        let mut cmds = None;
        let mut accepted = None;
        let mut plan = self.plan;
        if let Some(io) = self.commands.filter(|io| !io.opt_in.is_empty()) {
            plan.set_commands(io.opt_in.clone());
            let mut acc = io.accepted;
            plan.set_accepted(acc.borrow_and_update().clone());
            accepted = Some(acc);
            cmds = Some(Cmds {
                gate: crate::commands::CommandGate::new(io.opt_in),
                port: io.port,
                label: io.label,
                done: done_tx,
                wall: io.wall,
                unknown_logged: None,
                unknown_dropped: 0,
            });
        }
        let mut names = Some(known_names);
        let (wire, _poll) = spawn_poll(
            link,
            Backoff::new(self.cfg.backoff_min, self.cfg.backoff_max),
        );
        let mut wire = Some(wire);
        let mut run = Run {
            cmds,
            plan,
            cfg: self.cfg,
            outbox,
            clock,
            health,
            connected: false,
            last_error: "connecting".into(),
            pending: Vec::new(),
            retry_at: None,
            dropped: 0,
        };
        run.report();
        // Initial values: names first so nothing known is ever cleared.
        if let Some(n) = names.as_mut() {
            run.plan
                .set_devices(n.borrow_and_update().iter().map(String::as_str));
        }
        if let Some(p) = policy.as_mut() {
            let p = p.borrow_and_update().clone();
            run.feed(OutputInput::Policy(p));
        }
        if let Some(v) = views.as_mut() {
            for d in v.borrow_and_update().clone() {
                run.feed(OutputInput::View(d));
            }
        }
        let mut events_open = true;
        loop {
            let now = run.clock.now();
            let wake = run.wake();
            tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                m = recv(&mut wire) => match m {
                    Some(Ok(Wire::ConnAck)) => run.on_conn_ack(),
                    Some(Ok(Wire::Message { topic, payload, retained })) => {
                        run.on_message(&topic, &payload, retained);
                    }
                    Some(Ok(Wire::Other)) => {}
                    Some(Err(e)) => {
                        tracing::warn!(error = %e, "mqtt connection down");
                        run.plan.on_disconnect();
                        run.connected = false;
                        run.last_error = e;
                        run.retry_at = None;
                        run.report();
                    }
                    None => {
                        wire = None;
                        run.plan.on_disconnect();
                        run.connected = false;
                        run.last_error = "connection task ended".into();
                        run.report();
                    }
                },
                // Events before the state inputs: after a lag the latest
                // policy is fed from the watch itself.
                e = events.recv(), if events_open => match e {
                    Ok(e) => run.feed(OutputInput::Event(e)),
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(missed = n, "mqtt adapter lagged, republishing policy");
                        if let Some(p) = policy.as_mut() {
                            let p = p.borrow_and_update().clone();
                            run.feed(OutputInput::Policy(p));
                        }
                        run.feed(OutputInput::Lagged(n));
                    }
                    Err(broadcast::error::RecvError::Closed) => events_open = false,
                },
                d = done_rx.recv(), if run.cmds.is_some() => {
                    if let Some(d) = d {
                        run.on_done(d);
                    }
                }
                ok = changed(&mut accepted) => {
                    if let (true, Some(a)) = (ok, accepted.as_mut()) {
                        let m = a.borrow_and_update().clone();
                        run.plan.set_accepted(m);
                        run.tick();
                    } else {
                        accepted = None;
                    }
                }
                ok = changed(&mut names) => {
                    if let (true, Some(n)) = (ok, names.as_mut()) {
                        run.plan.set_devices(n.borrow_and_update().iter().map(String::as_str));
                    } else {
                        names = None;
                    }
                }
                ok = changed(&mut policy) => {
                    if let (true, Some(p)) = (ok, policy.as_mut()) {
                        let p = p.borrow_and_update().clone();
                        run.feed(OutputInput::Policy(p));
                    } else {
                        policy = None;
                    }
                }
                ok = changed(&mut views) => {
                    if let (true, Some(v)) = (ok, views.as_mut()) {
                        for d in v.borrow_and_update().clone() {
                            run.feed(OutputInput::View(d));
                        }
                    } else {
                        views = None;
                    }
                }
                () = sleep_until(now, wake) => run.tick(),
            }
        }
    }
}

/// Next item of the poll task; pending forever once it is gone.
async fn recv(
    rx: &mut Option<mpsc::Receiver<Result<Wire, String>>>,
) -> Option<Result<Wire, String>> {
    match rx {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::DiscoveryConfig;
    use crate::publisher::{Plan, PlanConfig};
    use crate::topics::Topics;
    use rupsd_types::*;
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::{Arc, Mutex};
    use tokio::sync::{broadcast, mpsc, watch};

    #[derive(Default)]
    struct Shared {
        sent: Vec<Publish>,
        subs: Vec<String>,
        full: bool,
        /// Publishes, subscribes and unsubscribes in the order sent.
        log: Vec<String>,
    }

    struct FakeLink {
        rx: mpsc::UnboundedReceiver<Result<Wire, String>>,
        /// Time a poll takes before it yields (a slow connect). Not
        /// cancel-safe on purpose: the adapter must never cancel it.
        delay: Duration,
    }

    struct FakeOut(Arc<Mutex<Shared>>);

    impl Link for FakeLink {
        async fn poll(&mut self) -> Result<Wire, String> {
            let r = self.rx.recv().await;
            tokio::time::sleep(self.delay).await;
            match r {
                Some(r) => r,
                None => std::future::pending().await,
            }
        }
    }

    impl Outbox for FakeOut {
        fn publish(&mut self, m: &Publish) -> Result<(), SendError> {
            let mut s = self.0.lock().unwrap();
            if s.full {
                return Err(SendError::Full);
            }
            s.sent.push(m.clone());
            s.log.push(format!("pub {}", m.topic));
            Ok(())
        }
        fn subscribe(&mut self, f: &str) -> Result<(), SendError> {
            let mut s = self.0.lock().unwrap();
            s.subs.push(f.to_owned());
            s.log.push(format!("sub {f}"));
            Ok(())
        }
        fn unsubscribe(&mut self, f: &str) -> Result<(), SendError> {
            self.0.lock().unwrap().log.push(format!("unsub {f}"));
            Ok(())
        }
    }

    struct Rig {
        wire: mpsc::UnboundedSender<Result<Wire, String>>,
        shared: Arc<Mutex<Shared>>,
        views: watch::Sender<Vec<DeviceView>>,
        policy: watch::Sender<PolicyState>,
        events: broadcast::Sender<Event>,
        health: watch::Receiver<Health>,
        cancel: CancellationToken,
        task: tokio::task::JoinHandle<()>,
    }

    fn t(ms: u64) -> BootTime {
        BootTime(Duration::from_millis(ms))
    }

    fn view(charge: i64) -> DeviceView {
        let mut values: BTreeMap<Arc<str>, Value> = BTreeMap::new();
        values.insert(
            "battery.charge".into(),
            Value {
                v: Scalar::Int(charge),
                unit: Some(Unit::Percent),
                provenance: Provenance::Measured,
                source: "x".into(),
                inputs: BTreeMap::new(),
                ts: t(1),
            },
        );
        DeviceView {
            name: "server".into(),
            key: DeviceKey("hid:1".into()),
            lifecycle: LifecycleState::Online,
            snapshot: Some(Arc::new(CanonicalSnapshot {
                values,
                status: Status {
                    power: Power::OnLine,
                    flags: StatusFlags::default(),
                    unknown: StatusFlags::default(),
                },
                read_at: t(1),
            })),
            last_ok: Some(t(1)),
            profile: None,
        }
    }

    fn policy() -> PolicyState {
        PolicyState {
            sources: vec![],
            min_supplies: 1,
            countdown: None,
            commit: None,
            actions: vec![],
            health: BTreeMap::new(),
            hooks: Vec::new(),
            armed: false,
        }
    }

    fn event(n: u64) -> Event {
        Event {
            name: EventName::OnBattery,
            scope: Scope::Host,
            at: Rfc3339("2026-12-09T10:15:00Z".into()),
            payload: serde_json::Map::from_iter([("n".to_owned(), n.into())]),
        }
    }

    fn cfg() -> AdapterConfig {
        AdapterConfig {
            backoff_min: Duration::from_secs(1),
            backoff_max: Duration::from_secs(30),
            retry: Duration::from_millis(500),
            birth_delay: Some(Duration::from_millis(100)),
        }
    }

    fn rig(event_cap: usize, pre_events: u64) -> Rig {
        rig_with(event_cap, pre_events, Duration::ZERO)
    }

    fn rig_with(event_cap: usize, pre_events: u64, connect: Duration) -> Rig {
        rig_full(event_cap, pre_events, connect, None)
    }

    fn rig_full(
        event_cap: usize,
        pre_events: u64,
        connect: Duration,
        commands: Option<crate::commands::CommandIo>,
    ) -> Rig {
        let topics = Topics::new("rack1").unwrap();
        let mut plan = Plan::new(PlanConfig {
            topics: topics.clone(),
            debounce: Duration::from_millis(500),
            heartbeat: Duration::from_secs(30),
            cleanup_window: Duration::from_secs(2),
        });
        plan.enable_discovery(DiscoveryConfig {
            topics,
            entity_prefix: None,
            heartbeat: Duration::from_secs(30),
        });
        let (wire, rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (views, views_rx) = watch::channel(vec![view(90)]);
        let (policy, policy_rx) = watch::channel(self::policy());
        let (events, events_rx) = broadcast::channel(event_cap);
        for n in 0..pre_events {
            events.send(event(n)).unwrap();
        }
        let (_names, names_rx) = watch::channel(BTreeSet::from(["server".to_owned()]));
        let (health_tx, health) = watch::channel(Health {
            state: HealthState::Down,
            detail: String::new(),
        });
        let cancel = CancellationToken::new();
        let adapter = MqttAdapter::new(plan, cfg());
        let adapter = match commands {
            Some(io) => adapter.with_commands(io),
            None => adapter,
        };
        let task = tokio::spawn(adapter.run(
            FakeLink { rx, delay: connect },
            FakeOut(shared.clone()),
            TokioClock::new(1_800_000_000),
            AdapterInputs {
                views: views_rx,
                policy: policy_rx,
                events: events_rx,
                known_names: names_rx,
            },
            health_tx,
            cancel.clone(),
        ));
        Rig {
            wire,
            shared,
            views,
            policy,
            events,
            health,
            cancel,
            task,
        }
    }

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    async fn advance(ms: u64) {
        tokio::time::advance(Duration::from_millis(ms)).await;
        settle().await;
    }

    fn count(r: &Rig, topic: &str) -> usize {
        r.shared
            .lock()
            .unwrap()
            .sent
            .iter()
            .filter(|p| p.topic == topic)
            .count()
    }

    fn state(r: &Rig) -> HealthState {
        r.health.borrow().state
    }

    #[test]
    fn backoff_doubles_and_is_capped() {
        let mut b = Backoff::new(Duration::from_secs(1), Duration::from_secs(30));
        let got: Vec<u64> = (0..7).map(|_| b.next_delay().as_secs()).collect();
        assert_eq!(got, [1, 2, 4, 8, 16, 30, 30]);
        b.reset();
        assert_eq!(b.next_delay(), Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn connack_publishes_and_reports_ok() {
        let r = rig(16, 0);
        settle().await;
        assert_eq!(state(&r), HealthState::Down);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        assert_eq!(state(&r), HealthState::Ok);
        assert_eq!(count(&r, "rupsd/rack1/availability"), 1);
        assert_eq!(count(&r, "rupsd/rack1/policy"), 1);
        let subs = r.shared.lock().unwrap().subs.clone();
        assert!(subs.contains(&"rupsd/rack1/#".to_owned()), "{subs:?}");
        assert!(subs.contains(&"homeassistant/status".to_owned()));
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    /// The broker answers one client's packets in order, so the
    /// cleanup subscription must reach it before our own retained policy,
    /// or the retained policy it delivers is this run's and not the last.
    #[tokio::test(start_paused = true)]
    async fn cleanup_subscription_goes_out_before_the_retained_policy() {
        let r = rig(16, 0);
        settle().await;
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        advance(3_000).await;
        let log = r.shared.lock().unwrap().log.clone();
        let at = |e: &str| log.iter().position(|l| l == e);
        let sub = at("sub rupsd/rack1/#").expect("cleanup subscribed");
        let policy = at("pub rupsd/rack1/policy").expect("policy published");
        assert!(sub < policy, "{log:?}");
        // The window still closes with an unsubscribe.
        assert!(
            at("unsub rupsd/rack1/#").is_some_and(|u| u > sub),
            "{log:?}"
        );
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn full_queue_never_blocks_and_state_is_republished_later() {
        let r = rig(16, 0);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        let before = count(&r, "rupsd/rack1/server/state");
        assert_eq!(before, 1);
        r.shared.lock().unwrap().full = true;
        r.views.send(vec![view(50)]).unwrap();
        advance(600).await;
        // The adapter still answers: health flips to degraded, no hang.
        assert_eq!(state(&r), HealthState::Degraded);
        assert_eq!(count(&r, "rupsd/rack1/server/state"), before);
        // Events cannot be queued either and are dropped.
        r.events.send(event(1)).unwrap();
        settle().await;
        r.shared.lock().unwrap().full = false;
        advance(1_000).await;
        assert_eq!(state(&r), HealthState::Ok);
        let sent = r.shared.lock().unwrap().sent.clone();
        let last = sent
            .iter()
            .rfind(|p| p.topic == "rupsd/rack1/server/state")
            .unwrap();
        assert!(last.payload.contains("50"), "{}", last.payload);
        assert_eq!(count(&r, "rupsd/rack1/event"), 0, "dropped, not queued");
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn lagged_republishes_the_policy_state() {
        let r = rig(1, 0);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        assert_eq!(count(&r, "rupsd/rack1/policy"), 1);
        for n in 0..3 {
            r.events.send(event(n)).unwrap();
        }
        settle().await;
        // The lag forced one more full republish.
        assert_eq!(count(&r, "rupsd/rack1/policy"), 2);
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn connection_error_goes_down_and_reconnects_after_backoff() {
        let r = rig(16, 0);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        r.wire.send(Err("connection refused".into())).unwrap();
        settle().await;
        assert_eq!(state(&r), HealthState::Down);
        assert!(r.health.borrow().detail.contains("connection refused"));
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        advance(500).await;
        assert_eq!(state(&r), HealthState::Down, "still backing off");
        advance(600).await;
        assert_eq!(state(&r), HealthState::Ok);
        assert_eq!(count(&r, "rupsd/rack1/availability"), 2);
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn ha_birth_republishes_discovery_after_the_delay() {
        let r = rig(16, 0);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        let disc = |r: &Rig| {
            r.shared
                .lock()
                .unwrap()
                .sent
                .iter()
                .filter(|p| p.topic.starts_with("homeassistant/device/"))
                .count()
        };
        advance(3_000).await;
        let before = disc(&r);
        assert!(before >= 2);
        r.wire
            .send(Ok(Wire::Message {
                topic: "homeassistant/status".into(),
                payload: b"online".to_vec(),
                retained: false,
            }))
            .unwrap();
        settle().await;
        assert_eq!(disc(&r), before, "waits for the delay");
        advance(150).await;
        assert_eq!(disc(&r), before * 2);
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_returns_even_when_the_broker_never_answers() {
        let r = rig(16, 0);
        settle().await;
        r.cancel.cancel();
        r.task.await.unwrap();
        drop(r.policy);
    }

    fn disc_count(r: &Rig) -> usize {
        r.shared
            .lock()
            .unwrap()
            .sent
            .iter()
            .filter(|p| p.topic.starts_with("homeassistant/device/"))
            .count()
    }

    fn birth(r: &Rig) {
        r.wire
            .send(Ok(Wire::Message {
                topic: "homeassistant/status".into(),
                payload: b"online".to_vec(),
                retained: false,
            }))
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn refused_discovery_is_resent_within_the_retry_interval() {
        let r = rig(16, 0);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        let before = disc_count(&r);
        r.shared.lock().unwrap().full = true;
        birth(&r);
        settle().await;
        advance(150).await;
        assert_eq!(state(&r), HealthState::Degraded);
        r.shared.lock().unwrap().full = false;
        advance(600).await;
        assert_eq!(
            disc_count(&r),
            before * 2,
            "retried long before the heartbeat"
        );
        assert_eq!(state(&r), HealthState::Ok);
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn health_stays_degraded_while_the_queue_is_still_full() {
        let r = rig(16, 0);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        r.shared.lock().unwrap().full = true;
        r.views.send(vec![view(50)]).unwrap();
        advance(600).await;
        assert_eq!(state(&r), HealthState::Degraded);
        // A change that sends nothing (debounced) must not clear it.
        r.views.send(vec![view(40)]).unwrap();
        settle().await;
        assert_eq!(state(&r), HealthState::Degraded, "queue still full");
        advance(2_000).await;
        assert_eq!(state(&r), HealthState::Degraded, "retries keep failing");
        r.shared.lock().unwrap().full = false;
        advance(600).await;
        assert_eq!(state(&r), HealthState::Ok);
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn refused_cleanup_clears_go_out_once_the_queue_frees() {
        let r = rig(16, 0);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        r.wire
            .send(Ok(Wire::Message {
                topic: "rupsd/rack1/oldups/state".into(),
                payload: b"{}".to_vec(),
                retained: true,
            }))
            .unwrap();
        settle().await;
        r.shared.lock().unwrap().full = true;
        advance(2_100).await; // window closes while the queue is full
        let cleared = |r: &Rig| {
            r.shared
                .lock()
                .unwrap()
                .sent
                .iter()
                .any(|p| p.topic == "rupsd/rack1/oldups/state" && p.payload.is_empty())
        };
        assert!(!cleared(&r));
        assert_eq!(state(&r), HealthState::Degraded);
        assert!(
            r.health.borrow().detail.contains("0 events dropped"),
            "{}",
            r.health.borrow().detail
        );
        r.shared.lock().unwrap().full = false;
        advance(600).await;
        assert!(cleared(&r), "the clear was kept, not lost");
        assert_eq!(state(&r), HealthState::Ok);
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn inputs_do_not_cancel_a_slow_connect() {
        let r = rig_with(16, 0, Duration::from_secs(1));
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        // Views arrive every 100 ms, faster than the connect completes.
        for i in 0..15 {
            r.views.send(vec![view(i)]).unwrap();
            advance(100).await;
        }
        assert_eq!(state(&r), HealthState::Ok, "ConnAck was not starved");
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn lagged_feeds_the_latest_policy() {
        let r = rig(1, 0);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        let before = count(&r, "rupsd/rack1/policy");
        let mut p = policy();
        p.min_supplies = 7;
        r.policy.send(p).unwrap();
        for n in 0..3 {
            r.events.send(event(n)).unwrap();
        }
        settle().await;
        let sent = r.shared.lock().unwrap().sent.clone();
        let last = sent
            .iter()
            .rfind(|m| m.topic == "rupsd/rack1/policy")
            .unwrap();
        assert!(count(&r, "rupsd/rack1/policy") > before);
        assert!(
            last.payload.contains("\"min_supplies\":7"),
            "{}",
            last.payload
        );
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn dropped_events_are_counted() {
        let r = rig(16, 0);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        r.shared.lock().unwrap().full = true;
        r.events.send(event(1)).unwrap();
        r.events.send(event(2)).unwrap();
        settle().await;
        assert_eq!(state(&r), HealthState::Degraded);
        assert!(
            r.health.borrow().detail.contains("2 events dropped"),
            "{}",
            r.health.borrow().detail
        );
        // An input that sends nothing (debounced) proves nothing about the queue.
        r.views.send(vec![view(10)]).unwrap();
        settle().await;
        assert_eq!(state(&r), HealthState::Degraded);
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn subscriptions_are_resent_on_reconnect() {
        let r = rig(16, 0);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        r.wire.send(Err("reset".into())).unwrap();
        settle().await;
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        advance(1_100).await;
        let subs = r.shared.lock().unwrap().subs.clone();
        let n = |f: &str| subs.iter().filter(|s| *s == f).count();
        assert_eq!(n("homeassistant/status"), 2, "{subs:?}");
        assert_eq!(n("rupsd/rack1/#"), 2, "{subs:?}");
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    fn ticks() -> u64 {
        TICKS.with(std::cell::Cell::get)
    }

    #[tokio::test(start_paused = true)]
    async fn disconnected_backlog_does_not_spin() {
        let r = rig(16, 0);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        r.shared.lock().unwrap().full = true;
        r.views.send(vec![view(50)]).unwrap();
        advance(600).await;
        r.wire.send(Err("gone".into())).unwrap();
        settle().await;
        r.views.send(vec![view(40)]).unwrap();
        settle().await;
        let start = ticks();
        for _ in 0..60 {
            advance(1_000).await;
        }
        assert!(ticks() - start <= 5, "{} ticks", ticks() - start);
        assert_eq!(state(&r), HealthState::Down);
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn owed_discovery_without_a_config_does_not_spin() {
        let r = rig(16, 0);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        r.shared.lock().unwrap().full = true;
        birth(&r);
        settle().await;
        advance(150).await;
        r.shared.lock().unwrap().full = false;
        // The device loses its snapshot: it has no config to resend.
        let mut v = view(1);
        v.snapshot = None;
        r.views.send(vec![v]).unwrap();
        settle().await;
        let start = ticks();
        for _ in 0..60 {
            advance(1_000).await;
        }
        assert!(ticks() - start <= 10, "{} ticks", ticks() - start);
        assert_eq!(state(&r), HealthState::Ok);
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    // Device commands over MQTT.

    use crate::commands::CommandIo;
    use rupsd_types::request::{
        CommandReply, Origin, OutputRequest, RefuseReason, ReplySender, RequestPort, SubmitError,
    };

    #[derive(Default)]
    struct FakePort {
        got: Mutex<Vec<(String, String, String, Origin)>>,
        held: Mutex<Vec<ReplySender>>,
        full: std::sync::atomic::AtomicBool,
    }

    impl RequestPort for FakePort {
        fn submit(&self, req: OutputRequest) -> Result<(), SubmitError> {
            if self.full.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(SubmitError::Full);
            }
            if let OutputRequest::DeviceCommand {
                device,
                command,
                request_id,
                origin,
                reply,
            } = req
            {
                self.got
                    .lock()
                    .unwrap()
                    .push((device, command, request_id, origin));
                self.held.lock().unwrap().push(reply);
            }
            Ok(())
        }
    }

    impl FakePort {
        fn answer(&self, reply: CommandReply) {
            let r = self.held.lock().unwrap().remove(0);
            r.send(reply).unwrap();
        }
        fn seen(&self) -> usize {
            self.got.lock().unwrap().len()
        }
    }

    type Accepted = watch::Sender<BTreeMap<String, BTreeSet<String>>>;

    fn cmd_rig(opt_in: &[&str]) -> (Rig, Arc<FakePort>, Accepted) {
        let (r, p, a, _) = cmd_rig_wall(opt_in);
        (r, p, a)
    }

    /// As `cmd_rig`, with a handle that shifts the live wall clock (s).
    fn cmd_rig_wall(
        opt_in: &[&str],
    ) -> (
        Rig,
        Arc<FakePort>,
        Accepted,
        Arc<std::sync::atomic::AtomicI64>,
    ) {
        let shift = Arc::new(std::sync::atomic::AtomicI64::new(0));
        let sh = shift.clone();
        let start = tokio::time::Instant::now();
        let wall = Arc::new(move || {
            1_800_000_000
                + i64::try_from(start.elapsed().as_secs()).unwrap()
                + sh.load(std::sync::atomic::Ordering::SeqCst)
        });
        let port = Arc::new(FakePort::default());
        let (acc_tx, acc_rx) = watch::channel(BTreeMap::new());
        let io = CommandIo {
            port: port.clone(),
            opt_in: opt_in.iter().map(|s| (*s).to_owned()).collect(),
            accepted: acc_rx,
            label: "rupsd-rack1".into(),
            wall,
        };
        let r = rig_full(16, 0, Duration::ZERO, Some(io));
        (r, port, acc_tx, shift)
    }

    fn at(secs: i64) -> String {
        rfc3339(u64::try_from(1_800_000_000 + secs).unwrap())
    }

    fn cmd(r: &Rig, command: &str, id: &str, ts: &str, retained: bool) {
        let payload = format!(r#"{{"command":"{command}","id":"{id}","ts":"{ts}"}}"#);
        r.wire
            .send(Ok(Wire::Message {
                topic: "rupsd/rack1/server/cmd".into(),
                payload: payload.into_bytes(),
                retained,
            }))
            .unwrap();
    }

    fn results(r: &Rig) -> Vec<serde_json::Value> {
        r.shared
            .lock()
            .unwrap()
            .sent
            .iter()
            .filter(|p| p.topic == "rupsd/rack1/server/result")
            .map(|p| {
                assert!(!p.retained, "results are not retained");
                assert_eq!(p.qos, crate::publisher::Qos::AtLeastOnce);
                serde_json::from_str(&p.payload).unwrap()
            })
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn commands_off_subscribes_to_nothing_and_ignores_the_topics() {
        let (r, port, _acc) = cmd_rig(&[]);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        let subs = r.shared.lock().unwrap().subs.clone();
        assert!(
            !subs
                .iter()
                .any(|s| s.contains("/cmd") || s.contains("press")),
            "{subs:?}"
        );
        cmd(&r, "beeper.mute", "a", &at(0), false);
        settle().await;
        assert_eq!(port.seen(), 0);
        assert!(results(&r).is_empty());
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn commands_on_subscribes_to_cmd_and_press_at_qos_1_filters() {
        let (r, _port, _acc) = cmd_rig(&["beeper.mute"]);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        let subs = r.shared.lock().unwrap().subs.clone();
        assert!(subs.contains(&"rupsd/rack1/+/cmd".to_owned()), "{subs:?}");
        assert!(
            subs.contains(&"rupsd/rack1/+/press/+".to_owned()),
            "{subs:?}"
        );
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_good_command_reaches_the_seam_and_its_result_is_published() {
        let (r, port, _acc) = cmd_rig(&["beeper.mute"]);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        cmd(&r, "beeper.mute", "n-1", &at(0), false);
        settle().await;
        {
            let got = port.got.lock().unwrap();
            assert_eq!(got.len(), 1);
            let (device, command, id, origin) = &got[0];
            assert_eq!(
                (device.as_str(), command.as_str(), id.as_str()),
                ("server", "beeper.mute", "n-1")
            );
            assert_eq!(origin.output, "mqtt");
            assert_eq!(origin.label.as_deref(), Some("rupsd-rack1"));
        }
        assert!(results(&r).is_empty(), "no result before the answer");
        port.answer(CommandReply::Result("ok".into()));
        settle().await;
        let res = results(&r);
        assert_eq!(res.len(), 1);
        assert_eq!(res[0]["id"], "n-1");
        assert_eq!(res[0]["command"], "beeper.mute");
        assert_eq!(res[0]["ok"], true);
        assert!(res[0]["reason"].is_null());
        assert_eq!(res[0]["at"], at(0));
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_carries_the_gates_reason_code() {
        let (r, port, _acc) = cmd_rig(&["beeper.mute"]);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        for (i, (reply, code)) in [
            (RefuseReason::NotSent, "not_sent"),
            (RefuseReason::OutcomeUnknown, "outcome_unknown"),
            (RefuseReason::OnBattery, "on_battery"),
            (RefuseReason::NoRuntime, "no_runtime"),
            (RefuseReason::InProgress, "in_progress"),
            (RefuseReason::DailyLimit, "daily_limit"),
            (RefuseReason::ShutdownInProgress, "shutdown_in_progress"),
            (RefuseReason::NotOffered, "not_offered"),
            (RefuseReason::DeviceOffline, "device_offline"),
            (RefuseReason::UnknownDevice, "no_such_device"),
        ]
        .into_iter()
        .enumerate()
        {
            cmd(
                &r,
                "beeper.mute",
                &format!("n{i}"),
                &at(13 * i64::try_from(i).unwrap()),
                false,
            );
            settle().await;
            port.answer(CommandReply::Refused(reply));
            settle().await;
            let res = results(&r);
            assert_eq!(res[i]["ok"], false, "{code}");
            assert_eq!(res[i]["reason"], code);
            // Spread out so the burst cap is not what answers.
            advance(13_000).await;
        }
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn rejections_are_answered_and_never_reach_the_seam() {
        let (r, port, _acc) = cmd_rig(&["beeper.mute"]);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        cmd(&r, "beeper.mute", "r1", &at(0), true);
        r.wire
            .send(Ok(Wire::Message {
                topic: "rupsd/rack1/server/cmd".into(),
                payload: b"{broken".to_vec(),
                retained: false,
            }))
            .unwrap();
        r.wire
            .send(Ok(Wire::Message {
                topic: "rupsd/rack1/server/cmd".into(),
                payload: vec![b' '; 4096],
                retained: false,
            }))
            .unwrap();
        cmd(&r, "beeper.enable", "r4", &at(0), false);
        settle().await;
        // A device answers at most 5 rejections a minute.
        advance(61_000).await;
        cmd(&r, "beeper.mute", "r5", &at(61 - 31), false);
        cmd(&r, "beeper.mute", "r6", &at(61 + 31), false);
        settle().await;
        let reasons: Vec<String> = results(&r)
            .iter()
            .map(|v| v["reason"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            reasons,
            [
                "retained",
                "malformed",
                "too_large",
                "not_enabled",
                "expired",
                "expired"
            ]
        );
        assert!(results(&r).iter().all(|v| v["ok"] == false));
        assert_eq!(port.seen(), 0);
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_replayed_id_is_answered_and_not_run_twice() {
        let (r, port, _acc) = cmd_rig(&["beeper.mute"]);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        cmd(&r, "beeper.mute", "same", &at(0), false);
        settle().await;
        port.answer(CommandReply::Result("ok".into()));
        settle().await;
        advance(5_000).await;
        cmd(&r, "beeper.mute", "same", &at(0), false);
        settle().await;
        assert_eq!(port.seen(), 1);
        let res = results(&r);
        assert_eq!(res[1]["reason"], "replayed");
        // After the window the same id is a different, fresh message.
        advance(61_000).await;
        cmd(&r, "beeper.mute", "same", &at(66), false);
        settle().await;
        assert_eq!(port.seen(), 2);
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn only_one_command_in_flight_per_device() {
        let (r, port, _acc) = cmd_rig(&["beeper.mute"]);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        cmd(&r, "beeper.mute", "a", &at(0), false);
        cmd(&r, "beeper.mute", "b", &at(0), false);
        settle().await;
        assert_eq!(port.seen(), 1);
        assert_eq!(results(&r)[0]["reason"], "busy");
        assert_eq!(results(&r)[0]["id"], "b");
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_seam_is_busy_and_frees_the_device() {
        let (r, port, _acc) = cmd_rig(&["beeper.mute"]);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        port.full.store(true, std::sync::atomic::Ordering::SeqCst);
        cmd(&r, "beeper.mute", "a", &at(0), false);
        settle().await;
        assert_eq!(results(&r)[0]["reason"], "busy");
        port.full.store(false, std::sync::atomic::Ordering::SeqCst);
        cmd(&r, "beeper.mute", "b", &at(0), false);
        settle().await;
        assert_eq!(port.seen(), 1, "not stuck in flight");
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_reply_does_not_stall_publishing_and_times_out() {
        let (r, port, _acc) = cmd_rig(&["beeper.mute"]);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        cmd(&r, "beeper.mute", "slow", &at(0), false);
        settle().await;
        assert_eq!(port.seen(), 1);
        // The daemon never answers; state keeps flowing.
        let before = count(&r, "rupsd/rack1/server/state");
        r.views.send(vec![view(42)]).unwrap();
        advance(600).await;
        assert_eq!(count(&r, "rupsd/rack1/server/state"), before + 1);
        assert_eq!(state(&r), HealthState::Ok);
        advance(40_000).await;
        let res = results(&r);
        assert_eq!(res.len(), 1);
        assert_eq!(res[0]["id"], "slow");
        assert_eq!(res[0]["ok"], false);
        assert_eq!(res[0]["reason"], "timeout");
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_request_is_answered_not_sent() {
        let (r, port, _acc) = cmd_rig(&["beeper.mute"]);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        cmd(&r, "beeper.mute", "d", &at(0), false);
        settle().await;
        port.held.lock().unwrap().clear();
        settle().await;
        assert_eq!(results(&r)[0]["reason"], "not_sent");
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_button_press_runs_the_command_when_opted_in() {
        let (r, port, _acc) = cmd_rig(&["beeper.mute"]);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        let press = |topic: &str, retained: bool| {
            r.wire
                .send(Ok(Wire::Message {
                    topic: topic.into(),
                    payload: b"PRESS".to_vec(),
                    retained,
                }))
                .unwrap();
        };
        press("rupsd/rack1/server/press/beeper.enable", false);
        press("rupsd/rack1/server/press/beeper.mute", true);
        settle().await;
        assert_eq!(port.seen(), 0);
        let reasons: Vec<_> = results(&r).iter().map(|v| v["reason"].clone()).collect();
        assert_eq!(reasons, ["not_enabled", "retained"]);
        press("rupsd/rack1/server/press/beeper.mute", false);
        settle().await;
        let got = port.got.lock().unwrap().clone();
        assert_eq!(got.len(), 1);
        assert_eq!(
            (got[0].0.as_str(), got[0].1.as_str()),
            ("server", "beeper.mute")
        );
        assert_eq!(got[0].3.output, "mqtt");
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn buttons_follow_the_accepted_set_through_the_adapter() {
        let (r, _port, acc) = cmd_rig(&["beeper.mute", "test.battery.stop"]);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        let buttons = |r: &Rig| -> Vec<String> {
            let s = r.shared.lock().unwrap();
            let last = s
                .sent
                .iter()
                .rfind(|p| p.topic == "homeassistant/device/rupsd_rack1_server/config");
            last.map_or_else(Vec::new, |p| {
                let v: serde_json::Value = serde_json::from_str(&p.payload).unwrap();
                v["cmps"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .filter(|(k, e)| k.starts_with("press_") && e.get("command_topic").is_some())
                    .map(|(k, _)| k.clone())
                    .collect()
            })
        };
        advance(6_000).await;
        assert!(buttons(&r).is_empty());
        acc.send(BTreeMap::from([(
            "server".to_owned(),
            BTreeSet::from(["beeper.mute".to_owned(), "beeper.enable".to_owned()]),
        )]))
        .unwrap();
        advance(1_000).await;
        assert_eq!(buttons(&r), ["press_beeper_mute"]);
        acc.send(BTreeMap::new()).unwrap();
        advance(1_000).await;
        assert!(buttons(&r).is_empty());
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn the_wall_clock_is_read_live_so_a_late_sync_is_fine() {
        let (r, port, _acc, shift) = cmd_rig_wall(&["beeper.mute"]);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        // The host started with an unset clock, a day behind.
        shift.store(-86_400, std::sync::atomic::Ordering::SeqCst);
        cmd(&r, "beeper.mute", "a", &at(0), false);
        settle().await;
        let res = results(&r);
        assert_eq!(res[0]["reason"], "expired");
        // The operator sees the daemon's own time.
        assert_eq!(res[0]["now"], at(-86_400));
        assert_eq!(port.seen(), 0);
        // Time gets set: the next command goes through.
        shift.store(0, std::sync::atomic::Ordering::SeqCst);
        advance(1_000).await;
        cmd(&r, "beeper.mute", "b", &at(1), false);
        settle().await;
        assert_eq!(port.seen(), 1);
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_clock_stepped_back_is_refused_for_a_window() {
        let (r, port, _acc, shift) = cmd_rig_wall(&["beeper.mute"]);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        cmd(&r, "beeper.mute", "a", &at(0), false);
        settle().await;
        port.answer(CommandReply::Result("ok".into()));
        settle().await;
        advance(10_000).await;
        shift.store(-100, std::sync::atomic::Ordering::SeqCst);
        cmd(&r, "beeper.mute", "b", &at(10 - 100), false);
        settle().await;
        let res = results(&r);
        assert_eq!(res[1]["reason"], "clock_changed");
        assert_eq!(res[1]["now"], at(10 - 100));
        assert_eq!(port.seen(), 1);
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn messages_for_unknown_devices_get_nothing() {
        let (r, port, _acc) = cmd_rig(&["beeper.mute"]);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        let before = r.shared.lock().unwrap().sent.len();
        for i in 0..200 {
            let topic = if i % 2 == 0 {
                format!("rupsd/rack1/ghost{i}/cmd")
            } else {
                format!("rupsd/rack1/ghost{i}/press/beeper.mute")
            };
            r.wire
                .send(Ok(Wire::Message {
                    topic,
                    payload: br#"{"command":"beeper.mute","id":"x","ts":"x"}"#.to_vec(),
                    retained: false,
                }))
                .unwrap();
        }
        settle().await;
        assert_eq!(port.seen(), 0);
        assert_eq!(r.shared.lock().unwrap().sent.len(), before, "no result");
        r.cancel.cancel();
        r.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_flood_of_malformed_payloads_gets_a_bounded_number_of_results() {
        let (r, port, _acc) = cmd_rig(&["beeper.mute"]);
        r.wire.send(Ok(Wire::ConnAck)).unwrap();
        settle().await;
        for _ in 0..500 {
            r.wire
                .send(Ok(Wire::Message {
                    topic: "rupsd/rack1/server/cmd".into(),
                    payload: b"{nope".to_vec(),
                    retained: false,
                }))
                .unwrap();
        }
        settle().await;
        assert_eq!(results(&r).len(), crate::commands::BURST);
        assert_eq!(port.seen(), 0);
        r.cancel.cancel();
        r.task.await.unwrap();
    }
}
