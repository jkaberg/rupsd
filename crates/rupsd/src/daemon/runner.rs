//! The action runner: the action check and its
//! schedule, the commit record before the first attempt, and the
//! attempts themselves.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rupsd_action_host::{CheckScheduler, Logind, PowerOffAction, RunOutcome, WakeAlarm};
use rupsd_policy::CommitMode;
use rupsd_types::{
    Action, ActionError, ActionProgress, BootTime, CheckResult, CommitRecord, PersistedState,
    Power, Stage,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use super::policy::{RunnerCmd, RunnerMsg};
use super::{ClockSource, Events};
use crate::events::{self, Next};
use crate::state::{CommitMsg, CommitWrite};

/// A check that takes longer fails.
pub(crate) const CHECK_TIMEOUT: Duration = Duration::from_secs(5);
/// The commit record's ack is awaited this long, then the attempt
/// goes ahead anyway.
const ACK_TIMEOUT: Duration = Duration::from_secs(1);
/// The longest budget there is: the larger of a hook's longest `timeout`
/// and the longest `outputs.nut.hostsync`. So the longest a budget read
/// back from a record may be.
const MAX_BUDGET: Duration = {
    let (hook, sync) = (super::hooks::MAX_TIMEOUT, rupsd_output_nut::MAX_HOSTSYNC);
    if hook.as_nanos() > sync.as_nanos() {
        hook
    } else {
        sync
    }
};

/// The name of the power-off action, in the record and the policy payload.
pub const NAME: &str = "poweroff";

type Progress = Arc<Mutex<Option<CommitRecord>>>;
type BoxFut<T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>;

/// What the policy loop knew when it committed the shutdown.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CommitCtx {
    /// A critical source got there by its device's low battery or by
    /// comms loss: there is no time to wait for anything.
    pub device_critical: bool,
    /// The measured runtime of the supply that is on battery (the least
    /// of them), when the devices report one.
    pub runtime: Option<Duration>,
    pub charge: Option<i64>,
    pub power: Option<Power>,
}

/// What the runner tells the staged hooks about one commit.
#[derive(Debug, Clone)]
pub struct HookCall {
    /// Names this commit; a restart in the same boot gets the same one.
    pub key: String,
    pub reason: String,
    /// The power-off mode of this commit.
    pub dry_run: bool,
    /// The runner decided not to wait for the hooks.
    pub no_wait: bool,
    /// What is left of the budget, counted from the commit.
    pub remaining: Duration,
    pub ctx: CommitCtx,
}

/// The `shutdown` hooks of one commit.
pub struct HookPlan {
    pub actions: Vec<Arc<dyn DynAction>>,
    /// They are started and not awaited: either the runner said so, or
    /// the first run of this commit (before a restart) did.
    pub no_wait: bool,
}

/// The `shutdown` hooks, as the runner sees them: the config says how
/// many, how long they may take, and builds them at the commit.
pub trait StagedHooks: Send + Sync + 'static {
    /// The budget the enabled `shutdown` hooks need now (zero with none).
    fn budget(&self) -> Duration;
    /// Called after the commit record is written, never before. A hook
    /// that already finished for this commit is left out; in dry-run only
    /// the hooks that rehearse are returned.
    fn plan(&self, call: &HookCall) -> HookPlan;
}

/// `Action` made object safe, so the runner holds several kinds.
pub trait DynAction: Send + Sync + 'static {
    fn name(&self) -> &str;
    fn stage(&self) -> Stage;
    fn check_owned(self: Arc<Self>) -> BoxFut<CheckResult>;
    fn run_owned(self: Arc<Self>, deadline: BootTime) -> BoxFut<Result<(), ActionError>>;
}

impl<A: Action> DynAction for A {
    fn name(&self) -> &str {
        Action::name(self)
    }
    fn stage(&self) -> Stage {
        Action::stage(self)
    }
    fn check_owned(self: Arc<Self>) -> BoxFut<CheckResult> {
        Box::pin(async move { Action::check(&*self).await })
    }
    fn run_owned(self: Arc<Self>, deadline: BootTime) -> BoxFut<Result<(), ActionError>> {
        Box::pin(async move { Action::run(&*self, deadline).await })
    }
}

/// Send one record and wait for its ack, both inside `ACK_TIMEOUT`
/// together. After a timeout the store counts as stuck and later
/// writes do not wait, so the attempts are not delayed again.
async fn write_record(
    tx: &mpsc::Sender<CommitMsg>,
    state: PersistedState,
    stuck: &Arc<AtomicBool>,
    supersede: bool,
) {
    let (ack, acked) = oneshot::channel();
    let w = CommitWrite { state, ack };
    let msg = if supersede {
        CommitMsg::Supersede(w)
    } else {
        CommitMsg::Set(w)
    };
    if stuck.load(Ordering::SeqCst) {
        if tx.try_send(msg).is_err() {
            tracing::error!("the store is stuck; the record was not queued");
            return;
        }
        // The store may recover: the first ack tells, and waiting resumes.
        let stuck = stuck.clone();
        tokio::spawn(async move {
            if acked.await.is_ok() {
                stuck.store(false, Ordering::SeqCst);
            }
        });
        return;
    }
    let ok = timeout(ACK_TIMEOUT, async {
        tx.send(msg).await.is_ok() && acked.await.is_ok()
    })
    .await
    .unwrap_or(false);
    if ok {
        stuck.store(false, Ordering::SeqCst);
    } else {
        stuck.store(true, Ordering::SeqCst);
        tracing::error!("the commit record was not confirmed in time; going ahead");
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a stage task needs to record that its action finished.
#[derive(Clone)]
struct Recorder {
    progress: Progress,
    tx: mpsc::Sender<CommitMsg>,
    persist: watch::Receiver<PersistedState>,
    stuck: Arc<AtomicBool>,
}

impl Recorder {
    /// A recorder that writes nothing: for hooks nobody awaits, which
    /// may finish while power-off attempts write the record.
    fn detached(w: &Wiring) -> Recorder {
        Recorder {
            progress: Arc::default(),
            tx: w.commit_tx.clone(),
            persist: w.persist_rx.clone(),
            stuck: Arc::default(),
        }
    }

    async fn finished(&self, name: &str, error: Option<String>) {
        let rec = {
            let mut g = lock(&self.progress);
            if let Some(CommitRecord::Live { actions, .. }) = g.as_mut() {
                // Once a power-off attempt is recorded, an earlier stage
                // must not write: an older copy would erase that count.
                if actions.get(NAME).is_some_and(|p| p.attempts > 0) {
                    return;
                }
                let Some(p) = actions.get_mut(name) else {
                    return;
                };
                p.done = true;
                p.last_error = error;
            }
            g.clone()
        };
        let Some(rec) = rec else { return };
        let mut state = self.persist.borrow().clone();
        state.commit = Some(rec);
        write_record(&self.tx, state, &self.stuck, false).await;
    }
}

/// Run the earlier stages in order, the actions of one stage together,
/// all under one budget. A failed, hung or panicking action only ends up
/// in the log and the record: the caller goes on to power off.
///
/// Ending the budget aborts only async work, and waits until the aborted
/// tasks are gone, so none can write the record after power-off starts.
/// A blocking task or a child process is not stopped by that: the action
/// itself must kill what it started.
async fn run_early(
    actions: Vec<Arc<dyn DynAction>>,
    budget: Duration,
    deadline: BootTime,
    rec: Recorder,
) {
    let end = tokio::time::Instant::now() + budget;
    for stage in [Stage::OnCritical, Stage::PreShutdown] {
        let mut set = JoinSet::new();
        for a in actions.iter().filter(|a| a.stage() == stage) {
            let (a, rec) = (a.clone(), rec.clone());
            set.spawn(async move {
                let name = a.name().to_owned();
                // Its own task: a panic stops here, and dropping this
                // one (the budget ended) aborts the action.
                let mut inner = JoinSet::new();
                inner.spawn(a.run_owned(deadline));
                let error = match inner.join_next().await {
                    Some(Ok(Ok(()))) => None,
                    Some(Ok(Err(e))) => Some(e.detail),
                    Some(Err(e)) => Some(e.to_string()),
                    None => None,
                };
                match &error {
                    None => tracing::info!(action = %name, "action finished"),
                    Some(e) => tracing::error!(action = %name, error = %e, "action failed"),
                }
                rec.finished(&name, error).await;
            });
        }
        let drained =
            tokio::time::timeout_at(end, async { while set.join_next().await.is_some() {} }).await;
        if drained.is_err() {
            tracing::warn!(?budget, "the earlier stages hit their budget; powering off");
            set.shutdown().await;
            return;
        }
    }
}

/// Check one earlier action on its own schedule and report each result.
async fn check_loop(
    action: Arc<dyn DynAction>,
    clock: Arc<dyn ClockSource>,
    events: Events,
    to_loop: mpsc::UnboundedSender<RunnerMsg>,
) {
    let mut sched = CheckScheduler::new(clock.boot_now());
    loop {
        sleep(sched.next_due().saturating_duration_since(clock.boot_now())).await;
        let result = match timeout(CHECK_TIMEOUT, action.clone().check_owned()).await {
            Ok(r) => r,
            Err(_) => CheckResult {
                ok: false,
                detail: format!("the check took longer than {CHECK_TIMEOUT:?}"),
                checked_at: events.at(),
            },
        };
        sched.record(clock.boot_now(), result.ok);
        events.emit(events::action_check(
            &result.checked_at,
            action.name(),
            &result,
        ));
        let _ = to_loop.send(RunnerMsg::ActionCheck {
            name: action.name().to_owned(),
            stage: action.stage(),
            result,
        });
    }
}

/// Where the runner writes and what it reads.
pub struct Wiring {
    pub clock: Arc<dyn ClockSource>,
    pub events: Events,
    pub commit_tx: mpsc::Sender<CommitMsg>,
    pub persist_rx: watch::Receiver<PersistedState>,
    pub to_loop: mpsc::UnboundedSender<RunnerMsg>,
}

pub struct Runner<G: Logind> {
    action: Arc<PowerOffAction<G>>,
    /// `actions.poweroff.enabled`; a reload can change it. The action itself
    /// is built enabled, so this flag is the one gate.
    enabled: AtomicBool,
    w: Wiring,
    wake: Option<WakeAlarm>,
    progress: Progress,
    stuck: Arc<AtomicBool>,
    /// A live execution was started in this boot.
    started: AtomicBool,
    /// Actions of the stages before power-off; the power-off stage holds
    /// exactly one action, the one above.
    early: Vec<Arc<dyn DynAction>>,
    /// How long the earlier stages may run after the commit.
    budget: Duration,
    /// The `shutdown` hooks of the config.
    staged: Option<Arc<dyn StagedHooks>>,
    /// What the loop said of the next commit.
    ctx: Mutex<CommitCtx>,
    host_stop_time: Duration,
}

impl<G: Logind> Runner<G> {
    /// The `PowerOffAction` gets two hooks: one persists the attempt
    /// count before each attempt, one publishes each
    /// failed attempt.
    pub fn new(
        cfg: rupsd_action_host::PowerOffConfig,
        logind: G,
        wake: Option<(WakeAlarm, Duration)>,
        w: Wiring,
    ) -> Self {
        let progress: Progress = Arc::default();
        let stuck = Arc::new(AtomicBool::new(false));
        let attempt = {
            let (progress, tx, persist, stuck) = (
                progress.clone(),
                w.commit_tx.clone(),
                w.persist_rx.clone(),
                stuck.clone(),
            );
            Box::new(move |n: u32| {
                let rec = {
                    let mut g = lock(&progress);
                    if let Some(CommitRecord::Live { actions, .. }) = g.as_mut()
                        && let Some(p) = actions.get_mut(NAME)
                    {
                        p.attempts = n;
                    }
                    g.clone()
                };
                let mut state = persist.borrow().clone();
                let (tx, stuck) = (tx.clone(), stuck.clone());
                let fut: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> =
                    Box::pin(async move {
                        let Some(rec) = rec else { return };
                        state.commit = Some(rec);
                        write_record(&tx, state, &stuck, false).await;
                    });
                fut
            })
        };
        let failed = {
            let (progress, events) = (progress.clone(), w.events.clone());
            Box::new(move |n: u32, error: &str, next: &str| {
                if let Some(CommitRecord::Live { actions, .. }) = lock(&progress).as_mut()
                    && let Some(p) = actions.get_mut(NAME)
                {
                    p.last_error = Some(error.to_owned());
                }
                let next = if next == "fallback" {
                    Next::Fallback
                } else {
                    Next::Retry
                };
                events.emit(events::action_attempt_failed(
                    &events.at(),
                    NAME,
                    Stage::PowerOff,
                    n,
                    error,
                    next,
                ));
            })
        };
        let enabled = cfg.enabled;
        let host_stop_time = cfg.host_stop_time;
        let cfg = rupsd_action_host::PowerOffConfig {
            enabled: true,
            ..cfg
        };
        let mut action = PowerOffAction::new(cfg, logind, attempt).with_failure_hook(failed);
        let alarm = wake.as_ref().map(|(a, _)| a.clone());
        if let Some((alarm, after)) = wake {
            action = action.with_wake(alarm, after);
        }
        Self {
            action: Arc::new(action),
            enabled: AtomicBool::new(enabled),
            w,
            wake: alarm,
            progress,
            stuck,
            started: AtomicBool::new(false),
            early: Vec::new(),
            budget: Duration::ZERO,
            staged: None,
            ctx: Mutex::new(CommitCtx::default()),
            host_stop_time,
        }
    }

    /// The `shutdown` hooks of the config run as the earlier stage of
    /// every commit, under the budget they set.
    pub fn with_staged(mut self, staged: Arc<dyn StagedHooks>) -> Self {
        self.staged = Some(staged);
        self
    }

    /// Add an action of the `pre_shutdown` stage. A `power_off` action is
    /// not accepted: that stage holds one. `on_critical` is not accepted
    /// either yet: the design fires it at countdown start, and this
    /// runner only runs earlier stages from the commit, so building on it
    /// would get the wrong timing.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "no earlier action is built yet")
    )]
    pub fn with_early<A: Action>(mut self, action: A) -> Self {
        assert!(
            action.stage() != Stage::PowerOff,
            "the power_off stage holds exactly one action"
        );
        debug_assert!(
            action.stage() != Stage::OnCritical,
            "on_critical needs the countdown trigger, which does not exist yet"
        );
        self.early.push(Arc::new(action));
        self
    }

    /// The budget of the earlier stages, from the commit.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "no earlier action is built yet")
    )]
    pub fn with_budget(mut self, budget: Duration) -> Self {
        self.budget = budget;
        self
    }

    pub async fn run(
        self,
        mut cmds: mpsc::UnboundedReceiver<RunnerCmd>,
        cancel: CancellationToken,
    ) {
        for a in &self.early {
            let task = check_loop(
                a.clone(),
                self.w.clock.clone(),
                self.w.events.clone(),
                self.w.to_loop.clone(),
            );
            let cancel = cancel.clone();
            tokio::spawn(async move {
                tokio::select! { () = cancel.cancelled() => {}, () = task => {} }
            });
        }
        let mut sched = CheckScheduler::new(self.w.clock.boot_now());
        let mut generation = 0u64;
        let mut exec: Option<JoinHandle<()>> = None;
        // A running check is polled next to the commands, so a commit
        // never waits for it.
        let mut running: Option<
            std::pin::Pin<Box<dyn std::future::Future<Output = CheckResult> + Send + '_>>,
        > = None;
        loop {
            let wait = sched
                .next_due()
                .saturating_duration_since(self.w.clock.boot_now());
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                Some(c) = cmds.recv() => match c {
                    // Back to dry-run at once; on, the first check is due now.
                    RunnerCmd::SetEnabled(on, g) => {
                        generation = g;
                        self.enabled.store(on, Ordering::SeqCst);
                        self.action.set_live(false);
                        running = None;
                        sched = CheckScheduler::new(self.w.clock.boot_now());
                    }
                    c => self.on_cmd(c, &mut exec).await,
                },
                result = async { running.as_mut().expect("guarded").await }, if running.is_some() => {
                    running = None;
                    self.checked(&mut sched, result, generation);
                }
                () = sleep(wait), if self.enabled() && running.is_none() => {
                    running = Some(Box::pin(self.check()));
                }
            }
        }
        if let Some(h) = exec {
            h.abort();
        }
    }

    fn enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    async fn check(&self) -> CheckResult {
        match timeout(CHECK_TIMEOUT, self.action.check()).await {
            Ok(r) => r,
            Err(_) => CheckResult {
                ok: false,
                detail: format!("the check took longer than {CHECK_TIMEOUT:?}"),
                checked_at: self.w.events.at(),
            },
        }
    }

    fn checked(&self, sched: &mut CheckScheduler, result: CheckResult, generation: u64) {
        sched.record(self.w.clock.boot_now(), result.ok);
        if result.ok {
            tracing::info!(detail = %result.detail, "action check passed");
        } else {
            tracing::error!(detail = %result.detail, "action check failed");
        }
        self.w
            .events
            .emit(events::action_check(&result.checked_at, NAME, &result));
        let _ = self.w.to_loop.send(RunnerMsg::Check(result, generation));
    }

    async fn on_cmd(&self, cmd: RunnerCmd, exec: &mut Option<JoinHandle<()>>) {
        match cmd {
            RunnerCmd::SetLive(live) => self.action.set_live(live && self.enabled()),
            RunnerCmd::SetEnabled(..) => {}
            RunnerCmd::CommitCtx(ctx) => *lock(&self.ctx) = ctx,
            RunnerCmd::OnlineConfirmed => {
                if let Some(w) = self.wake.clone() {
                    match tokio::task::spawn_blocking(move || w.clear_on_online()).await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => tracing::error!(error = %e, "cannot clear wake.json"),
                        Err(e) => tracing::error!(error = %e, "wake.json task failed"),
                    }
                }
            }
            RunnerCmd::Commit {
                record,
                mode,
                reason,
                boot_id,
            } => self.commit(record, mode, &reason, &boot_id, exec).await,
        }
    }

    fn recorder(&self) -> Recorder {
        Recorder {
            progress: self.progress.clone(),
            tx: self.w.commit_tx.clone(),
            persist: self.w.persist_rx.clone(),
            stuck: self.stuck.clone(),
        }
    }

    /// A live record gets an entry for each earlier action it lacks.
    fn with_early_entries(&self, mut record: CommitRecord) -> CommitRecord {
        if let CommitRecord::Live { actions, .. } = &mut record {
            for a in &self.early {
                actions
                    .entry(a.name().to_owned())
                    .or_insert_with(|| ActionProgress {
                        stage: a.stage(),
                        attempts: 0,
                        done: false,
                        last_error: None,
                    });
            }
        }
        record
    }

    /// The earlier actions this commit still has to run: none once a
    /// power-off attempt was made, and none that already finished.
    fn early_to_run(&self, record: &Option<CommitRecord>) -> Vec<Arc<dyn DynAction>> {
        let Some(CommitRecord::Live { actions, .. }) = record else {
            return Vec::new();
        };
        if actions.get(NAME).is_some_and(|p| p.attempts > 0) {
            return Vec::new();
        }
        self.early
            .iter()
            .filter(|a| actions.get(a.name()).is_none_or(|p| !p.done))
            .cloned()
            .collect()
    }

    /// The key the staged hooks of this commit are filed under.
    fn commit_key(record: &CommitRecord) -> String {
        match record {
            CommitRecord::Live {
                committed_boottime: Some(t),
                ..
            } => format!("commit:{}", t.0.as_millis()),
            CommitRecord::Live { committed_at, .. } | CommitRecord::DryRun { committed_at, .. } => {
                format!("commit:{}", committed_at.0)
            }
        }
    }

    /// What is left of the budget at `now`, counted from the commit. A
    /// record that does not say when it was made has none: no fresh
    /// budget for a commit whose age is unknown.
    fn remaining(&self, record: &CommitRecord, budget: Duration) -> Duration {
        let CommitRecord::Live {
            committed_boottime: Some(at),
            ..
        } = record
        else {
            return Duration::ZERO;
        };
        let end = at.checked_add(budget).unwrap_or(*at);
        end.saturating_duration_since(self.w.clock.boot_now())
    }

    /// Whether to leave the hooks running and not wait for them: the
    /// device's own low battery or comms loss, or too little runtime to
    /// spend the budget.
    fn no_wait(&self, ctx: &CommitCtx, budget: Duration) -> bool {
        ctx.device_critical
            || ctx
                .runtime
                .is_some_and(|r| r < self.host_stop_time.saturating_add(budget))
    }

    /// The `shutdown` hooks of a live commit. `budget` is the one fixed at
    /// the first start of this commit and read back from the record after
    /// a restart: nothing here asks the config again. Nothing once a
    /// power-off attempt was made or when the budget is spent.
    fn plan_live(
        &self,
        record: &CommitRecord,
        reason: &str,
        budget: Duration,
        ctx: CommitCtx,
    ) -> Option<(HookPlan, Duration)> {
        let staged = self.staged.as_ref()?;
        if budget.is_zero() {
            return None;
        }
        if let CommitRecord::Live { actions, .. } = record
            && actions.get(NAME).is_some_and(|p| p.attempts > 0)
        {
            return None;
        }
        let left = self.remaining(record, budget);
        if left.is_zero() {
            tracing::warn!(%reason, "the budget of the shutdown hooks is spent: none is run");
            return None;
        }
        let call = HookCall {
            key: Self::commit_key(record),
            reason: reason.to_owned(),
            dry_run: false,
            no_wait: self.no_wait(&ctx, budget),
            remaining: left,
            ctx,
        };
        Some((staged.plan(&call), left))
    }

    /// The hooks that rehearse in a dry-run commit. Nothing is committed
    /// to power off, so a rehearsal gets the whole budget.
    fn plan_dry(
        &self,
        record: &CommitRecord,
        reason: &str,
        ctx: CommitCtx,
    ) -> Option<(HookPlan, Duration)> {
        let staged = self.staged.as_ref()?;
        let budget = staged.budget();
        if budget.is_zero() {
            return None;
        }
        let call = HookCall {
            key: Self::commit_key(record),
            reason: reason.to_owned(),
            dry_run: true,
            no_wait: self.no_wait(&ctx, budget),
            remaining: budget,
            ctx,
        };
        Some((staged.plan(&call), budget))
    }

    /// Write the record, say so, then act (live only).
    async fn commit(
        &self,
        record: CommitRecord,
        mode: CommitMode,
        reason: &str,
        boot_id: &str,
        exec: &mut Option<JoinHandle<()>>,
    ) {
        if mode == CommitMode::Live && self.enabled() && self.started.swap(true, Ordering::SeqCst) {
            tracing::error!(%reason, "a live execution is already running; ignoring the commit");
            return;
        }
        let ctx = std::mem::take(&mut *lock(&self.ctx));
        let mut record = self.with_early_entries(record);
        // The early stage is counted in the record before it runs, and the
        // budget is fixed here once: whatever kills the daemon in the early
        // stage, a restart reads both back, reruns it once at most, and
        // never asks the config or plans before the checks below.
        let mut budget = Duration::ZERO;
        let mut skip_early = false;
        if mode == CommitMode::Live
            && self.enabled()
            && let CommitRecord::Live {
                actions,
                hook_budget_ms,
                early_starts,
                ..
            } = &mut record
        {
            budget = if *early_starts == 0 {
                let attempted = actions.get(NAME).is_some_and(|p| p.attempts > 0);
                let b = match (&self.staged, attempted) {
                    (Some(staged), false) => staged.budget(),
                    _ => Duration::ZERO,
                };
                *hook_budget_ms = Some(u64::try_from(b.as_millis()).unwrap_or(u64::MAX));
                b
            } else {
                hook_budget_ms
                    .map_or(Duration::ZERO, Duration::from_millis)
                    .min(MAX_BUDGET)
            };
            if *early_starts >= 2 {
                skip_early = true;
                tracing::error!(
                    %reason,
                    "the early stage already started twice for this commit: power-off goes ahead without it"
                );
            } else {
                *early_starts += 1;
            }
        }
        *lock(&self.progress) = Some(record.clone());
        let mut state = self.w.persist_rx.borrow().clone();
        state.commit = Some(record.clone());
        write_record(&self.w.commit_tx, state, &self.stuck, !self.enabled()).await;
        // The operator turned the action off since this record was written:
        // a resumed live record does not override that.
        let mode = if self.enabled() {
            mode
        } else {
            CommitMode::DryRun
        };
        self.w.events.emit(events::shutdown_committed(
            &self.w.events.at(),
            reason,
            boot_id,
            mode,
        ));
        match mode {
            CommitMode::DryRun => {
                tracing::warn!(%reason, "dry-run: would power off the host");
                // The hooks that rehearse run; the others only say so.
                // Nothing here is awaited and nothing is recorded.
                if let Some((plan, left)) = self.plan_dry(&record, reason, ctx)
                    && !plan.actions.is_empty()
                {
                    let now = self.w.clock.boot_now();
                    let end = now.checked_add(left).unwrap_or(now);
                    tokio::spawn(run_early(
                        plan.actions,
                        left,
                        end,
                        Recorder::detached(&self.w),
                    ));
                }
            }
            CommitMode::Live => {
                // The commit is final: the engine only commits live when
                // it is allowed to (a gate pass, or a resumed record).
                self.action.set_live(true);
                let action = self.action.clone();
                let deadline = self.w.clock.boot_now();
                let mut awaited = if skip_early {
                    Vec::new()
                } else {
                    self.early_to_run(&lock(&self.progress))
                };
                let mut wait = if awaited.is_empty() {
                    Duration::ZERO
                } else {
                    self.budget
                };
                let mut detached = None;
                if !skip_early
                    && let Some((plan, left)) = self.plan_live(&record, reason, budget, ctx)
                    && !plan.actions.is_empty()
                {
                    if plan.no_wait {
                        tracing::warn!(%reason, "the shutdown hooks are started, not awaited");
                        detached = Some((plan.actions, left));
                    } else {
                        wait = wait.max(left);
                        awaited.extend(plan.actions);
                    }
                }
                let rec = self.recorder();
                let detached_rec = Recorder::detached(&self.w);
                *exec = Some(tokio::spawn(async move {
                    if let Some((actions, left)) = detached {
                        let end = deadline.checked_add(left).unwrap_or(deadline);
                        tokio::spawn(run_early(actions, left, end, detached_rec));
                    }
                    if !awaited.is_empty() {
                        let end = deadline.checked_add(wait).unwrap_or(deadline);
                        run_early(awaited, wait, end, rec).await;
                    }
                    match action.execute(deadline).await {
                        // A dry run did nothing: no action_done for it.
                        Ok(RunOutcome::DryRun) => {}
                        Err(e) => tracing::error!(error = %e, "the action ended with an error"),
                    }
                }));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rupsd_types::Rfc3339;

    fn live(attempts: u32) -> CommitRecord {
        let p = |stage, attempts| ActionProgress {
            stage,
            attempts,
            done: false,
            last_error: None,
        };
        CommitRecord::Live {
            boot_id: "b".into(),
            reason: "t".into(),
            committed_at: Rfc3339("2026-12-10T10:00:00Z".into()),
            committed_boottime: None,
            hook_budget_ms: None,
            early_starts: 0,
            actions: std::collections::BTreeMap::from([
                (NAME.to_owned(), p(Stage::PowerOff, attempts)),
                ("pre".to_owned(), p(Stage::PreShutdown, 0)),
            ]),
        }
    }

    async fn written(attempts: u32) -> (Option<PersistedState>, bool) {
        let (tx, mut rx) = mpsc::channel(4);
        let (_ptx, persist) = watch::channel(PersistedState::new("b"));
        let progress: Progress = Arc::new(Mutex::new(Some(live(attempts))));
        let rec = Recorder {
            progress: progress.clone(),
            tx,
            persist,
            stuck: Arc::new(AtomicBool::new(false)),
        };
        let acker = tokio::spawn(async move {
            let m = rx.recv().await?;
            let (CommitMsg::Set(w) | CommitMsg::Supersede(w)) = m else {
                return None;
            };
            let _ = w.ack.send(());
            Some(w.state)
        });
        rec.finished("pre", None).await;
        let done = matches!(
            &*lock(&progress),
            Some(CommitRecord::Live { actions, .. }) if actions["pre"].done
        );
        drop(rec);
        (acker.await.unwrap(), done)
    }

    #[tokio::test]
    async fn an_earlier_stage_writes_before_a_power_off_attempt() {
        let (state, done) = written(0).await;
        assert!(done);
        assert!(state.is_some());
    }

    #[tokio::test]
    async fn an_earlier_stage_does_not_write_after_a_power_off_attempt() {
        let (state, done) = written(1).await;
        assert!(!done);
        assert!(state.is_none(), "an older copy must not reach the store");
    }
}
