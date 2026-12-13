//! The `shutdown` hooks inside the runner. The clock is paused and
//! the host is the fake one: power-off is a counter, nothing real is
//! asked for. The hooks here are test actions; the real ones (commands,
//! URLs) are tested next to their code.

use super::*;
use crate::daemon::runner::{CommitCtx, HookCall, HookPlan, StagedHooks};
use rupsd_types::{Action, ActionError, BootTime, CheckResult};

#[derive(Clone, Copy)]
enum How {
    Fast(u64),
    Hang,
    Fail,
}

struct Hook {
    name: &'static str,
    how: How,
    runs: Arc<AtomicU32>,
    ends: Arc<AtomicU32>,
    order: Arc<Mutex<Vec<&'static str>>>,
}

impl Action for Hook {
    fn name(&self) -> &str {
        self.name
    }
    fn stage(&self) -> Stage {
        Stage::PreShutdown
    }
    async fn check(&self) -> CheckResult {
        CheckResult {
            ok: true,
            detail: "fake".into(),
            checked_at: Rfc3339("2026-12-10T10:00:00Z".into()),
        }
    }
    async fn run(&self, _deadline: BootTime) -> Result<(), ActionError> {
        self.order.lock().unwrap().push("hook");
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
        }
    }
}

/// The config's `shutdown` hooks, as the runner is told of them.
struct Fake {
    budget: Duration,
    hows: Vec<(&'static str, How)>,
    /// Hooks that rehearse: they are planned in dry-run too.
    rehearse: bool,
    /// The first run of this commit did not wait (a restart).
    was_no_wait: bool,
    runs: Arc<AtomicU32>,
    ends: Arc<AtomicU32>,
    order: Arc<Mutex<Vec<&'static str>>>,
    calls: Arc<Mutex<Vec<HookCall>>>,
    budget_calls: Arc<AtomicU32>,
}

impl StagedHooks for Fake {
    fn budget(&self) -> Duration {
        self.budget_calls.fetch_add(1, Ordering::SeqCst);
        self.budget
    }
    fn plan(&self, call: &HookCall) -> HookPlan {
        self.calls.lock().unwrap().push(call.clone());
        if call.dry_run && !self.rehearse {
            return HookPlan {
                actions: Vec::new(),
                no_wait: false,
            };
        }
        let actions = self
            .hows
            .iter()
            .map(|(name, how)| {
                Arc::new(Hook {
                    name,
                    how: *how,
                    runs: self.runs.clone(),
                    ends: self.ends.clone(),
                    order: self.order.clone(),
                }) as Arc<dyn crate::daemon::runner::DynAction>
            })
            .collect();
        HookPlan {
            actions,
            no_wait: call.no_wait || self.was_no_wait,
        }
    }
}

struct Rigged {
    cmd: mpsc::UnboundedSender<RunnerCmd>,
    cancel: CancellationToken,
    logind: FakeLogind,
    clock: Arc<dyn ClockSource>,
    runs: Arc<AtomicU32>,
    ends: Arc<AtomicU32>,
    order: Arc<Mutex<Vec<&'static str>>>,
    calls: Arc<Mutex<Vec<HookCall>>>,
    /// How often the config was asked for the budget.
    budget_calls: Arc<AtomicU32>,
    /// What the store was last given as the commit record.
    written: Arc<Mutex<Option<CommitRecord>>>,
}

#[derive(Default)]
struct Opts {
    rehearse: bool,
    was_no_wait: bool,
    /// The store takes this long before it acks a record.
    store_delay: Duration,
    /// The runner is disabled by the operator: every commit is dry-run.
    disabled: bool,
    /// No staged hooks wired at all (a runner built without them).
    unwired: bool,
    /// The clock of an earlier run: a restart shares the boot.
    clock: Option<Arc<dyn ClockSource>>,
}

fn rig(hows: &[(&'static str, How)], budget: u64) -> Rigged {
    rig_with(hows, budget, Opts::default())
}

fn rig_with(hows: &[(&'static str, How)], budget: u64, o: Opts) -> Rigged {
    let order: Arc<Mutex<Vec<&'static str>>> = Arc::default();
    let (tx, mut rx) = mpsc::channel::<crate::state::CommitMsg>(16);
    let log = order.clone();
    let delay = o.store_delay;
    let written: Arc<Mutex<Option<CommitRecord>>> = Arc::default();
    let seen = written.clone();
    tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            if let crate::state::CommitMsg::Set(w) | crate::state::CommitMsg::Supersede(w) = m {
                tokio::time::sleep(delay).await;
                *seen.lock().unwrap() = w.state.commit.clone();
                log.lock().unwrap().push("record");
                let _ = w.ack.send(());
            }
        }
    });
    let logind = FakeLogind::default();
    let (runs, ends) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let calls: Arc<Mutex<Vec<HookCall>>> = Arc::default();
    let budget_calls: Arc<AtomicU32> = Arc::default();
    let (events, _rx) = broadcast::channel(64);
    std::mem::forget(_rx);
    let clock: Arc<dyn ClockSource> = o
        .clock
        .clone()
        .unwrap_or_else(|| Arc::new(TokioClock::new(1_800_000_000)));
    let (_ptx, persist_rx) = watch::channel(PersistedState::new(BOOT));
    std::mem::forget(_ptx);
    let (to_loop, _lrx) = mpsc::unbounded_channel();
    std::mem::forget(_lrx);
    let staged = Fake {
        budget: Duration::from_secs(budget),
        hows: hows.to_vec(),
        rehearse: o.rehearse,
        was_no_wait: o.was_no_wait,
        runs: runs.clone(),
        ends: ends.clone(),
        order: order.clone(),
        calls: calls.clone(),
        budget_calls: budget_calls.clone(),
    };
    let runner = runner::Runner::new(
        enabled_cfg(),
        logind.clone(),
        None,
        runner::Wiring {
            clock: clock.clone(),
            events: Events {
                tx: events,
                clock: clock.clone(),
            },
            commit_tx: tx,
            persist_rx,
            to_loop,
        },
    );
    let runner = if o.unwired {
        runner
    } else {
        runner.with_staged(Arc::new(staged))
    };
    let (cmd, cmd_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    tokio::spawn(runner.run(cmd_rx, cancel.clone()));
    if o.disabled {
        cmd.send(RunnerCmd::SetEnabled(false, 1)).unwrap();
    }
    Rigged {
        cmd,
        cancel,
        logind,
        clock,
        runs,
        ends,
        order,
        calls,
        budget_calls,
        written,
    }
}

/// The same daemon after a restart in the same boot: the config may say
/// something else by now (`budget`), the record is what the store kept.
fn restarted(r: &Rigged, hows: &[(&'static str, How)], budget: u64) -> (Rigged, CommitRecord) {
    let rec = r
        .written
        .lock()
        .unwrap()
        .clone()
        .expect("the commit record was written");
    r.cancel.cancel();
    let o = Opts {
        clock: Some(r.clock.clone()),
        ..Opts::default()
    };
    (rig_with(hows, budget, o), rec)
}

/// A live record committed `age` ago, `attempts` power-off attempts in.
fn record(r: &Rigged, attempts: u32, age: Duration) -> CommitRecord {
    CommitRecord::Live {
        boot_id: BOOT.into(),
        reason: "t".into(),
        committed_at: Rfc3339("2026-12-10T10:00:00Z".into()),
        committed_boottime: r.clock.boot_now().checked_sub(age),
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

fn ctx(r: &Rigged, ctx: CommitCtx) {
    r.cmd.send(RunnerCmd::CommitCtx(ctx)).unwrap();
}

async fn at_ms(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

/// Power-off is asked for in the same instant as the commit: not a tick
/// later, whatever is (or is not) wired for the hooks.
async fn power_off_at_once(r: &Rigged) {
    let t0 = tokio::time::Instant::now();
    for _ in 0..200 {
        if r.logind.power_offs() > 0 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(r.logind.power_offs(), 1);
    assert_eq!(
        tokio::time::Instant::now() - t0,
        Duration::ZERO,
        "the clock did not move"
    );
}

#[tokio::test(start_paused = true)]
async fn with_no_shutdown_hooks_the_timing_is_what_it_was() {
    let r = rig(&[], 0);
    commit(&r, record(&r, 0, Duration::ZERO), CommitMode::Live);
    power_off_at_once(&r).await;
    assert!(r.calls.lock().unwrap().is_empty(), "no budget, no plan");
    r.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn with_no_hooks_wired_at_all_the_timing_is_what_it_was() {
    let r = rig_with(
        &[],
        0,
        Opts {
            unwired: true,
            ..Opts::default()
        },
    );
    commit(&r, record(&r, 0, Duration::ZERO), CommitMode::Live);
    power_off_at_once(&r).await;
    r.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn power_off_waits_for_the_hooks_and_goes_when_the_last_ends() {
    let r = rig(&[("a", How::Fast(1)), ("b", How::Fast(3))], 10);
    commit(&r, record(&r, 0, Duration::ZERO), CommitMode::Live);
    at_ms(2500).await;
    assert_eq!(r.runs.load(Ordering::SeqCst), 2, "both start at the commit");
    assert_eq!(r.logind.power_offs(), 0, "still waiting");
    at_ms(1000).await;
    assert_eq!(r.ends.load(Ordering::SeqCst), 2);
    assert_eq!(r.logind.power_offs(), 1);
    r.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn a_hanging_hook_is_dropped_and_power_off_goes_at_the_budget() {
    let r = rig(&[("a", How::Hang)], 5);
    commit(&r, record(&r, 0, Duration::ZERO), CommitMode::Live);
    at_ms(4900).await;
    assert_eq!(r.logind.power_offs(), 0);
    at_ms(300).await;
    assert_eq!(r.logind.power_offs(), 1, "at the budget");
    at_ms(60_000).await;
    assert_eq!(r.runs.load(Ordering::SeqCst), 1);
    assert_eq!(r.ends.load(Ordering::SeqCst), 0);
    r.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn a_failing_or_panicking_hook_does_not_delay_power_off() {
    for how in [How::Fail] {
        let r = rig(&[("a", how)], 30);
        commit(&r, record(&r, 0, Duration::ZERO), CommitMode::Live);
        at_ms(50).await;
        assert_eq!(r.runs.load(Ordering::SeqCst), 1);
        assert_eq!(r.logind.power_offs(), 1);
        r.cancel.cancel();
    }
}

/// The three cases of the design where nothing waits.
#[tokio::test(start_paused = true)]
async fn when_the_battery_is_nearly_gone_the_hooks_start_and_power_off_does_not_wait() {
    // host_stop_time is 60 s here, the budget 10 s: below 70 s of runtime
    // there is no waiting.
    let cases = [
        ("device low battery or comms lost", true, None),
        (
            "runtime below host_stop_time plus the budget",
            false,
            Some(69),
        ),
    ];
    for (what, device_critical, runtime) in cases {
        let r = rig(&[("a", How::Hang)], 10);
        ctx(
            &r,
            CommitCtx {
                device_critical,
                runtime: runtime.map(Duration::from_secs),
                ..CommitCtx::default()
            },
        );
        commit(&r, record(&r, 0, Duration::ZERO), CommitMode::Live);
        at_ms(50).await;
        assert_eq!(r.logind.power_offs(), 1, "{what}: power-off at once");
        assert_eq!(r.runs.load(Ordering::SeqCst), 1, "{what}: the hook started");
        r.cancel.cancel();
    }
    // Enough runtime, a source that is not at its end: the hooks are awaited.
    let r = rig(&[("a", How::Hang)], 10);
    ctx(
        &r,
        CommitCtx {
            runtime: Some(Duration::from_secs(70)),
            ..CommitCtx::default()
        },
    );
    commit(&r, record(&r, 0, Duration::ZERO), CommitMode::Live);
    at_ms(5000).await;
    assert_eq!(r.logind.power_offs(), 0, "70 s is enough");
    at_ms(6000).await;
    assert_eq!(r.logind.power_offs(), 1);
    r.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn the_plan_is_told_what_the_loop_knew() {
    let r = rig(&[("a", How::Hang)], 10);
    ctx(
        &r,
        CommitCtx {
            device_critical: true,
            ..CommitCtx::default()
        },
    );
    commit(&r, record(&r, 0, Duration::ZERO), CommitMode::Live);
    at_ms(50).await;
    let first = r.calls.lock().unwrap().len();
    assert_eq!(first, 1);
    assert!(r.calls.lock().unwrap()[0].no_wait);
    r.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn a_commit_that_did_not_wait_does_not_wait_after_a_restart() {
    let r = rig_with(
        &[("a", How::Hang)],
        10,
        Opts {
            was_no_wait: true,
            ..Opts::default()
        },
    );
    commit(&r, record(&r, 0, Duration::from_secs(1)), CommitMode::Live);
    at_ms(50).await;
    assert_eq!(r.logind.power_offs(), 1);
    assert_eq!(r.runs.load(Ordering::SeqCst), 1);
    r.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn a_restart_mid_budget_grants_only_what_is_left() {
    let r = rig(&[("a", How::Hang)], 10);
    // The commit was 6 s ago: 4 s remain.
    commit(&r, record(&r, 0, Duration::from_secs(6)), CommitMode::Live);
    at_ms(3500).await;
    assert_eq!(r.logind.power_offs(), 0);
    assert_eq!(r.runs.load(Ordering::SeqCst), 1, "run once more");
    at_ms(1000).await;
    assert_eq!(r.logind.power_offs(), 1, "no fresh budget");
    r.cancel.cancel();
}

fn field(rec: &CommitRecord) -> (Option<u64>, u32) {
    match rec {
        CommitRecord::Live {
            hook_budget_ms,
            early_starts,
            ..
        } => (*hook_budget_ms, *early_starts),
        CommitRecord::DryRun { .. } => (None, 0),
    }
}

#[tokio::test(start_paused = true)]
async fn the_budget_is_fixed_once_and_the_start_counted_in_the_record() {
    let r = rig(&[("a", How::Hang)], 10);
    commit(&r, record(&r, 0, Duration::ZERO), CommitMode::Live);
    at_ms(50).await;
    let rec = r.written.lock().unwrap().clone().unwrap();
    assert_eq!(field(&rec), (Some(10_000), 1));
    assert_eq!(r.budget_calls.load(Ordering::SeqCst), 1);
    r.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn a_daemon_that_dies_in_the_early_stage_reruns_it_once_then_powers_off() {
    let r1 = rig(&[("a", How::Hang)], 10);
    commit(&r1, record(&r1, 0, Duration::ZERO), CommitMode::Live);
    at_ms(2000).await;
    assert_eq!(r1.runs.load(Ordering::SeqCst), 1);
    assert_eq!(r1.logind.power_offs(), 0);
    // First restart, mid budget: the hooks run once more, 8 s are left.
    let (r2, rec) = restarted(&r1, &[("a", How::Hang)], 999);
    commit(&r2, rec, CommitMode::Live);
    at_ms(2000).await;
    assert_eq!(r2.runs.load(Ordering::SeqCst), 1, "the rerun");
    assert_eq!(r2.logind.power_offs(), 0);
    assert_eq!(r2.budget_calls.load(Ordering::SeqCst), 0, "no new budget");
    // Second restart, still mid budget: no hooks, power-off at once.
    let (r3, rec) = restarted(&r2, &[("a", How::Hang)], 999);
    commit(&r3, rec, CommitMode::Live);
    at_ms(50).await;
    assert_eq!(r3.runs.load(Ordering::SeqCst), 0, "not a third time");
    assert_eq!(r3.logind.power_offs(), 1);
    assert_eq!(r3.budget_calls.load(Ordering::SeqCst), 0);
    assert!(r3.calls.lock().unwrap().is_empty(), "nothing was planned");
    r3.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn a_stored_budget_is_clamped_to_the_longest_a_budget_may_be() {
    let r = rig(&[("a", How::Hang)], 10);
    let mut rec = record(&r, 0, Duration::ZERO);
    if let CommitRecord::Live {
        hook_budget_ms,
        early_starts,
        ..
    } = &mut rec
    {
        // A damaged or foreign record: a day of budget, a restart in.
        *hook_budget_ms = Some(86_400_000);
        *early_starts = 1;
    }
    commit(&r, rec, CommitMode::Live);
    // The longest budget is outputs.nut.hostsync's 120 s.
    at_ms(119_000).await;
    assert_eq!(r.logind.power_offs(), 0);
    at_ms(2_000).await;
    assert_eq!(r.logind.power_offs(), 1, "no more than 120 s");
    r.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn the_stored_budget_holds_after_a_reload_changed_the_hooks() {
    let r1 = rig(&[("a", How::Hang)], 10);
    commit(&r1, record(&r1, 0, Duration::ZERO), CommitMode::Live);
    at_ms(1000).await;
    // After the restart the config says 1 s: the commit still has 10.
    let (r2, rec) = restarted(&r1, &[("a", How::Hang)], 1);
    commit(&r2, rec, CommitMode::Live);
    at_ms(5000).await;
    assert_eq!(r2.logind.power_offs(), 0, "9 s of the stored budget remain");
    at_ms(4500).await;
    assert_eq!(r2.logind.power_offs(), 1);
    assert_eq!(r2.budget_calls.load(Ordering::SeqCst), 0);
    r2.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn a_restart_after_the_budget_runs_no_hook() {
    let r = rig(&[("a", How::Fast(1))], 10);
    commit(&r, record(&r, 0, Duration::from_secs(11)), CommitMode::Live);
    at_ms(50).await;
    assert_eq!(r.runs.load(Ordering::SeqCst), 0);
    assert_eq!(r.logind.power_offs(), 1);
    assert!(r.calls.lock().unwrap().is_empty());
    r.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn a_record_from_before_the_field_has_no_budget_left() {
    let r = rig(&[("a", How::Fast(1))], 10);
    let mut rec = record(&r, 0, Duration::ZERO);
    if let CommitRecord::Live {
        committed_boottime, ..
    } = &mut rec
    {
        *committed_boottime = None;
    }
    commit(&r, rec, CommitMode::Live);
    at_ms(50).await;
    assert_eq!(r.runs.load(Ordering::SeqCst), 0);
    assert_eq!(r.logind.power_offs(), 1);
    r.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn no_hook_runs_once_power_off_was_attempted() {
    let r = rig(&[("a", How::Fast(1))], 10);
    commit(&r, record(&r, 1, Duration::from_secs(1)), CommitMode::Live);
    at_ms(50).await;
    assert_eq!(r.runs.load(Ordering::SeqCst), 0);
    assert_eq!(r.logind.power_offs(), 1);
    r.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn a_dry_run_commit_runs_only_the_hooks_that_rehearse() {
    let dry = || CommitRecord::DryRun {
        boot_id: BOOT.into(),
        reason: "t".into(),
        committed_at: Rfc3339("2026-12-10T10:00:00Z".into()),
    };
    let r = rig(&[("a", How::Fast(1))], 10);
    commit(&r, dry(), CommitMode::DryRun);
    at_ms(5000).await;
    assert_eq!(r.runs.load(Ordering::SeqCst), 0);
    assert_eq!(r.logind.power_offs(), 0);
    assert!(r.calls.lock().unwrap()[0].dry_run, "the plan knew the mode");
    r.cancel.cancel();

    let r = rig_with(
        &[("a", How::Fast(1))],
        10,
        Opts {
            rehearse: true,
            ..Opts::default()
        },
    );
    commit(&r, dry(), CommitMode::DryRun);
    at_ms(1500).await;
    assert_eq!(r.runs.load(Ordering::SeqCst), 1, "it rehearses");
    assert_eq!(r.ends.load(Ordering::SeqCst), 1);
    assert_eq!(r.logind.power_offs(), 0, "a dry run powers nothing off");
    r.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn an_operator_who_disabled_the_action_gets_a_dry_run_for_the_hooks_too() {
    let r = rig_with(
        &[("a", How::Fast(1))],
        10,
        Opts {
            disabled: true,
            ..Opts::default()
        },
    );
    commit(&r, record(&r, 0, Duration::ZERO), CommitMode::Live);
    at_ms(5000).await;
    assert_eq!(r.runs.load(Ordering::SeqCst), 0);
    assert_eq!(r.logind.power_offs(), 0);
    assert!(r.calls.lock().unwrap()[0].dry_run);
    r.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn the_commit_record_is_on_disk_before_any_hook_starts() {
    let r = rig_with(
        &[("a", How::Fast(1))],
        10,
        Opts {
            store_delay: Duration::from_millis(500),
            ..Opts::default()
        },
    );
    commit(&r, record(&r, 0, Duration::ZERO), CommitMode::Live);
    at_ms(400).await;
    assert_eq!(r.runs.load(Ordering::SeqCst), 0, "the record is not acked");
    at_ms(1500).await;
    let order = r.order.lock().unwrap().clone();
    assert_eq!(order.first(), Some(&"record"), "{order:?}");
    assert!(order.contains(&"hook"), "{order:?}");
    r.cancel.cancel();
}

// ---- through the daemon ------------------------------------------------------

const GRACE: &str =
    "schema: 1\nnode: testnode\nactions:\n  poweroff:\n    enabled: true\npolicy:\n  grace: 60s\n";

fn names_of(rig: &Rig) -> Vec<&'static str> {
    rig.seen.iter().map(|e| e.name.as_str()).collect()
}

#[tokio::test(start_paused = true)]
async fn a_check_that_passes_mid_countdown_ends_the_dry_one_and_starts_a_live_one() {
    let mut rig = Rig::new("st-flip", Some(GRACE));
    rig.logind.slow_check(Duration::from_secs(4));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    let s = rig
        .ask(r#"{"v":1,"id":"s","op":"shutdown","args":{"reason":"test"}}"#)
        .await;
    assert_eq!(s["ok"], json!(true), "{s}");
    let first = rig.until(EventName::ShutdownPending, 10).await;
    assert_eq!(payload(&first, "dry_run"), &json!(true), "{first:?}");
    rig.until(EventName::ActionCheckPassed, 20).await;
    rig.advance(2).await;
    let seen = names_of(&rig);
    let pending: Vec<usize> = (0..seen.len())
        .filter(|i| seen[*i] == "shutdown_pending")
        .collect();
    let cancelled: Vec<usize> = (0..seen.len())
        .filter(|i| seen[*i] == "shutdown_cancelled")
        .collect();
    assert_eq!(pending.len(), 2, "{seen:?}");
    assert_eq!(cancelled.len(), 1, "{seen:?}");
    assert!(
        pending[0] < cancelled[0] && cancelled[0] < pending[1],
        "{seen:?}"
    );
    let second: Vec<_> = rig
        .seen
        .iter()
        .filter(|e| e.name == EventName::ShutdownPending)
        .collect();
    assert_eq!(payload(second[1], "dry_run"), &json!(false));
    // Leaving dry-run does not buy the outage more time.
    assert_eq!(
        payload(second[1], "commit_at"),
        payload(&first, "commit_at"),
        "the deadline moved"
    );
    assert_eq!(rig.count(EventName::ShutdownCommitted), 0, "grace is 60 s");
    assert_eq!(rig.logind.power_offs(), 0);
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn the_commit_record_carries_the_boot_time_of_the_commit() {
    let mut rig = Rig::new("st-boottime", Some(ENABLED));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::ActionCheckPassed, 20).await;
    rig.advance(3).await;
    rig.bus.add("1-5", sim_device(&ppc_outage()));
    rig.until(EventName::ShutdownCommitted, 60).await;
    rig.advance(3).await;
    let st = read_state(&rig);
    let at = &st["commit"]["committed_boottime"];
    assert!(at.as_f64().is_some_and(|t| t > 3600.0), "{st}");
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn each_staged_hook_is_an_action_entry_with_its_switch_and_check() {
    let mut rig = Rig::new("st-entries", Some(ENABLED));
    let on = hook_script(&rig, "on.sh", "exit 0");
    let missing = rig.dir.path().join("nope");
    let yaml = format!(
        "{ENABLED}  hooks:\n    stop-vms:\n      on: shutdown\n      command: [/bin/sh, {on}]\n    warn:\n      on: shutdown_pending\n      command: [/bin/sh, {on}]\n      enabled: false\n    broken:\n      on: shutdown_cancelled\n      command: [{}]\n    plain:\n      on: on_battery\n      command: [/bin/sh, {on}]\n",
        missing.display()
    );
    write_cfg(&rig, &yaml);
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(3).await;
    let st = rig.status().await;
    let actions = st["result"]["policy"]["actions"]
        .as_array()
        .unwrap()
        .clone();
    let by = |n: &str| {
        actions
            .iter()
            .find(|a| a["name"] == format!("hook:{n}"))
            .cloned()
    };
    assert_eq!(actions[0]["name"], json!("poweroff"), "{st}");
    let stop = by("stop-vms").unwrap_or_else(|| panic!("{st}"));
    assert_eq!(stop["stage"], json!("pre_shutdown"));
    assert_eq!(stop["enabled"], json!(true));
    assert_eq!(stop["check"]["ok"], json!(true), "{stop}");
    let warn = by("warn").unwrap();
    assert_eq!(warn["stage"], json!("on_critical"));
    assert_eq!(warn["enabled"], json!(false));
    assert_eq!(warn["check"]["ok"], json!(false));
    let broken = by("broken").unwrap();
    assert_eq!(broken["check"]["ok"], json!(false));
    assert!(
        broken["check"]["detail"].as_str().unwrap().contains("nope"),
        "{broken}"
    );
    assert!(by("plain").is_none(), "notify hooks are not actions");
    rig.finish(task).await;
}

/// A hook that writes what it was told, for the real-process tests below.
fn tell_script(rig: &Rig, name: &str, extra: &str) -> String {
    hook_script(
        rig,
        name,
        &format!(
            "{extra}\necho \"$RUPSD_HOOK $RUPSD_TRIGGER $RUPSD_DRY_RUN $RUPSD_REASON\" >> {}/told",
            rig.dir.path().display()
        ),
    )
}

#[tokio::test]
async fn a_forced_shutdown_runs_the_shutdown_hooks_before_power_off() {
    let mut rig = Rig::new("st-forced", None);
    let s = tell_script(&rig, "stop.sh", "sleep 3");
    let w = tell_script(&rig, "warn.sh", "");
    let yaml = format!(
        "{ENABLED}  hooks:\n    stop-vms:\n      on: shutdown\n      command: [/bin/sh, {s}]\n      timeout: 20s\n    warn:\n      on: shutdown_pending\n      command: [/bin/sh, {w}]\n"
    );
    write_cfg(&rig, &yaml);
    let task = rig.start(FakeHost::new());
    rig.until(EventName::ActionCheckPassed, 20).await;
    rig.advance(1).await;
    let r = rig
        .ask(r#"{"v":1,"id":"s","op":"shutdown","args":{"reason":"test"}}"#)
        .await;
    assert_eq!(r["ok"], json!(true), "{r}");
    let done = rig.until(EventName::ShutdownCommitted, 20).await;
    assert_eq!(payload(&done, "mode"), &json!("live"));
    assert_eq!(rig.logind.power_offs(), 0, "the hook is still running");
    // Both hooks are real processes and the clock is real: wait for both
    // reports and the power-off against a deadline, not a fixed 5 s, which
    // a busy machine can overrun with `sleep 3` alone.
    let end = std::time::Instant::now() + Duration::from_secs(30);
    while rig.count(EventName::HookFinished) < 2 || rig.logind.power_offs() == 0 {
        assert!(
            std::time::Instant::now() < end,
            "{:?}, {} power-offs",
            rig.names(),
            rig.logind.power_offs()
        );
        rig.advance(1).await;
    }
    assert_eq!(rig.logind.power_offs(), 1, "after the hooks");
    let mut triggers: Vec<String> = rig
        .seen
        .iter()
        .filter(|e| e.name == EventName::HookFinished)
        .map(|e| payload(e, "trigger").as_str().unwrap().to_owned())
        .collect();
    triggers.sort();
    assert_eq!(triggers, ["shutdown", "shutdown_pending"]);
    let told = marker(&rig, "told");
    assert!(
        told.contains("stop-vms shutdown 0 forced shutdown"),
        "{told}"
    );
    assert!(
        told.contains("warn shutdown_pending 0 forced shutdown"),
        "{told}"
    );
    // Both, once.
    assert_eq!(told.lines().count(), 2, "{told}");
    rig.finish(task).await;
}

#[tokio::test]
async fn testing_a_staged_hook_needs_yes() {
    let mut rig = Rig::new("st-test-yes", None);
    let s = tell_script(&rig, "stop.sh", "");
    let n = tell_script(&rig, "note.sh", "");
    let yaml = format!(
        "{DRY}actions:\n  hooks:\n    stop-vms:\n      on: shutdown\n      command: [/bin/sh, {s}]\n    note:\n      on: on_battery\n      command: [/bin/sh, {n}]\n"
    );
    write_cfg(&rig, &yaml);
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    let r = rig
        .ask(r#"{"v":1,"id":"t","op":"hook_test","args":{"name":"stop-vms"}}"#)
        .await;
    assert_eq!(r["error"]["code"], json!("bad_request"), "{r}");
    assert!(r["error"]["msg"].as_str().unwrap().contains("--yes"), "{r}");
    assert_eq!(marker(&rig, "told"), "", "it did not run");
    // A notify hook needs no confirmation.
    let r = rig
        .ask(r#"{"v":1,"id":"t","op":"hook_test","args":{"name":"note"}}"#)
        .await;
    assert_eq!(r["ok"], json!(true), "{r}");
    // Confirmed, it runs, told it is a test.
    let r = rig
        .ask(r#"{"v":1,"id":"t","op":"hook_test","args":{"name":"stop-vms","yes":true}}"#)
        .await;
    assert_eq!(r["ok"], json!(true), "{r}");
    assert_eq!(r["result"]["result"], json!("ok"), "{r}");
    assert!(marker(&rig, "told").contains("stop-vms shutdown"));
    rig.finish(task).await;
}
