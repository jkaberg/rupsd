//! The policy loop: the one task that owns the
//! engine. It consumes worker views, control requests, the
//! action runner's check results and a one-second tick, and publishes
//! the policy state, the views, the persisted state and events.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use rupsd_policy::{CommitMode, Decision, Input, PolicyConfig, Rule};
use rupsd_types::{
    ActionProgress, ActionState, BootTime, CheckResult, CommitRecord, DeviceView, Health,
    HealthState, PersistedSource, PersistedState, PolicyState, Power, Rfc3339, Scalar, Stage,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, MissedTickBehavior, interval};
use tokio_util::sync::CancellationToken;

use super::devices::DevMsg;
use super::resume::ResumeWatch;
use super::{ClockSource, Events};
use crate::control::requests::{EngineSink, Requests, Sink};
use crate::control::{ErrorCode, H8Request, Refusal};
use crate::events::{self, FromDecision};
use crate::hostenv::{Heartbeat, HostEnv};
use crate::state::CommitMsg;
use rupsd_types::request::OutputRequest;

/// The policy loop's clock for the engine.
pub type ClockFn = Box<dyn FnMut() -> BootTime + Send>;

/// What the loop asks the action runner to do. One ordered channel, so
/// a mode change always reaches the runner before the commit it governs.
#[derive(Debug)]
pub enum RunnerCmd {
    SetLive(bool),
    /// A reload changed `actions.poweroff.enabled`. Off: dry-run at once.
    /// On: checks start and the gate decides.
    /// The second value is the check generation: results of an older one
    /// are ignored.
    SetEnabled(bool, u64),
    Commit {
        record: CommitRecord,
        mode: CommitMode,
        reason: String,
        boot_id: String,
    },
    /// A confirmed on-line sample: `wake.json` can go.
    OnlineConfirmed,
    /// What the loop knew when the commit that follows was decided; it
    /// is sent before the `Commit` and only read by it.
    CommitCtx(super::runner::CommitCtx),
}

/// What the runner tells the loop.
#[derive(Debug)]
pub enum RunnerMsg {
    /// A check result and the generation it belongs to.
    Check(CheckResult, u64),
    /// A check result of an action in an earlier stage. It never touches
    /// the dry-run gate, which the `power_off` action decides alone.
    ActionCheck {
        name: String,
        stage: Stage,
        result: CheckResult,
    },
    /// The staged hooks of the config, each as an action entry: its
    /// switch, and the file system's word on its backend. The whole set
    /// each time, so a reload that drops one takes its entry with it.
    HookActions(Vec<ActionState>),
}

/// What a reload asks of the loop, which owns the engine and the mode.
#[derive(Debug)]
pub enum ReloadMsg {
    /// A good config: swap the policy values and the action's `enabled`,
    /// clear the `config` health entry. Refused while a shutdown is pending
    /// or committed.
    Apply {
        policy: Box<PolicyConfig>,
        enabled: bool,
        reply: oneshot::Sender<Result<(), Refusal>>,
    },
    /// A bad file: the `config` health entry (`None` clears it).
    Health(Option<Health>),
}

/// A source restored from `state.json`, for the persisted list while its
/// device has not shown up yet.
#[derive(Debug, Clone)]
pub struct Restored {
    pub inputs: Vec<Input>,
    pub commit: Option<CommitRecord>,
    pub sources: Vec<PersistedSource>,
}

pub struct PolicyLoop {
    pub requests: Requests<EngineSink<ClockFn>>,
    pub clock: Arc<dyn ClockSource>,
    pub events: Events,
    pub host: Arc<dyn HostEnv>,
    pub heartbeat: Heartbeat,
    pub views_tx: watch::Sender<Vec<DeviceView>>,
    pub policy_tx: watch::Sender<PolicyState>,
    pub persist_tx: watch::Sender<PersistedState>,
    pub commit_tx: mpsc::Sender<CommitMsg>,
    pub runner_tx: mpsc::UnboundedSender<RunnerCmd>,
    pub mqtt_health: Option<watch::Receiver<Health>>,
    pub nut_health: Option<watch::Receiver<Health>>,
    /// `device.<name>` entries from the device supervisor.
    pub device_health: watch::Receiver<BTreeMap<String, Health>>,
    /// `hook.<name>` entries from the hook scheduler.
    pub hook_health: watch::Receiver<BTreeMap<String, Health>>,
    /// The hooks as the hook scheduler shows them.
    pub hook_states: watch::Receiver<Vec<rupsd_types::HookState>>,
    /// Adapters that failed to start, by name.
    pub health: BTreeMap<String, Health>,
    /// `actions.poweroff.enabled`.
    pub enabled: bool,
    /// `Err(why)`: the state dir cannot promise a restart-safe commit, so
    /// the runner never leaves dry-run.
    pub state_ok: Result<(), String>,
    pub boot_id: String,
    pub restored: Restored,
    /// The self-test holds, with what a restart kept.
    pub self_test: super::selftest::Tracker,
    /// Which arm ran, in order; set only by the arm-order test.
    pub trace: Option<Arc<std::sync::Mutex<Vec<&'static str>>>>,
}

struct Live {
    /// Left dry-run (the gate opened).
    live: bool,
    check: Option<CheckResult>,
    /// When `check` was last reset: the stamp of the placeholder shown
    /// until a real check lands. Fixed, so the policy payload does not
    /// change (and republish) on every tick.
    check_reset_at: Rfc3339,
    check_passed: bool,
    commit: Option<CommitRecord>,
    dry_commit: bool,
    refused_logged: bool,
    /// Bumped on every enable or disable: a check of an older one is stale.
    check_gen: u64,
}

pub struct Runtime {
    l: PolicyLoop,
    st: Live,
    views: BTreeMap<Arc<str>, DeviceView>,
    last_persist: PersistedState,
    last_persist_at: Option<BootTime>,
    health: BTreeMap<String, Health>,
    restored_commit: Option<CommitRecord>,
    /// Latest check of each action in an earlier stage.
    early_checks: BTreeMap<String, (Stage, CheckResult)>,
    resume: ResumeWatch,
    /// The staged hooks, as the hook scheduler last told.
    hook_actions: Vec<ActionState>,
    /// When the host sync counts last changed.
    host_sync_at: Rfc3339,
    /// The hooks, as the hook scheduler last told.
    hooks: Vec<rupsd_types::HookState>,
}

/// A watch receiver that may be absent: pending forever then.
async fn changed(rx: &mut Option<watch::Receiver<Health>>) -> bool {
    match rx {
        Some(r) => r.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

impl PolicyLoop {
    pub async fn run(
        self,
        mut devices: mpsc::Receiver<DevMsg>,
        mut h8: mpsc::Receiver<H8Request>,
        mut outputs: mpsc::Receiver<OutputRequest>,
        mut runner: mpsc::UnboundedReceiver<RunnerMsg>,
        mut reload: mpsc::Receiver<ReloadMsg>,
        cancel: CancellationToken,
    ) {
        let mut rt = Runtime::new(self);
        let restore = std::mem::take(&mut rt.l.restored.inputs);
        for input in restore {
            rt.apply(input);
        }
        // A hold a restart kept holds again, and one past its cap ends now.
        for source in rt.l.self_test.active() {
            rt.apply(Input::Hold { source, on: true });
        }
        rt.self_test_tick();
        rt.set_state_health();
        rt.publish();
        let mut tick = interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let notify_every = rt.l.host.watchdog_interval();
        let mut last_notify = Instant::now();
        let mut mqtt_health = rt.l.mqtt_health.take();
        let mut nut_health = rt.l.nut_health.take();
        let mut device_health = rt.l.device_health.clone();
        let mut hook_health = rt.l.hook_health.clone();
        let mut hook_states = rt.l.hook_states.clone();
        loop {
            rt.l.heartbeat.tick();
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                Some(m) = devices.recv() => rt.on_device(m),
                Some(r) = h8.recv() => {
                    rt.check_resume();
                    let ds = rt.l.requests.handle(r);
                    rt.decisions(ds);
                }
                Some(m) = runner.recv() => {
                    rt.trace("runner");
                    rt.on_runner(m);
                }
                Some(m) = reload.recv() => rt.on_reload(m),
                true = changed(&mut mqtt_health) => {
                    if let Some(r) = &mqtt_health {
                        let h = r.borrow().clone();
                        rt.health.insert("mqtt".into(), h);
                    }
                }
                true = changed(&mut nut_health) => {
                    if let Some(r) = &nut_health {
                        let h = r.borrow().clone();
                        rt.health.insert("nut".into(), h);
                    }
                }
                Ok(()) = device_health.changed() => {
                    rt.health.retain(|k, _| !k.starts_with("device."));
                    let h = device_health.borrow().clone();
                    rt.health.extend(h);
                }
                Ok(()) = hook_health.changed() => {
                    rt.health.retain(|k, _| !k.starts_with("hook."));
                    let h = hook_health.borrow().clone();
                    rt.health.extend(h);
                }
                Ok(()) = hook_states.changed() => {
                    rt.hooks = hook_states.borrow().clone();
                }
                _ = tick.tick() => {
                    rt.trace("tick");
                    rt.self_test_tick();
                    rt.apply(Input::Tick);
                    rt.gate();
                    if notify_every.is_some_and(|p| last_notify.elapsed() >= p) {
                        rt.l.host.notify_watchdog();
                        last_notify = Instant::now();
                    }
                }
                // Last, and one request per pass: a flood of output
                // requests never delays a tick, the runner or the watchdog.
                Some(r) = outputs.recv() => {
                    rt.trace("output");
                    rt.on_output(r);
                }
            }
            rt.publish();
        }
    }
}

impl Runtime {
    fn new(l: PolicyLoop) -> Self {
        let boot_id = l.boot_id.clone();
        let restored_commit = l.restored.commit.clone();
        let l_health = l.health.clone();
        let check_reset_at = l.events.at();
        let resume = ResumeWatch::new(&*l.clock);
        Self {
            st: Live {
                live: false,
                check: None,
                check_reset_at,
                check_passed: false,
                commit: None,
                dry_commit: false,
                refused_logged: false,
                check_gen: 0,
            },
            l,
            views: BTreeMap::new(),
            last_persist: PersistedState::new(boot_id),
            last_persist_at: None,
            health: l_health,
            restored_commit,
            early_checks: BTreeMap::new(),
            resume,
            hook_actions: Vec::new(),
            host_sync_at: Rfc3339(String::new()),
            hooks: Vec::new(),
        }
    }

    fn now(&self) -> BootTime {
        self.l.clock.boot_now()
    }

    fn set_state_health(&mut self) {
        if let Err(why) = &self.l.state_ok {
            self.health.insert(
                "state".into(),
                Health {
                    state: HealthState::Degraded,
                    detail: format!("{why}; the action stays in dry-run"),
                },
            );
        }
    }

    /// The host woke from suspend: say so, and tell the engine that every
    /// reading it holds is stale. Looked at before each engine step, so
    /// nothing is decided on the old readings first.
    fn check_resume(&mut self) {
        let Some(slept) = self.resume.poll(&*self.l.clock) else {
            return;
        };
        self.l
            .events
            .emit(events::host_resumed(&self.l.events.at(), slept));
        let ds = self.l.requests.sink_mut().apply(Input::ReadingsStale);
        self.decisions(ds);
    }

    fn apply(&mut self, input: Input) {
        self.check_resume();
        let ds = self.l.requests.sink_mut().apply(input);
        self.decisions(ds);
    }

    fn on_device(&mut self, m: DevMsg) {
        let name = m.view.name.clone();
        if let Input::SourceJoined(i) | Input::SourceRespawned(i) | Input::SourceUpdated(i) =
            &m.input
        {
            self.l.self_test.set_hold_max(&name, i.settings.hold_max);
        }
        let was = self.l.self_test.held(&name);
        let changes = self.l.self_test.observe(&m.view, self.now());
        self.views.insert(name.clone(), m.view);
        let mut ended = Vec::new();
        for c in changes {
            match c {
                super::selftest::Change::Started { origin } => self.l.events.emit(
                    events::self_test_started(&name, &self.l.events.at(), &origin),
                ),
                c @ super::selftest::Change::Ended { .. } => ended.push(c),
            }
        }
        // A hold starts before the engine sees the reading, so a test's
        // first reading is already held; it ends after, so the reading
        // that ended it (mains back, or mains gone) is what counts.
        let held = self.l.self_test.held(&name);
        if held && !was {
            self.apply(Input::Hold {
                source: name.clone(),
                on: true,
            });
        }
        self.apply(m.input);
        for c in ended {
            self.self_test_finished(&name, &c);
        }
        if was && !held {
            self.apply(Input::Hold {
                source: name.clone(),
                on: false,
            });
        }
    }

    /// Holds past their cap end, whatever the device says.
    fn self_test_tick(&mut self) {
        let now = self.now();
        for (name, c) in self.l.self_test.tick(now, &self.views) {
            self.self_test_finished(&name, &c);
            self.apply(Input::Hold {
                source: name.clone(),
                on: false,
            });
        }
    }

    /// `self_test_finished`, before the engine is released: what it says
    /// of power and low battery is what the hooks act on.
    fn self_test_finished(&mut self, name: &Arc<str>, c: &super::selftest::Change) {
        let super::selftest::Change::Ended {
            how,
            duration,
            low_battery,
        } = c
        else {
            return;
        };
        let power = self
            .l
            .requests
            .sink()
            .engine()
            .and_then(|e| {
                e.policy_state()
                    .sources
                    .into_iter()
                    .find(|s| s.name == *name)
                    .map(|s| s.last_power)
            })
            .unwrap_or(Power::Unknown);
        let result = self
            .views
            .get(name)
            .and_then(|v| v.snapshot.as_deref())
            .and_then(super::selftest::result_of);
        tracing::info!(device = %name, ended = how.as_str(), ?result, "self-test hold ended");
        self.l.events.emit(events::self_test_finished(
            name,
            &self.l.events.at(),
            &events::TestFinished {
                result: result.as_deref(),
                duration_s: duration.as_secs(),
                ended: how.as_str(),
                power,
                low_battery: *low_battery,
            },
        ));
    }

    /// The key of the live commit this daemon holds, if any.
    fn live_commit_key(&self) -> Option<String> {
        match &self.st.commit {
            Some(CommitRecord::Live {
                boot_id,
                committed_at,
                ..
            }) => Some(format!("{boot_id}/{}", committed_at.0)),
            _ => None,
        }
    }

    fn trace(&self, arm: &'static str) {
        if let Some(t) = &self.l.trace {
            t.lock().unwrap().push(arm);
        }
    }

    fn on_output(&mut self, r: OutputRequest) {
        let key = self.live_commit_key();
        let before = self.l.requests.host_sync();
        self.l.requests.handle_output(r, key.as_deref());
        if self.l.requests.host_sync() != before {
            self.host_sync_at = self.l.events.at();
        }
    }

    fn on_runner(&mut self, m: RunnerMsg) {
        let (c, generation) = match m {
            RunnerMsg::Check(c, generation) => (c, generation),
            RunnerMsg::ActionCheck {
                name,
                stage,
                result,
            } => {
                self.early_checks.insert(name, (stage, result));
                return;
            }
            RunnerMsg::HookActions(v) => {
                self.hook_actions = v;
                return;
            }
        };
        if generation != self.st.check_gen {
            return;
        }
        if c.ok {
            self.st.check_passed = true;
        }
        self.st.check = Some(c);
        self.gate();
    }

    fn on_reload(&mut self, m: ReloadMsg) {
        // A caller that gave up (busy) is not applied, as for a request.
        if let ReloadMsg::Apply { reply, .. } = &m
            && reply.is_closed()
        {
            return;
        }
        self.on_reload_unchecked(m);
    }

    /// The checks change nothing; the reply is the commit point. A caller
    /// that closes its end after the checks and before the send sees
    /// `busy` and nothing is applied; one that gets the `Ok` has it all.
    fn on_reload_unchecked(&mut self, m: ReloadMsg) {
        match m {
            ReloadMsg::Health(h) => match h {
                Some(h) => {
                    self.health.insert("config".into(), h);
                }
                None => {
                    self.health.remove("config");
                }
            },
            ReloadMsg::Apply {
                policy,
                enabled,
                reply,
            } => {
                if let Err(refusal) = self.reload_refusal() {
                    let _ = reply.send(Err(refusal));
                } else if reply.send(Ok(())).is_ok() {
                    self.reconfigure(*policy, enabled);
                }
            }
        }
    }

    /// A reload must never cancel or reshape a countdown or a live commit:
    /// while either exists nothing changes. A dry-run commit does not block
    /// it (the operator may need to recover without a reboot).
    ///
    /// Order matters: going dry-run comes before the new thresholds, so any
    /// commit they cause in this step is dry-run; going live only follows the
    /// action check, as at startup.
    fn reload_refusal(&self) -> Result<(), Refusal> {
        let is_live = |r: &Option<CommitRecord>| matches!(r, Some(CommitRecord::Live { .. }));
        let busy = self.l.requests.sink().engine().is_some_and(|e| {
            let p = e.policy_state_with(self.st.commit.clone());
            p.countdown.is_some() || is_live(&p.commit)
        }) || is_live(&self.st.commit)
            || is_live(&self.restored_commit);
        if busy {
            return Err(Refusal {
                code: ErrorCode::Busy,
                msg: "shutdown pending".into(),
            });
        }
        Ok(())
    }

    fn reconfigure(&mut self, policy: PolicyConfig, enabled: bool) {
        let changed = enabled != self.l.enabled;
        if changed {
            self.l.enabled = enabled;
            self.st.check_gen += 1;
            let generation = self.st.check_gen;
            self.st.check = None;
            self.st.check_reset_at = self.l.events.at();
            self.st.check_passed = false;
            self.st.refused_logged = false;
            if !enabled {
                tracing::warn!("the action is disabled by a reload: back in dry-run");
                self.st.live = false;
                let _ = self
                    .l
                    .runner_tx
                    .send(RunnerCmd::SetEnabled(false, generation));
                self.apply(Input::Mode(CommitMode::DryRun));
            }
        }
        self.apply(Input::Reconfigure(policy));
        self.health.remove("config");
        if changed && enabled {
            tracing::warn!("the action is enabled by a reload: it checks before leaving dry-run");
            let _ = self
                .l
                .runner_tx
                .send(RunnerCmd::SetEnabled(true, self.st.check_gen));
        }
    }

    /// The gate's own conditions: enabled, a passing check (sticky until a
    /// reload resets it) and a state dir that can hold a commit.
    fn gate_prerequisites(&self) -> bool {
        self.l.enabled && self.st.check_passed && self.l.state_ok.is_ok()
    }

    /// Some source has no active trigger: the gate stays shut.
    fn gate_refused(&self) -> bool {
        self.l
            .requests
            .sink()
            .engine()
            .is_some_and(rupsd_policy::Engine::refuse_leave_dry_run)
    }

    /// The one gate: would the runner be (or now become) live. `gate`
    /// opens on it and `armed` in the policy payload reports it.
    fn gate_open(&self) -> bool {
        self.gate_prerequisites() && !self.gate_refused()
    }

    /// An outage would power this host off: live already, or the gate is
    /// open and the next pass leaves dry-run.
    fn armed(&self) -> bool {
        self.st.live || self.gate_open()
    }

    /// Leave dry-run: the action is enabled, its check
    /// passed, the state dir can hold a commit and no source lacks a
    /// trigger.
    fn gate(&mut self) {
        if self.st.live || !self.gate_prerequisites() {
            return;
        }
        if self.gate_refused() {
            if !self.st.refused_logged {
                tracing::warn!("a source has no active trigger: staying in dry-run");
                self.st.refused_logged = true;
            }
            return;
        }
        self.st.refused_logged = false;
        self.st.live = true;
        tracing::warn!("the action check passed: leaving dry-run");
        let _ = self.l.runner_tx.send(RunnerCmd::SetLive(true));
        let held_dry = self.st.dry_commit;
        // A countdown keeps the mode it started in: one that runs in
        // dry-run ends here, and a live one starts, so `shutdown_pending`
        // always precedes `shutdown` and `shutdown_cancelled` in the same
        // mode.
        let counting = self
            .l
            .requests
            .sink()
            .engine()
            .is_some_and(|e| e.policy_state().countdown.is_some());
        // Leaving dry-run is one step with a running countdown: ending it
        // and starting the live one (same deadline) must not let a commit
        // fall in between.
        if counting {
            self.apply(Input::RestartCountdown);
        } else {
            self.apply(Input::Mode(CommitMode::Live));
        }
        if held_dry {
            self.st.dry_commit = false;
            self.st.commit = None;
            let _ = self.l.commit_tx.try_send(CommitMsg::Clear);
        }
    }

    fn decisions(&mut self, ds: Vec<Decision>) {
        let clock = self.l.events.clock();
        for d in ds {
            match &d {
                Decision::Warning(w) => tracing::warn!(?w, "policy warning"),
                Decision::Commit {
                    mode,
                    reason,
                    boot_id,
                    ..
                } => self.on_commit(*mode, reason, boot_id),
                Decision::LowBattery {
                    source,
                    ignored: false,
                    ..
                } => self.l.self_test.note_low_battery(source),
                Decision::DryRunRecordCleared { reason, .. } => {
                    tracing::info!(%reason, "a dry-run commit of this boot was cleared");
                }
                Decision::OnLine {
                    confirmed: true, ..
                } => {
                    let _ = self.l.runner_tx.send(RunnerCmd::OnlineConfirmed);
                }
                _ => {}
            }
            match events::from_decision(&d, &clock) {
                // `shutdown_committed` is the runner's: it fires once the
                // commit record is written, before the first attempt.
                FromDecision::Event(_) if matches!(d, Decision::Commit { .. }) => {}
                FromDecision::Event(mut e) => {
                    // The mode the countdown starts in, for the staged hooks.
                    if matches!(d, Decision::ShutdownPending { .. }) {
                        e.payload
                            .insert("dry_run".into(), serde_json::Value::Bool(!self.st.live));
                    }
                    self.l.events.emit(e);
                }
                FromDecision::NotAnEvent => {}
            }
        }
    }

    fn on_commit(&mut self, mode: CommitMode, reason: &str, boot_id: &str) {
        // The operator turned the action off: a resumed live commit is a
        // dry-run one (status and state.json say so too).
        let mode = if self.l.enabled {
            mode
        } else {
            CommitMode::DryRun
        };
        let committed_at = Rfc3339(events::rfc3339(self.l.clock.wall_secs()));
        let record = match mode {
            CommitMode::Live => match self.restored_commit.take() {
                // Resumed: the record of this boot as the store holds it.
                Some(r @ CommitRecord::Live { .. }) => r,
                _ => CommitRecord::Live {
                    boot_id: boot_id.into(),
                    reason: reason.into(),
                    committed_at,
                    committed_boottime: Some(self.l.clock.boot_now()),
                    hook_budget_ms: None,
                    early_starts: 0,
                    actions: BTreeMap::from([(
                        "poweroff".to_owned(),
                        ActionProgress {
                            stage: Stage::PowerOff,
                            attempts: 0,
                            done: false,
                            last_error: None,
                        },
                    )]),
                },
            },
            CommitMode::DryRun => CommitRecord::DryRun {
                boot_id: boot_id.into(),
                reason: reason.into(),
                committed_at,
            },
        };
        self.st.dry_commit = mode == CommitMode::DryRun;
        self.st.commit = Some(record.clone());
        let _ = self
            .l
            .runner_tx
            .send(RunnerCmd::CommitCtx(self.commit_ctx()));
        let _ = self.l.runner_tx.send(RunnerCmd::Commit {
            record,
            mode,
            reason: reason.into(),
            boot_id: boot_id.into(),
        });
    }

    /// What the staged hooks and the no-wait rule need of this moment:
    /// whether a device is at its end, and how much runtime the supplies
    /// on battery report (the least of them).
    fn commit_ctx(&self) -> super::runner::CommitCtx {
        let Some(engine) = self.l.requests.sink().engine() else {
            return super::runner::CommitCtx::default();
        };
        let device_critical = engine
            .critical_rules()
            .iter()
            .any(|r| matches!(r, Rule::DeviceLb | Rule::CommsLost));
        let num = |name: &str, v: &DeviceView| -> Option<i64> {
            match &v.snapshot.as_ref()?.values.get(name)?.v {
                Scalar::Int(i) => Some(*i),
                #[allow(clippy::cast_possible_truncation)]
                Scalar::Float(f) if f.is_finite() => Some(f.round() as i64),
                _ => None,
            }
        };
        let (mut runtime, mut charge, mut any) = (None::<i64>, None::<i64>, false);
        for s in engine
            .policy_state()
            .sources
            .iter()
            .filter(|s| s.last_power == Power::OnBattery)
        {
            any = true;
            if let Some(v) = self.views.get(&s.name) {
                let least = |cur: Option<i64>, n: Option<i64>| match (cur, n) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                runtime = least(runtime, num("battery.runtime", v));
                charge = least(charge, num("battery.charge", v));
            }
        }
        super::runner::CommitCtx {
            device_critical,
            runtime: runtime
                .and_then(|r| u64::try_from(r).ok())
                .map(Duration::from_secs),
            charge,
            power: any.then_some(Power::OnBattery),
        }
    }

    fn persisted(&self) -> PersistedState {
        let mut st = PersistedState::new(&self.l.boot_id);
        let Some(engine) = self.l.requests.sink().engine() else {
            return st;
        };
        st.sources = engine
            .policy_state()
            .sources
            .iter()
            .map(|s| {
                let old = self.l.restored.sources.iter().find(|r| r.name == s.name);
                let view = self.views.get(&s.name);
                PersistedSource {
                    name: s.name.clone(),
                    key: view
                        .map(|v| v.key.0.clone())
                        .or_else(|| old.map(|o| o.key.clone()))
                        .unwrap_or_default(),
                    power_value: s.power_value,
                    last_power: s.last_power,
                    on_battery_since: s.on_battery_since,
                    last_ok: view
                        .and_then(|v| v.last_ok)
                        .or_else(|| old.and_then(|o| o.last_ok)),
                }
            })
            .collect();
        st.self_test = rupsd_types::PersistedSelfTest {
            holds: self.l.self_test.persisted(),
            starts: super::selftest::lock(self.l.self_test.shared()).persisted(),
        };
        st
    }

    /// `last_ok` moves at most every 10 s on battery and every 60 s on
    /// line, anything else at once. On line it only feeds
    /// `blind_on_line_after` (10 min at least), so a minute is plenty, and
    /// the state file is not rewritten six times a minute for nothing.
    fn publish_persisted(&mut self) {
        let now = self.now();
        let next = self.persisted();
        let strip = |s: &PersistedState| {
            let mut s = s.clone();
            for src in &mut s.sources {
                src.last_ok = None;
            }
            s
        };
        let first = self.last_persist_at.is_none();
        let changed = strip(&next) != strip(&self.last_persist);
        let every = if next
            .sources
            .iter()
            .any(|s| s.last_power == Power::OnBattery || s.on_battery_since.is_some())
        {
            Duration::from_secs(10)
        } else {
            Duration::from_secs(60)
        };
        let due = self
            .last_persist_at
            .is_none_or(|t| now.saturating_duration_since(t) >= every);
        if first || changed || (due && next != self.last_persist) {
            self.last_persist = next.clone();
            self.last_persist_at = Some(now);
            self.l.persist_tx.send_replace(next);
        }
    }

    fn action_state(&self) -> ActionState {
        let check = match (&self.st.check, self.l.enabled) {
            (Some(c), _) => c.clone(),
            (None, enabled) => CheckResult {
                ok: false,
                detail: if enabled {
                    "not checked yet".into()
                } else {
                    "disabled".into()
                },
                checked_at: self.st.check_reset_at.clone(),
            },
        };
        ActionState {
            name: Arc::from("poweroff"),
            stage: Stage::PowerOff,
            enabled: self.l.enabled,
            check,
        }
    }

    /// Every action: the power-off action first, then the earlier ones.
    fn actions(&self) -> Vec<ActionState> {
        let mut v = vec![self.action_state()];
        v.extend(
            self.early_checks
                .iter()
                .map(|(n, (stage, check))| ActionState {
                    name: Arc::from(n.as_str()),
                    stage: *stage,
                    // No switch of their own yet, and their checks always run.
                    enabled: true,
                    check: check.clone(),
                }),
        );
        v.extend(self.hook_actions.iter().cloned());
        // Host sync, while a live commit is held: how many NUT clients are
        // waited for and how many have read FSD.
        if let Some(s) = self.l.requests.host_sync() {
            v.push(super::hostsync::entry(s, self.host_sync_at.clone()));
        }
        v
    }

    fn publish(&mut self) {
        if self.live_commit_key().is_none() {
            self.l.requests.clear_acks();
        }
        let Some(engine) = self.l.requests.sink().engine() else {
            return;
        };
        let mut policy = engine.policy_state_with(self.st.commit.clone());
        for s in &mut policy.sources {
            s.hold = self.l.self_test.hold(&s.name);
        }
        // What the self-test gate reads: the engine's own countdown or
        // commit (the record of a dry-run commit outlives it).
        super::selftest::lock(self.l.self_test.shared()).shutdown =
            policy.countdown.is_some() || engine.commit_info().is_some();
        policy.actions = self.actions();
        policy.health = self.health.clone();
        policy.hooks = self.hooks.clone();
        policy.armed = self.armed();
        // A forgotten source's view leaves with it.
        self.views
            .retain(|n, _| policy.sources.iter().any(|s| s.name == *n));
        let views: Vec<DeviceView> = self.views.values().cloned().collect();
        self.l.views_tx.send_if_modified(|v| {
            if *v == views {
                false
            } else {
                *v = views;
                true
            }
        });
        self.l.policy_tx.send_if_modified(|p| {
            if *p == policy {
                false
            } else {
                *p = policy;
                true
            }
        });
        self.publish_persisted();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::TokioClock;
    use crate::daemon::tests::FakeHost;
    use crate::hostenv::Heartbeat;
    use crate::manager::{DeviceManager, NameStore};
    use rupsd_policy::Engine;
    use tokio::sync::broadcast;

    struct Rig {
        rt: Runtime,
        cmds: mpsc::UnboundedReceiver<RunnerCmd>,
    }

    fn ok_check() -> CheckResult {
        CheckResult {
            ok: true,
            detail: "ok".into(),
            checked_at: Rfc3339("2026-01-01T00:00:00Z".into()),
        }
    }

    fn rig(enabled: bool) -> Rig {
        let (l, cmds) = policy_loop(enabled, FakeHost::new());
        Rig {
            rt: Runtime::new(l),
            cmds,
        }
    }

    fn policy_loop(
        enabled: bool,
        host: Arc<FakeHost>,
    ) -> (PolicyLoop, mpsc::UnboundedReceiver<RunnerCmd>) {
        let engine = Engine::new(PolicyConfig::default());
        let clock: Arc<dyn ClockSource> = Arc::new(TokioClock::new(0));
        let events = Events {
            tx: broadcast::channel(16).0,
            clock: clock.clone(),
        };
        let manager = DeviceManager::new(
            NameStore::load(&std::env::temp_dir().join("rupsd-pl-none.json")).0,
            BTreeMap::new(),
        );
        let (runner_tx, cmds) = mpsc::unbounded_channel();
        let sink_clock = clock.clone();
        let sink = EngineSink::new(
            engine.clone(),
            Box::new(move || sink_clock.boot_now()) as ClockFn,
        );
        let l = PolicyLoop {
            requests: Requests::new(sink, manager),
            clock,
            events,
            host,
            heartbeat: Heartbeat::default(),
            views_tx: watch::channel(Vec::new()).0,
            policy_tx: watch::channel(engine.policy_state()).0,
            persist_tx: watch::channel(PersistedState::new(String::from("b"))).0,
            commit_tx: mpsc::channel(8).0,
            runner_tx,
            mqtt_health: None,
            nut_health: None,
            trace: None,
            device_health: watch::channel(BTreeMap::new()).1,
            hook_health: watch::channel(BTreeMap::new()).1,
            hook_states: watch::channel(Vec::new()).1,
            health: BTreeMap::new(),
            enabled,
            state_ok: Ok(()),
            boot_id: "b".into(),
            restored: Restored {
                inputs: Vec::new(),
                commit: None,
                sources: Vec::new(),
            },
            self_test: crate::daemon::selftest::Tracker::new(
                crate::daemon::selftest::Shared::restore(vec![]),
                vec![],
            ),
        };
        (l, cmds)
    }

    /// The select is biased: with a runner message, a due tick and
    /// queued output requests all ready, the order of service is the
    /// arm order, and outputs go one per pass after everything else.
    #[tokio::test(start_paused = true)]
    async fn output_requests_are_served_last_and_one_per_pass() {
        use rupsd_types::request::{Origin, RequestPort, reply_channel};

        let (mut l, _cmds) = policy_loop(true, FakeHost::new());
        let trace = Arc::new(std::sync::Mutex::new(Vec::new()));
        l.trace = Some(trace.clone());
        let (port, out_rx) = crate::control::requests::OutputPort::channel();
        let (_dev_tx, dev_rx) = mpsc::channel(1);
        let (_h8_tx, h8_rx) = mpsc::channel(1);
        let (runner_tx, runner_rx) = mpsc::unbounded_channel();
        let (_rl_tx, rl_rx) = mpsc::channel(1);
        let cancel = CancellationToken::new();
        // Everything is ready before the loop first runs; the interval's
        // first tick is due at once.
        runner_tx.send(RunnerMsg::Check(ok_check(), 0)).unwrap();
        for _ in 0..3 {
            let (reply, _rx) = reply_channel();
            port.submit(OutputRequest::DeviceCommand {
                device: "d".into(),
                command: "c".into(),
                request_id: "r".into(),
                origin: Origin {
                    output: "fake".into(),
                    label: None,
                },
                reply,
            })
            .unwrap();
        }
        let task = tokio::spawn(l.run(dev_rx, h8_rx, out_rx, runner_rx, rl_rx, cancel.clone()));
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        cancel.cancel();
        let _ = task.await;
        let got = trace.lock().unwrap().clone();
        assert_eq!(got, ["runner", "tick", "output", "output", "output"]);
    }

    fn degraded() -> Health {
        Health {
            state: HealthState::Degraded,
            detail: "x".into(),
        }
    }

    fn apply(enabled: bool, reply: oneshot::Sender<Result<(), Refusal>>) -> ReloadMsg {
        ReloadMsg::Apply {
            policy: Box::new(PolicyConfig::default()),
            enabled,
            reply,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_unchecked_placeholder_keeps_its_stamp() {
        let r = rig(false);
        let a = r.rt.action_state().check;
        tokio::time::advance(Duration::from_secs(5)).await;
        let b = r.rt.action_state().check;
        assert_eq!(a.detail, "disabled");
        assert_eq!(
            a.checked_at, b.checked_at,
            "a changing stamp republishes every tick"
        );
    }

    #[tokio::test]
    async fn a_reload_whose_reply_is_closed_changes_nothing() {
        let mut r = rig(true);
        r.rt.health.insert("config".into(), degraded());
        let (tx, rx) = oneshot::channel();
        drop(rx);
        r.rt.on_reload(apply(false, tx));
        assert!(r.rt.l.enabled);
        assert!(r.rt.health.contains_key("config"));
        assert!(r.cmds.try_recv().is_err(), "nothing reached the runner");
    }

    #[tokio::test]
    async fn a_reload_whose_reply_is_open_applies_after_the_send() {
        let mut r = rig(true);
        r.rt.health.insert("config".into(), degraded());
        let (tx, mut rx) = oneshot::channel();
        r.rt.on_reload(apply(false, tx));
        assert!(matches!(rx.try_recv(), Ok(Ok(()))));
        assert!(!r.rt.l.enabled);
        assert!(!r.rt.health.contains_key("config"));
        assert!(matches!(
            r.cmds.try_recv(),
            Ok(RunnerCmd::SetEnabled(false, _))
        ));
    }

    #[tokio::test]
    async fn a_reply_closed_after_the_checks_is_not_applied() {
        // The caller gives up after the checks passed and before the send:
        // the send is the commit point, so nothing is applied.
        let mut r = rig(true);
        let (tx, mut rx) = oneshot::channel();
        rx.close();
        r.rt.on_reload_unchecked(apply(false, tx));
        assert!(r.rt.l.enabled);
        assert!(r.cmds.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_check_from_before_an_off_on_pair_does_not_count() {
        let mut r = rig(true);
        let mut keep = Vec::new();
        for on in [false, true] {
            let (tx, rx) = oneshot::channel();
            keep.push(rx);
            r.rt.on_reload(apply(on, tx));
        }
        let mut gens = Vec::new();
        while let Ok(RunnerCmd::SetEnabled(_, g)) = r.cmds.try_recv() {
            gens.push(g);
        }
        assert_eq!(gens.len(), 2);
        assert_ne!(gens[1], 0, "the enable bumps the generation");
        r.rt.on_runner(RunnerMsg::Check(ok_check(), 0));
        assert!(!r.rt.st.check_passed, "an older generation is ignored");
        r.rt.on_runner(RunnerMsg::Check(ok_check(), gens[1]));
        assert!(r.rt.st.check_passed);
    }

    #[tokio::test]
    async fn the_actions_list_has_every_action() {
        let mut r = rig(true);
        assert_eq!(r.rt.actions().len(), 1);
        r.rt.on_runner(RunnerMsg::ActionCheck {
            name: "pre".into(),
            stage: Stage::PreShutdown,
            result: ok_check(),
        });
        let a = r.rt.actions();
        assert_eq!(a.len(), 2);
        assert_eq!(&*a[0].name, "poweroff");
        assert_eq!(&*a[1].name, "pre");
        assert_eq!(a[1].stage, Stage::PreShutdown);
        assert!(a[1].enabled);
    }

    #[tokio::test]
    async fn an_earlier_check_does_not_touch_the_gate() {
        let mut r = rig(true);
        for ok in [true, false] {
            let mut c = ok_check();
            c.ok = ok;
            r.rt.on_runner(RunnerMsg::ActionCheck {
                name: "pre".into(),
                stage: Stage::PreShutdown,
                result: c,
            });
            assert!(!r.rt.st.check_passed);
            assert!(!r.rt.st.live);
            assert!(r.rt.st.check.is_none());
            assert!(r.cmds.try_recv().is_err(), "nothing reached the runner");
        }
        // The gate is still the power-off check alone.
        r.rt.on_runner(RunnerMsg::Check(ok_check(), 0));
        assert!(r.rt.st.check_passed);
    }

    fn armed(r: &Rig) -> bool {
        r.rt.l.policy_tx.borrow().armed
    }

    /// A source whose only trigger is ignored: the engine refuses to
    /// leave dry-run while it is joined.
    fn join_without_trigger(r: &mut Rig) {
        use rupsd_types::*;
        let view = DeviceView {
            name: "a".into(),
            key: DeviceKey("hid:a".into()),
            lifecycle: LifecycleState::Online,
            snapshot: Some(Arc::new(CanonicalSnapshot {
                values: BTreeMap::new(),
                status: Status {
                    power: Power::OnLine,
                    flags: StatusFlags::default(),
                    unknown: StatusFlags::default(),
                },
                read_at: BootTime(Duration::from_secs(1)),
            })),
            last_ok: Some(BootTime(Duration::from_secs(1))),
            profile: None,
        };
        r.rt.apply(Input::SourceJoined(SourceInput {
            name: "a".into(),
            view,
            settings: SourceSettings {
                ignore_lb: true,
                ..SourceSettings::default()
            },
        }));
    }

    /// `armed` is the gate, so it says what a commit would do: live.
    #[tokio::test]
    async fn armed_is_true_when_the_gate_opens() {
        let mut r = rig(true);
        r.rt.publish();
        assert!(!armed(&r), "no passing check yet");
        r.rt.on_runner(RunnerMsg::Check(ok_check(), 0));
        r.rt.publish();
        assert!(r.rt.st.live);
        assert!(armed(&r));
        assert_eq!(armed(&r), r.rt.st.live);
    }

    #[tokio::test]
    async fn armed_is_false_when_the_action_is_disabled() {
        let mut r = rig(false);
        r.rt.on_runner(RunnerMsg::Check(ok_check(), 0));
        r.rt.publish();
        assert!(!r.rt.st.live);
        assert!(!armed(&r));
    }

    #[tokio::test]
    async fn armed_is_false_with_a_degraded_state_dir() {
        let mut r = rig(true);
        r.rt.l.state_ok = Err("read-only".into());
        r.rt.on_runner(RunnerMsg::Check(ok_check(), 0));
        r.rt.publish();
        assert!(!r.rt.st.live);
        assert!(!armed(&r));
    }

    #[tokio::test]
    async fn armed_is_false_while_a_source_lacks_a_trigger() {
        let mut r = rig(true);
        join_without_trigger(&mut r);
        r.rt.on_runner(RunnerMsg::Check(ok_check(), 0));
        r.rt.publish();
        assert!(!r.rt.st.live);
        assert!(!armed(&r));
    }

    #[tokio::test]
    async fn armed_follows_the_runner_not_a_template_guess() {
        // Enabled with a passing check, yet no commit would be live.
        let mut r = rig(true);
        r.rt.l.state_ok = Err("read-only".into());
        r.rt.on_runner(RunnerMsg::Check(ok_check(), 0));
        r.rt.publish();
        let p = r.rt.l.policy_tx.borrow().clone();
        assert!(p.actions[0].enabled && p.actions[0].check.ok);
        assert!(!p.armed);
    }

    #[tokio::test]
    async fn a_reload_that_disables_the_action_disarms() {
        let mut r = rig(true);
        r.rt.on_runner(RunnerMsg::Check(ok_check(), 0));
        r.rt.publish();
        assert!(armed(&r));
        let (tx, mut rx) = oneshot::channel();
        r.rt.on_reload(apply(false, tx));
        assert!(matches!(rx.try_recv(), Ok(Ok(()))));
        r.rt.publish();
        assert!(!armed(&r));
    }
}
