//! Host sync inside the runner's early stage. The clock is paused
//! and the host is the fake one: power-off is a counter. The NUT clients
//! are stood in for by the notices the output would send (the output's
//! own counting is tested in `rupsd-output-nut`).

use super::*;
use crate::daemon::hostsync::HostSync;
use crate::daemon::runner::{CommitCtx, HookCall, HookPlan, StagedHooks};
use rupsd_types::request::PeerSync;
use rupsd_types::{Action, ActionError, BootTime, CheckResult};
use std::os::unix::fs::PermissionsExt;

/// One `shutdown` hook that takes `secs`.
struct Slow(u64);

impl Action for Slow {
    fn name(&self) -> &str {
        "slow"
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
        tokio::time::sleep(Duration::from_secs(self.0)).await;
        Ok(())
    }
}

/// The config's `shutdown` hooks: none, or one that takes `hook` seconds
/// under a budget of `budget`.
struct Hooks {
    budget: Duration,
    hook: Option<u64>,
    calls: Arc<Mutex<Vec<HookCall>>>,
}

impl StagedHooks for Hooks {
    fn budget(&self) -> Duration {
        self.budget
    }
    fn plan(&self, call: &HookCall) -> HookPlan {
        self.calls.lock().unwrap().push(call.clone());
        let actions = match self.hook {
            Some(s) if !call.dry_run => {
                vec![Arc::new(Slow(s)) as Arc<dyn crate::daemon::runner::DynAction>]
            }
            _ => Vec::new(),
        };
        HookPlan {
            actions,
            no_wait: call.no_wait,
        }
    }
}

struct Rig {
    cmd: mpsc::UnboundedSender<RunnerCmd>,
    cancel: CancellationToken,
    logind: FakeLogind,
    clock: Arc<dyn ClockSource>,
    written: Arc<Mutex<Option<CommitRecord>>>,
    calls: Arc<Mutex<Vec<HookCall>>>,
}

struct Setup {
    /// `outputs.nut.hostsync`, seconds.
    hostsync: u64,
    hook_budget: u64,
    hook: Option<u64>,
    seen: watch::Receiver<Option<PeerSync>>,
    clock: Option<Arc<dyn ClockSource>>,
}

fn rig(s: Setup) -> Rig {
    let (tx, mut rx) = mpsc::channel::<crate::state::CommitMsg>(16);
    let written: Arc<Mutex<Option<CommitRecord>>> = Arc::default();
    let w = written.clone();
    tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            if let crate::state::CommitMsg::Set(c) | crate::state::CommitMsg::Supersede(c) = m {
                *w.lock().unwrap() = c.state.commit.clone();
                let _ = c.ack.send(());
            }
        }
    });
    let logind = FakeLogind::default();
    let (events, _rx) = broadcast::channel(64);
    std::mem::forget(_rx);
    let clock: Arc<dyn ClockSource> = s
        .clock
        .unwrap_or_else(|| Arc::new(TokioClock::new(1_800_000_000)));
    let (_ptx, persist_rx) = watch::channel(PersistedState::new(BOOT));
    std::mem::forget(_ptx);
    let (to_loop, _lrx) = mpsc::unbounded_channel();
    std::mem::forget(_lrx);
    let calls: Arc<Mutex<Vec<HookCall>>> = Arc::default();
    let hooks = Arc::new(Hooks {
        budget: Duration::from_secs(s.hook_budget),
        hook: s.hook,
        calls: calls.clone(),
    });
    let staged = HostSync::wrap(hooks, Duration::from_secs(s.hostsync), s.seen);
    let runner = runner::Runner::new(
        PowerOffConfig {
            host_stop_time: Duration::from_secs(60),
            ..enabled_cfg()
        },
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
    )
    .with_staged(staged);
    let (cmd, cmd_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    tokio::spawn(runner.run(cmd_rx, cancel.clone()));
    Rig {
        cmd,
        cancel,
        logind,
        clock,
        written,
        calls,
    }
}

fn setup(hostsync: u64, seen: watch::Receiver<Option<PeerSync>>) -> Setup {
    Setup {
        hostsync,
        hook_budget: 0,
        hook: None,
        seen,
        clock: None,
    }
}

fn record(r: &Rig, age: Duration) -> CommitRecord {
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
                attempts: 0,
                done: false,
                last_error: None,
            },
        )]),
    }
}

fn commit(r: &Rig, record: CommitRecord, mode: CommitMode) {
    r.cmd
        .send(RunnerCmd::Commit {
            record,
            mode,
            reason: "t".into(),
            boot_id: BOOT.into(),
        })
        .unwrap();
}

fn sync(waiting: u32, seen: u32) -> Option<PeerSync> {
    Some(PeerSync { waiting, seen })
}

/// Let every ready task run without moving the clock.
async fn settle() {
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
}

/// Power-off was asked for exactly `secs` after `t0`: not before, and
/// not a tick later.
async fn power_off_at(r: &Rig, t0: tokio::time::Instant, secs: u64) {
    let at = t0 + Duration::from_secs(secs);
    if secs > 0 {
        tokio::time::sleep_until(at - Duration::from_millis(1)).await;
        settle().await;
        assert_eq!(r.logind.power_offs(), 0, "not before {secs} s");
        tokio::time::sleep_until(at).await;
    }
    settle().await;
    assert_eq!(r.logind.power_offs(), 1, "at {secs} s");
    assert_eq!(tokio::time::Instant::now(), at);
}

#[tokio::test(start_paused = true)]
async fn no_clients_means_no_wait() {
    let (tx, rx) = watch::channel(None);
    let r = rig(setup(15, rx));
    let t0 = tokio::time::Instant::now();
    commit(&r, record(&r, Duration::ZERO), CommitMode::Live);
    // The output's notice at the commit: nobody was logged in.
    tx.send_replace(sync(0, 0));
    power_off_at(&r, t0, 0).await;
    r.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn the_budget_is_hostsync_and_is_stored_in_the_record() {
    let (_tx, rx) = watch::channel(None);
    let r = rig(setup(15, rx));
    commit(&r, record(&r, Duration::ZERO), CommitMode::Live);
    settle().await;
    let Some(CommitRecord::Live { hook_budget_ms, .. }) = r.written.lock().unwrap().clone() else {
        panic!("no live record written");
    };
    assert_eq!(hook_budget_ms, Some(15_000));
    r.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn a_client_that_reads_fsd_at_3_s_powers_off_at_3_s() {
    let (tx, rx) = watch::channel(None);
    let r = rig(setup(15, rx));
    let t0 = tokio::time::Instant::now();
    commit(&r, record(&r, Duration::ZERO), CommitMode::Live);
    tx.send_replace(sync(1, 0));
    tokio::time::sleep(Duration::from_secs(3)).await;
    settle().await;
    assert_eq!(r.logind.power_offs(), 0, "still waiting at 3 s");
    tx.send_replace(sync(1, 1));
    settle().await;
    assert_eq!(r.logind.power_offs(), 1, "at 3 s");
    assert_eq!(tokio::time::Instant::now(), t0 + Duration::from_secs(3));
    r.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn hooks_that_take_longer_than_the_clients_are_waited_for() {
    let (tx, rx) = watch::channel(None);
    let r = rig(Setup {
        hook_budget: 10,
        hook: Some(5),
        ..setup(15, rx)
    });
    let t0 = tokio::time::Instant::now();
    commit(&r, record(&r, Duration::ZERO), CommitMode::Live);
    tx.send_replace(sync(1, 0));
    tokio::time::sleep(Duration::from_secs(3)).await;
    tx.send_replace(sync(1, 1));
    power_off_at(&r, t0, 5).await;
    r.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn a_client_that_never_reads_costs_exactly_hostsync() {
    let (tx, rx) = watch::channel(None);
    let r = rig(setup(15, rx));
    let t0 = tokio::time::Instant::now();
    commit(&r, record(&r, Duration::ZERO), CommitMode::Live);
    tx.send_replace(sync(2, 1));
    power_off_at(&r, t0, 15).await;
    r.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn no_notice_at_all_costs_exactly_hostsync() {
    let (_tx, rx) = watch::channel(None);
    let r = rig(setup(15, rx));
    let t0 = tokio::time::Instant::now();
    commit(&r, record(&r, Duration::ZERO), CommitMode::Live);
    power_off_at(&r, t0, 15).await;
    r.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn a_larger_hook_budget_does_not_stretch_host_sync() {
    // The hooks may take 30 s; a client that never reads still costs
    // hostsync only, once the hook is done.
    let (tx, rx) = watch::channel(None);
    let r = rig(Setup {
        hook_budget: 30,
        hook: Some(1),
        ..setup(15, rx)
    });
    let t0 = tokio::time::Instant::now();
    commit(&r, record(&r, Duration::ZERO), CommitMode::Live);
    tx.send_replace(sync(1, 0));
    power_off_at(&r, t0, 15).await;
    r.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn a_restart_mid_wait_gets_the_remaining_budget_only() {
    let (tx, rx) = watch::channel(None);
    let r = rig(setup(15, rx));
    let t0 = tokio::time::Instant::now();
    commit(&r, record(&r, Duration::ZERO), CommitMode::Live);
    tx.send_replace(sync(1, 0));
    tokio::time::sleep(Duration::from_secs(5)).await;
    let rec = r.written.lock().unwrap().clone().expect("record written");
    r.cancel.cancel();
    assert_eq!(r.logind.power_offs(), 0);
    // The same boot, a new daemon: a client that never reads again. The
    // config now says 60 s; the record's 15 s counts.
    let (_tx2, rx2) = watch::channel(sync(1, 0));
    let r2 = rig(Setup {
        clock: Some(r.clock.clone()),
        ..setup(60, rx2)
    });
    commit(&r2, rec, CommitMode::Live);
    power_off_at(&r2, t0, 15).await;
    r2.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn no_wait_cases_power_off_at_once() {
    let cases = [
        ("device low battery or comms loss", true, None),
        (
            "runtime below host_stop_time plus the budget",
            false,
            Some(74),
        ),
    ];
    for (what, device_critical, runtime) in cases {
        let (_tx, rx) = watch::channel(sync(1, 0));
        let r = rig(setup(15, rx));
        r.cmd
            .send(RunnerCmd::CommitCtx(CommitCtx {
                device_critical,
                runtime: runtime.map(Duration::from_secs),
                ..CommitCtx::default()
            }))
            .unwrap();
        let t0 = tokio::time::Instant::now();
        commit(&r, record(&r, Duration::ZERO), CommitMode::Live);
        settle().await;
        assert_eq!(r.logind.power_offs(), 1, "{what}");
        assert_eq!(tokio::time::Instant::now(), t0, "{what}");
        r.cancel.cancel();
    }
}

#[tokio::test(start_paused = true)]
async fn runtime_above_host_stop_time_plus_hostsync_waits() {
    // 60 s host_stop_time plus 15 s of host sync: 75 s of runtime is enough.
    let (_tx, rx) = watch::channel(sync(1, 0));
    let r = rig(setup(15, rx));
    r.cmd
        .send(RunnerCmd::CommitCtx(CommitCtx {
            runtime: Some(Duration::from_secs(75)),
            ..CommitCtx::default()
        }))
        .unwrap();
    let t0 = tokio::time::Instant::now();
    commit(&r, record(&r, Duration::ZERO), CommitMode::Live);
    power_off_at(&r, t0, 15).await;
    r.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn a_dry_run_commit_plans_no_host_sync() {
    let (_tx, rx) = watch::channel(sync(1, 0));
    let hooks = Arc::new(Hooks {
        budget: Duration::ZERO,
        hook: None,
        calls: Arc::default(),
    });
    let staged = HostSync::wrap(hooks, Duration::from_secs(15), rx);
    let call = |dry_run| HookCall {
        key: "k".into(),
        reason: "t".into(),
        dry_run,
        no_wait: false,
        remaining: Duration::from_secs(15),
        ctx: CommitCtx::default(),
    };
    assert!(staged.plan(&call(true)).actions.is_empty(), "dry-run");
    assert_eq!(staged.plan(&call(false)).actions.len(), 1, "live");
}

#[tokio::test(start_paused = true)]
async fn a_dry_run_commit_waits_for_nothing() {
    let (_tx, rx) = watch::channel(sync(1, 0));
    let r = rig(setup(15, rx));
    commit(&r, record(&r, Duration::ZERO), CommitMode::DryRun);
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!(r.logind.power_offs(), 0, "dry-run never powers off");
    assert!(
        r.calls.lock().unwrap().iter().all(|c| c.dry_run),
        "planned as a dry run"
    );
    r.cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn hostsync_zero_turns_it_off() {
    let (_tx, rx) = watch::channel(sync(1, 0));
    let hooks: Arc<dyn StagedHooks> = Arc::new(Hooks {
        budget: Duration::ZERO,
        hook: None,
        calls: Arc::default(),
    });
    let staged = HostSync::wrap(hooks.clone(), Duration::ZERO, rx.clone());
    assert!(Arc::ptr_eq(&staged, &hooks), "not wrapped");
    let r = rig(setup(0, rx));
    let t0 = tokio::time::Instant::now();
    commit(&r, record(&r, Duration::ZERO), CommitMode::Live);
    power_off_at(&r, t0, 0).await;
    assert!(r.calls.lock().unwrap().is_empty(), "no budget, no plan");
    r.cancel.cancel();
}

#[test]
fn the_payload_entry_says_who_is_waited_for() {
    let at = Rfc3339("2026-12-10T10:00:00Z".into());
    let e = crate::daemon::hostsync::entry(
        PeerSync {
            waiting: 3,
            seen: 1,
        },
        at.clone(),
    );
    assert_eq!(&*e.name, "hostsync");
    assert_eq!(e.stage, Stage::PreShutdown);
    assert!(!e.check.ok);
    assert_eq!(
        e.check.detail,
        "waiting for 3 NUT clients to read FSD; 1 has read it or left"
    );
    assert_eq!(e.check.checked_at, at);
    let done = crate::daemon::hostsync::entry(
        PeerSync {
            waiting: 2,
            seen: 2,
        },
        at,
    );
    assert!(done.check.ok);
    assert_eq!(done.check.detail, "all 2 NUT clients have read FSD or left");
}

// ---- the daemon wired end to end -------------------------------------

/// A NUT client on 127.0.0.1: one line out, one line back.
struct NutClient {
    r: tokio::io::Lines<BufReader<tokio::net::tcp::OwnedReadHalf>>,
    w: tokio::net::tcp::OwnedWriteHalf,
}

impl NutClient {
    async fn connect(port: u16) -> NutClient {
        for _ in 0..200 {
            if let Ok(s) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                let (r, w) = s.into_split();
                return NutClient {
                    r: BufReader::new(r).lines(),
                    w,
                };
            }
            std::thread::sleep(Duration::from_millis(5));
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the NUT server never listened on {port}");
    }

    async fn one(&mut self, line: &str) -> String {
        self.w
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        self.r.next_line().await.unwrap().unwrap()
    }
}

/// The real wiring: the NUT output sees `FSD` read, its count reaches
/// the policy loop, the watch moves and the runner stops waiting. Broken
/// anywhere, every live commit would wait the whole `hostsync`.
#[tokio::test(start_paused = true)]
async fn a_client_that_reads_fsd_ends_the_daemons_wait_early() {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut rig = super::Rig::new("hs-wired", None);
    let pass = rig.dir.path().join("nut.pass");
    std::fs::write(&pass, "s3cret\n").unwrap();
    std::fs::set_permissions(&pass, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(
        rig.dir.path().join("config/rupsd.yaml"),
        format!(
            "{ENABLED}outputs:\n  nut:\n    enabled: true\n    listen: 127.0.0.1:{port}\n    hostsync: 120s\n    users:\n      mon:\n        password_file: {}\n",
            pass.display()
        ),
    )
    .unwrap();
    let task = rig.start(FakeHost::new());
    rig.until(EventName::ActionCheckPassed, 20).await;
    let mut c = NutClient::connect(port).await;
    assert_eq!(c.one("USERNAME mon").await, "OK");
    assert_eq!(c.one("PASSWORD s3cret").await, "OK");
    assert_eq!(c.one("LOGIN ups").await, "OK");
    rig.advance(2).await;
    let r = rig
        .ask(r#"{"v":1,"id":"s","op":"shutdown","args":{"reason":"test"}}"#)
        .await;
    assert_eq!(r["ok"], json!(true), "{r}");
    let done = rig.until(EventName::ShutdownCommitted, 20).await;
    assert_eq!(payload(&done, "mode"), &json!("live"));
    // Until the client reads FSD the daemon waits: a wait that ends
    // by itself proves nothing about the wiring.
    rig.advance(10).await;
    assert_eq!(rig.logind.power_offs(), 0, "did not wait for the client");
    let t0 = tokio::time::Instant::now();
    let mut status = String::new();
    for _ in 0..50 {
        status = c.one("GET VAR ups ups.status").await;
        if status.contains("FSD") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(status.contains("FSD"), "{status}");
    for _ in 0..30 {
        if rig.logind.power_offs() > 0 {
            break;
        }
        rig.advance(1).await;
    }
    assert_eq!(rig.logind.power_offs(), 1, "still waiting on host sync");
    let waited = tokio::time::Instant::now() - t0;
    assert!(waited < Duration::from_secs(30), "{waited:?}");
    let st = rig.status().await;
    let actions = &st["result"]["policy"]["actions"];
    let hs = actions
        .as_array()
        .into_iter()
        .flatten()
        .find(|a| a["name"] == "hostsync")
        .unwrap_or_else(|| panic!("no hostsync entry in {actions}"));
    assert_eq!(
        hs["check"]["detail"],
        json!("all 1 NUT clients have read FSD or left")
    );
    rig.finish(task).await;
}
