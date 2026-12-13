//! `shutdown_pending` and `shutdown_cancelled` through the scheduler,
//! with real processes. The events are the ones the policy loop sends;
//! `dry_run` in `shutdown_pending` is the mode the countdown started in.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rupsd_types::{
    Comms, Event, EventName, PersistedStaged, PolicyState, Power, Rfc3339, SourceState,
};
use serde_json::Value;
use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::daemon::hooks::{Inputs, Scheduler};
use crate::daemon::policy::RunnerMsg;
use crate::daemon::{ClockSource, Events, TokioClock};

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Tmp {
        let p = std::env::temp_dir().join(format!("rupsd-stsched-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
    /// A hook script that appends a line `<name> <RUPSD_DRY_RUN>` to `runs`.
    fn marker(&self, name: &str) -> String {
        let p = self.0.join(format!("{name}.sh"));
        std::fs::write(
            &p,
            format!(
                "echo \"{name} $RUPSD_DRY_RUN $RUPSD_REASON\" >> {}/runs\n",
                self.0.display()
            ),
        )
        .unwrap();
        p.display().to_string()
    }
    fn runs(&self) -> Vec<String> {
        std::fs::read_to_string(self.0.join("runs"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn hook(name: &str, trigger: HookTrigger, script: &str, rehearse: bool) -> HookDef {
    HookDef {
        name: name.into(),
        trigger,
        argv: vec!["/bin/sh".into(), script.into()],
        http: None,
        unit: None,
        timeout: Duration::from_secs(5),
        enabled: true,
        device: None,
        after: None,
        rehearse,
    }
}

fn at() -> Rfc3339 {
    Rfc3339("2026-12-10T10:00:00Z".into())
}

fn pending(dry_run: bool) -> Event {
    let mut e = events::shutdown_pending(&at(), "ups: charge", &["ups"], Duration::ZERO, &at());
    e.payload.insert("dry_run".into(), Value::Bool(dry_run));
    e
}

fn cancelled() -> Event {
    events::shutdown_cancelled(&at(), "ups: charge", Duration::from_secs(4))
}

fn committed() -> Event {
    events::shutdown_committed(&at(), "ups: charge", "boot", rupsd_policy::CommitMode::Live)
}

struct Rig {
    events: broadcast::Sender<Event>,
    policy: watch::Sender<PolicyState>,
    actions: mpsc::UnboundedReceiver<RunnerMsg>,
    log: StagedLog,
    clock: Arc<dyn ClockSource>,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

fn state(power: Power) -> PolicyState {
    PolicyState {
        sources: vec![SourceState {
            name: "ups".into(),
            power_value: 1,
            critical: false,
            last_power: power,
            on_battery_since: None,
            comms: Comms::Ok,
            inactive_thresholds: vec![],
            hold: None,
        }],
        min_supplies: 1,
        countdown: None,
        commit: None,
        actions: Vec::new(),
        health: BTreeMap::new(),
        hooks: Vec::new(),
        armed: false,
    }
}

impl Rig {
    fn start(hooks: Vec<HookDef>) -> Rig {
        Rig::restart(
            hooks,
            PersistedStaged::default(),
            Arc::new(TokioClock::new(1_800_000_000)),
        )
    }

    /// A scheduler on `clock` with what an earlier one left behind.
    fn restart(hooks: Vec<HookDef>, kept: PersistedStaged, clock: Arc<dyn ClockSource>) -> Rig {
        Rig::restart_in(
            hooks,
            kept,
            clock,
            Duration::from_secs(10),
            Duration::from_secs(15),
        )
    }

    /// `restart`, with the engine's settle and stale times.
    fn restart_in(
        hooks: Vec<HookDef>,
        kept: PersistedStaged,
        clock: Arc<dyn ClockSource>,
        settle: Duration,
        stale_after: Duration,
    ) -> Rig {
        let (live_tx, live_rx) = watch::channel(Arc::new(Live {
            node: "rack1".into(),
            hooks,
            stale_after,
            settle,
            devices: BTreeSet::new(),
        }));
        std::mem::forget(live_tx);
        let (events, _) = broadcast::channel(64);
        let (_views, views_rx) = watch::channel(Vec::new());
        std::mem::forget(_views);
        let (policy, policy_rx) = watch::channel(state(Power::OnBattery));
        let (_tests, tests_rx) = mpsc::channel(1);
        std::mem::forget(_tests);
        let (health, _health_rx) = watch::channel(BTreeMap::new());
        std::mem::forget(_health_rx);
        let (actions_tx, actions_rx) = mpsc::unbounded_channel();
        let (log, log_rx) = StagedLog::new(kept);
        std::mem::forget(log_rx);
        let mut sched = Scheduler::new(
            Inputs {
                live: live_rx,
                events: events.subscribe(),
                views: views_rx,
                policy: policy_rx,
                tests: tests_rx,
                health,
            },
            Events {
                tx: events.clone(),
                clock: clock.clone(),
            },
            clock.clone(),
        )
        .with_staged(log.clone(), actions_tx);
        sched.grace = Duration::from_millis(200);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(sched.run(cancel.clone()));
        Rig {
            events,
            policy,
            actions: actions_rx,
            log,
            clock,
            cancel,
            task,
        }
    }

    fn send(&self, e: Event) {
        self.events.send(e).unwrap();
    }

    async fn stop(self) -> PersistedStaged {
        self.cancel.cancel();
        tokio::time::timeout(PATIENCE, self.task)
            .await
            .expect("the scheduler did not stop")
            .unwrap();
        self.log.snapshot()
    }
}

/// How long a test waits for a hook process. A busy machine can take
/// seconds; the deadline only bounds a test that would otherwise hang.
const PATIENCE: Duration = Duration::from_secs(30);

async fn until(what: &str, mut f: impl FnMut() -> bool) {
    let end = std::time::Instant::now() + PATIENCE;
    while !f() {
        assert!(
            std::time::Instant::now() < end,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Waits for `n` more `hook_finished` events on `seen`. A hook's line is
/// in the file before the scheduler has its report, and what the report
/// settles (a cancelled countdown is forgotten) comes after.
async fn finished(seen: &mut broadcast::Receiver<Event>, mut n: usize) {
    tokio::time::timeout(PATIENCE, async {
        while n > 0 {
            match seen.recv().await {
                Ok(e) if e.name == EventName::HookFinished => n -= 1,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => panic!("events closed"),
            }
        }
    })
    .await
    .expect("the runs did not finish");
}

/// Give a hook that must not run the time to run.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(400)).await;
}

#[tokio::test]
async fn a_live_countdown_runs_its_pending_hook_once_and_is_remembered() {
    let t = Tmp::new("live");
    let rig = Rig::start(vec![
        hook(
            "warn",
            HookTrigger::ShutdownPending,
            &t.marker("warn"),
            false,
        ),
        hook("other", HookTrigger::OnBattery, &t.marker("other"), false),
    ]);
    rig.send(pending(false));
    until("the hook", || t.runs().len() == 1).await;
    assert_eq!(t.runs(), ["warn 0 ups: charge"]);
    let st = rig.log.snapshot();
    let c = st.countdown.expect("the countdown has an identity");
    assert!(!c.dry_run);
    assert_eq!(c.reason, "ups: charge");
    assert_eq!(st.runs.len(), 1);
    assert_eq!(st.runs[0].key, c.id);
    until("it is finished", || {
        rig.log.snapshot().runs[0].result.as_deref() == Some("ok")
    })
    .await;
    rig.stop().await;
}

#[tokio::test]
async fn staged_hooks_are_published_as_action_entries() {
    let t = Tmp::new("entries");
    let mut rig = Rig::start(vec![
        hook(
            "warn",
            HookTrigger::ShutdownPending,
            &t.marker("warn"),
            false,
        ),
        hook("vms", HookTrigger::Shutdown, &t.marker("vms"), false),
        hook("other", HookTrigger::OnBattery, &t.marker("other"), false),
    ]);
    let mut seen = Vec::new();
    let end = std::time::Instant::now() + PATIENCE;
    while seen.is_empty() && std::time::Instant::now() < end {
        while let Ok(RunnerMsg::HookActions(v)) = rig.actions.try_recv() {
            seen = v;
        }
        if seen.is_empty() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    let names: Vec<&str> = seen.iter().map(|a| &*a.name).collect();
    assert_eq!(
        names,
        ["hook:warn", "hook:vms"],
        "only staged hooks are entries"
    );
    rig.stop().await;
}

#[tokio::test]
async fn a_dry_run_countdown_runs_only_what_rehearses_and_says_so() {
    let t = Tmp::new("dry");
    let rig = Rig::start(vec![
        hook(
            "plain",
            HookTrigger::ShutdownPending,
            &t.marker("plain"),
            false,
        ),
        hook(
            "rehearse",
            HookTrigger::ShutdownPending,
            &t.marker("rehearse"),
            true,
        ),
        hook(
            "cancel",
            HookTrigger::ShutdownCancelled,
            &t.marker("cancel"),
            false,
        ),
    ]);
    rig.send(pending(true));
    until("the rehearsal", || !t.runs().is_empty()).await;
    settle().await;
    assert_eq!(t.runs(), ["rehearse 1 ups: charge"]);
    // Its cancel is in the mode the countdown started in: dry-run.
    rig.send(cancelled());
    settle().await;
    assert_eq!(t.runs().len(), 1, "{:?}", t.runs());
    rig.stop().await;
}

#[tokio::test]
async fn cancelled_then_pending_when_the_check_passes_mid_countdown() {
    let t = Tmp::new("flip");
    let rig = Rig::start(vec![
        hook(
            "warn",
            HookTrigger::ShutdownPending,
            &t.marker("warn"),
            true,
        ),
        hook(
            "cancel",
            HookTrigger::ShutdownCancelled,
            &t.marker("cancel"),
            true,
        ),
    ]);
    let mut seen = rig.events.subscribe();
    // A dry-run countdown, then the policy ends it and starts a live one.
    rig.send(pending(true));
    until("the dry pending", || t.runs().len() == 1).await;
    rig.send(cancelled());
    until("the dry cancel", || t.runs().len() == 2).await;
    rig.send(pending(false));
    until("the live pending", || t.runs().len() == 3).await;
    assert_eq!(
        t.runs(),
        [
            "warn 1 ups: charge",
            "cancel 1 ups: charge",
            "warn 0 ups: charge"
        ]
    );
    // The live one is cancelled in live mode.
    rig.send(cancelled());
    until("the live cancel", || t.runs().len() == 4).await;
    assert_eq!(t.runs()[3], "cancel 0 ups: charge");
    finished(&mut seen, 4).await;
    let st = rig.stop().await;
    assert!(st.countdown.is_none(), "a cancelled countdown is over");
}

#[tokio::test]
async fn pending_then_commit_and_then_a_new_outage_each_fire_once() {
    let t = Tmp::new("commit");
    let rig = Rig::start(vec![hook(
        "warn",
        HookTrigger::ShutdownPending,
        &t.marker("warn"),
        false,
    )]);
    rig.send(pending(false));
    until("the first", || t.runs().len() == 1).await;
    let first = rig.log.snapshot().countdown.unwrap().id;
    rig.send(committed());
    until("the countdown ends", || {
        rig.log.snapshot().countdown.is_none()
    })
    .await;
    // A dry-run commit can be followed by another outage.
    tokio::time::sleep(Duration::from_millis(30)).await;
    rig.send(pending(false));
    until("the second", || t.runs().len() == 2).await;
    assert_ne!(rig.log.snapshot().countdown.unwrap().id, first);
    rig.stop().await;
}

#[tokio::test]
async fn a_restart_in_the_same_boot_does_not_fire_a_finished_hook_again() {
    let t = Tmp::new("restart");
    let hooks = || {
        vec![
            hook(
                "warn",
                HookTrigger::ShutdownPending,
                &t.marker("warn"),
                false,
            ),
            hook(
                "late",
                HookTrigger::ShutdownPending,
                &t.marker("late"),
                false,
            ),
        ]
    };
    let rig = Rig::start(hooks());
    let clock = rig.clock.clone();
    rig.send(pending(false));
    until("both", || t.runs().len() == 2).await;
    until("both finished", || {
        rig.log
            .snapshot()
            .runs
            .iter()
            .all(|r| r.result.as_deref() == Some("ok"))
    })
    .await;
    let mut kept = rig.stop().await;
    // `late` had only started when the daemon went down.
    for r in &mut kept.runs {
        if r.hook == "late" {
            r.result = None;
        }
    }
    let rig = Rig::restart(hooks(), kept.clone(), clock);
    rig.send(pending(false));
    until("the started one runs again", || t.runs().len() == 3).await;
    settle().await;
    assert_eq!(
        t.runs().iter().filter(|r| r.starts_with("warn")).count(),
        1,
        "{:?}",
        t.runs()
    );
    assert_eq!(t.runs().iter().filter(|r| r.starts_with("late")).count(), 2);
    assert_eq!(
        rig.log.snapshot().countdown.unwrap().id,
        kept.countdown.unwrap().id,
        "the same countdown"
    );
    rig.stop().await;
}

fn pair(hooks: &Tmp) -> Vec<HookDef> {
    vec![
        hook(
            "warn",
            HookTrigger::ShutdownPending,
            &hooks.marker("warn"),
            false,
        ),
        hook(
            "cancel",
            HookTrigger::ShutdownCancelled,
            &hooks.marker("cancel"),
            false,
        ),
    ]
}

/// A countdown that ran its pending hooks, then the daemon went down.
async fn left_behind(t: &Tmp) -> (PersistedStaged, Arc<dyn ClockSource>) {
    let rig = Rig::start(pair(t));
    let clock = rig.clock.clone();
    rig.send(pending(false));
    until("it ran", || t.runs().len() == 1).await;
    until("it finished", || {
        rig.log.snapshot().runs[0].result.is_some()
    })
    .await;
    (rig.stop().await, clock)
}

/// Replaces the test that pinned a silent drop: a countdown that ended
/// while the daemon was down still owes its `shutdown_cancelled` hooks.
#[tokio::test]
async fn a_restored_countdown_whose_supply_came_back_runs_its_cancelled_hooks_once() {
    let t = Tmp::new("retire");
    let (kept, clock) = left_behind(&t).await;
    let rig = Rig::restart(pair(&t), kept, clock);
    // The mains came back while the daemon was down.
    rig.policy.send_replace(state(Power::OnLine));
    until("the cancelled hook", || t.runs().len() == 2).await;
    until("the countdown is retired", || {
        rig.log.snapshot().countdown.is_none()
    })
    .await;
    settle().await;
    assert_eq!(t.runs(), ["warn 0 ups: charge", "cancel 0 ups: charge"]);
    // The next outage is a new countdown: its pending hook runs again.
    rig.send(pending(false));
    until("the next outage's hook", || t.runs().len() == 3).await;
    assert_eq!(t.runs()[2], "warn 0 ups: charge");
    rig.stop().await;
}

#[tokio::test]
async fn one_dead_ups_does_not_keep_a_restored_countdown_alive() {
    let t = Tmp::new("dead");
    let (kept, clock) = left_behind(&t).await;
    let rig = Rig::restart(pair(&t), kept, clock);
    let mut st = state(Power::OnLine);
    let mut dead = st.sources[0].clone();
    dead.name = "dead".into();
    dead.critical = true;
    dead.last_power = Power::Unknown;
    dead.comms = Comms::Lost;
    st.sources.push(dead);
    rig.policy.send_replace(st);
    until("the cancelled hook", || t.runs().len() == 2).await;
    until("retired", || rig.log.snapshot().countdown.is_none()).await;
    rig.stop().await;
}

#[tokio::test]
async fn a_restored_countdown_is_kept_while_the_engine_counts_and_reused_once() {
    let t = Tmp::new("kept");
    let (kept, clock) = left_behind(&t).await;
    let id = kept.countdown.clone().unwrap().id;
    let rig = Rig::restart(pair(&t), kept, clock);
    let mut st = state(Power::OnBattery);
    st.countdown = Some(rupsd_types::Countdown {
        reason: "ups: charge".into(),
        ends_at: rig.clock.boot_now(),
    });
    rig.policy.send_replace(st);
    settle().await;
    assert_eq!(rig.log.snapshot().countdown.unwrap().id, id);
    rig.send(pending(false));
    settle().await;
    assert_eq!(t.runs().len(), 1, "finished before the restart: not again");
    // A second countdown of this run is a new one.
    rig.send(cancelled());
    until("the cancel", || t.runs().len() == 2).await;
    rig.send(pending(false));
    until("a new countdown", || t.runs().len() == 3).await;
    assert_ne!(rig.log.snapshot().countdown.unwrap().id, id);
    rig.stop().await;
}

/// After a restart the daemon may count down in dry-run again before the
/// check passes and the gate opens. The live countdown it had is the same
/// outage: its identity stays, and its hooks do not run a second time.
#[tokio::test]
async fn a_restart_that_resumes_in_dry_run_before_the_gate_keeps_the_live_identity() {
    let t = Tmp::new("gate");
    let (kept, clock) = left_behind(&t).await;
    let id = kept.countdown.clone().unwrap().id;
    let rig = Rig::restart(pair(&t), kept, clock);
    let mut st = state(Power::OnBattery);
    st.countdown = Some(rupsd_types::Countdown {
        reason: "ups: charge".into(),
        ends_at: rig.clock.boot_now(),
    });
    rig.policy.send_replace(st);
    rig.send(pending(true));
    settle().await;
    rig.send(cancelled());
    settle().await;
    rig.send(pending(false));
    settle().await;
    assert_eq!(
        t.runs(),
        ["warn 0 ups: charge"],
        "nothing ran a second time"
    );
    assert_eq!(rig.log.snapshot().countdown.unwrap().id, id);
    rig.stop().await;
}

/// A later outage never inherits an earlier countdown that was left
/// open (its cancel and commit events were missed): it is a new one.
#[tokio::test]
async fn a_pending_after_a_missed_end_is_a_new_countdown() {
    let t = Tmp::new("stale");
    let rig = Rig::start(pair(&t));
    rig.send(pending(false));
    until("the first", || t.runs().len() == 1).await;
    let first = rig.log.snapshot().countdown.unwrap().id;
    tokio::time::sleep(Duration::from_millis(5)).await;
    rig.send(pending(false));
    until("the second", || {
        t.runs().iter().filter(|r| r.starts_with("warn")).count() == 2
    })
    .await;
    assert_ne!(rig.log.snapshot().countdown.unwrap().id, first);
    // The first one was ended on the way: its cancelled hook ran once.
    until("its cancel", || {
        t.runs().iter().any(|r| r.starts_with("cancel"))
    })
    .await;
    rig.stop().await;
}

/// No device for a long while after a restart is no evidence of supply:
/// the cancelled hooks (VMs start) wait for a source that is supplied.
#[tokio::test]
async fn no_sources_is_not_supply_back() {
    let t = Tmp::new("nosrc");
    let (kept, clock) = left_behind(&t).await;
    let id = kept.countdown.clone().unwrap().id;
    // Far longer than settle plus stale_after pass with no source.
    let rig = Rig::restart_in(
        pair(&t),
        kept,
        clock,
        Duration::from_millis(100),
        Duration::from_millis(100),
    );
    let mut st = state(Power::OnLine);
    st.sources.clear();
    rig.policy.send_replace(st);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(t.runs(), ["warn 0 ups: charge"], "no cancelled hook");
    assert_eq!(rig.log.snapshot().countdown.unwrap().id, id);
    // The device joins on battery and the engine counts down: the same one.
    let mut st = state(Power::OnBattery);
    st.countdown = Some(rupsd_types::Countdown {
        reason: "ups: charge".into(),
        ends_at: rig.clock.boot_now(),
    });
    rig.policy.send_replace(st);
    rig.send(pending(false));
    settle().await;
    assert_eq!(t.runs().len(), 1, "pending hooks are not run again");
    assert_eq!(rig.log.snapshot().countdown.unwrap().id, id);
    // It joins on line: now there is evidence, and the cancelled hook runs once.
    rig.policy.send_replace(state(Power::OnLine));
    until("the cancelled hook", || t.runs().len() == 2).await;
    settle().await;
    assert_eq!(t.runs()[1], "cancel 0 ups: charge");
    assert_eq!(t.runs().len(), 2);
    rig.stop().await;
}

/// The policy snapshot can be older than the `shutdown_pending` event
/// (events go out before the snapshot is published). Reconcile waits
/// for a snapshot made after the event.
#[tokio::test]
async fn reconcile_does_not_trust_a_snapshot_older_than_the_pending_event() {
    let t = Tmp::new("race");
    let rig = Rig::start(pair(&t));
    // The old snapshot: supplied, no countdown (a critical source that is
    // still on line, as with a forced shutdown).
    rig.policy.send_replace(state(Power::OnLine));
    rig.send(pending(false));
    until("pending", || t.runs().len() == 1).await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(
        t.runs(),
        ["warn 0 ups: charge"],
        "cancelled fired on a stale snapshot"
    );
    // The snapshot made after the event shows the countdown.
    let mut st = state(Power::OnLine);
    st.countdown = Some(rupsd_types::Countdown {
        reason: "ups: charge".into(),
        ends_at: rig.clock.boot_now(),
    });
    rig.policy.send_replace(st);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(t.runs().len(), 1);
    // A later snapshot without it is the evidence it ended.
    rig.policy.send_replace(state(Power::OnLine));
    until("cancelled", || t.runs().len() == 2).await;
    rig.stop().await;
}

#[tokio::test]
async fn a_commit_that_resumed_ends_the_restored_countdown_without_a_cancel() {
    let t = Tmp::new("resumed");
    let (kept, clock) = left_behind(&t).await;
    let rig = Rig::restart(pair(&t), kept, clock);
    let mut st = state(Power::OnBattery);
    st.commit = Some(rupsd_types::CommitRecord::DryRun {
        boot_id: "b".into(),
        reason: "r".into(),
        committed_at: at(),
    });
    rig.policy.send_replace(st);
    until("retired", || rig.log.snapshot().countdown.is_none()).await;
    settle().await;
    assert_eq!(t.runs().len(), 1, "no cancelled hook for a commit");
    rig.stop().await;
}

#[tokio::test]
async fn a_cancel_event_that_was_missed_is_made_up_from_the_policy_state() {
    let t = Tmp::new("missed");
    let rig = Rig::start(pair(&t));
    rig.send(pending(false));
    until("pending", || t.runs().len() == 1).await;
    // No `shutdown_cancelled` reaches the scheduler: only the state shows
    // that the supply is back and the countdown gone.
    rig.policy.send_replace(state(Power::OnLine));
    until("the cancelled hook", || t.runs().len() == 2).await;
    // The event that was missed arrives after all: nothing runs twice.
    rig.send(cancelled());
    settle().await;
    assert_eq!(t.runs().len(), 2, "{:?}", t.runs());
    rig.stop().await;
}

#[tokio::test]
async fn a_cancelled_hook_cut_short_by_a_restart_runs_again_once() {
    let t = Tmp::new("cut");
    let rig = Rig::start(pair(&t));
    let clock = rig.clock.clone();
    rig.send(pending(false));
    until("pending", || t.runs().len() == 1).await;
    until("finished", || rig.log.snapshot().runs[0].result.is_some()).await;
    let c0 = rig.log.snapshot().countdown.unwrap();
    rig.send(cancelled());
    until("cancelled ran", || t.runs().len() == 2).await;
    let mut kept = rig.stop().await;
    // The daemon went down before the cancelled hook reported.
    kept.countdown = Some(rupsd_types::PersistedCountdown {
        cancelled: true,
        ..c0
    });
    for r in &mut kept.runs {
        if r.hook == "cancel" {
            r.result = None;
        }
    }
    let rig = Rig::restart(pair(&t), kept, clock);
    until("it runs again", || t.runs().len() == 3).await;
    until("and is forgotten", || {
        rig.log.snapshot().countdown.is_none()
    })
    .await;
    settle().await;
    assert_eq!(t.runs().len(), 3, "{:?}", t.runs());
    // Finished ones are not run again by a further restart.
    let kept = rig.stop().await;
    assert!(kept.countdown.is_none());
}

#[tokio::test]
async fn a_staged_hook_that_fails_or_cannot_start_never_blocks_the_scheduler() {
    let t = Tmp::new("fail");
    let mut gone = hook("gone", HookTrigger::ShutdownPending, "/x", false);
    gone.argv = vec![format!("{}/nope", t.path().display())];
    let bad = t.path().join("bad.sh");
    std::fs::write(&bad, "exit 9\n").unwrap();
    let rig = Rig::start(vec![
        gone,
        hook(
            "bad",
            HookTrigger::ShutdownPending,
            &bad.display().to_string(),
            false,
        ),
        hook(
            "warn",
            HookTrigger::ShutdownPending,
            &t.marker("warn"),
            false,
        ),
    ]);
    rig.send(pending(false));
    until("the good one still ran", || t.runs().len() == 1).await;
    until("all three are recorded", || {
        rig.log
            .snapshot()
            .runs
            .iter()
            .filter(|r| r.result.is_some())
            .count()
            == 3
    })
    .await;
    rig.stop().await;
}
