//! The `shutdown` hooks as the runner gets them, with real processes (a
//! test script that writes files). Power-off is not involved here.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use rupsd_types::{BootTime, Event, EventName};
use tokio::sync::broadcast;

use super::*;
use crate::daemon::TokioClock;
use crate::daemon::runner::CommitCtx;

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Tmp {
        let p = std::env::temp_dir().join(format!("rupsd-staged-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn script(&self, name: &str, body: &str) -> String {
        let p = self.0.join(name);
        std::fs::write(&p, format!("{body}\n")).unwrap();
        p.display().to_string()
    }
    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.0.join(name)).unwrap_or_default()
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn def(name: &str, trigger: HookTrigger, script: &str) -> HookDef {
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
        rehearse: false,
    }
}

struct Rig {
    staged: HookStaged,
    log: StagedLog,
    events: broadcast::Receiver<Event>,
}

fn rig(hooks: Vec<HookDef>) -> Rig {
    let (tx, live) = watch::channel(Arc::new(Live {
        node: "rack1".into(),
        hooks,
        stale_after: Duration::from_secs(15),
        settle: Duration::from_secs(10),
        devices: BTreeSet::new(),
    }));
    std::mem::forget(tx);
    let (log, rx) = StagedLog::new(PersistedStaged::default());
    std::mem::forget(rx);
    let (events, events_rx) = broadcast::channel(64);
    let clock: Arc<dyn ClockSource> = Arc::new(TokioClock::new(1_800_000_000));
    let mut staged = HookStaged::new(
        live,
        log.clone(),
        Events {
            tx: events,
            clock: clock.clone(),
        },
        clock,
    );
    staged.grace = Duration::from_millis(200);
    Rig {
        staged,
        log,
        events: events_rx,
    }
}

fn call(key: &str, dry_run: bool) -> HookCall {
    HookCall {
        key: key.into(),
        reason: "r".into(),
        dry_run,
        no_wait: false,
        remaining: Duration::from_secs(10),
        ctx: CommitCtx::default(),
    }
}

async fn run_all(plan: HookPlan) -> Vec<Result<(), ActionError>> {
    let mut out = Vec::new();
    for a in plan.actions {
        out.push(a.run_owned(BootTime(Duration::ZERO)).await);
    }
    out
}

#[test]
fn the_budget_is_the_longest_timeout_of_the_enabled_shutdown_hooks() {
    let mut a = def("a", HookTrigger::Shutdown, "/x");
    a.timeout = Duration::from_secs(20);
    let mut b = def("b", HookTrigger::Shutdown, "/x");
    b.timeout = Duration::from_secs(30);
    let mut off = def("off", HookTrigger::Shutdown, "/x");
    off.timeout = Duration::from_secs(60);
    off.enabled = false;
    let mut pending = def("pending", HookTrigger::ShutdownPending, "/x");
    pending.timeout = Duration::from_secs(60);
    assert_eq!(
        rig(vec![a.clone(), b, off, pending.clone()])
            .staged
            .budget(),
        Duration::from_secs(30)
    );
    assert_eq!(rig(vec![pending]).staged.budget(), Duration::ZERO);
    assert_eq!(rig(vec![]).staged.budget(), Duration::ZERO);
    assert_eq!(rig(vec![a]).staged.budget(), Duration::from_secs(20));
}

#[tokio::test]
async fn a_live_hook_is_told_the_shutdown_and_leaves_its_record() {
    let t = Tmp::new("env");
    let out = t.path().join("env");
    let script = t.script("h.sh", &format!("/usr/bin/env > {}", out.display()));
    let mut r = rig(vec![
        def("stop-vms", HookTrigger::Shutdown, &script),
        def("not-me", HookTrigger::ShutdownPending, &script),
    ]);
    let mut c = call("commit:1", false);
    c.ctx.runtime = Some(Duration::from_secs(400));
    let plan = r.staged.plan(&c);
    assert_eq!(plan.actions.len(), 1);
    assert!(!plan.no_wait);
    for res in run_all(plan).await {
        assert!(res.is_ok(), "{res:?}");
    }
    let env = t.read("env");
    for want in [
        "RUPSD_HOOK=stop-vms",
        "RUPSD_TRIGGER=shutdown",
        "RUPSD_DRY_RUN=0",
        "RUPSD_REASON=r",
        "RUPSD_DEADLINE_SECS=10",
        "RUPSD_BATTERY_RUNTIME=400",
        "RUPSD_NODE=rack1",
    ] {
        assert!(env.lines().any(|l| l == want), "{want} in {env}");
    }
    assert!(!env.contains("RUPSD_TEST"));
    let ev = r.events.try_recv().unwrap();
    assert_eq!(ev.name, EventName::HookFinished);
    assert_eq!(ev.payload["trigger"], "shutdown");
    assert_eq!(ev.payload["result"], "ok");
    let run = r.log.run("stop-vms", "commit:1").unwrap();
    assert_eq!(run.result.as_deref(), Some("ok"));
    assert_eq!(r.log.commit().unwrap().key, "commit:1");
}

#[tokio::test]
async fn in_dry_run_only_a_hook_that_rehearses_runs_and_it_is_told() {
    let t = Tmp::new("dry");
    let marker = |n: &str| t.path().join(n);
    let plain = t.script(
        "plain.sh",
        &format!("echo x > {}", marker("plain").display()),
    );
    let env = t.script(
        "rehearse.sh",
        &format!("/usr/bin/env > {}", marker("rehearse").display()),
    );
    let mut rh = def("rehearse", HookTrigger::Shutdown, &env);
    rh.rehearse = true;
    let r = rig(vec![def("plain", HookTrigger::Shutdown, &plain), rh]);
    let plan = r.staged.plan(&call("commit:2", true));
    assert_eq!(plan.actions.len(), 1);
    for res in run_all(plan).await {
        assert!(res.is_ok(), "{res:?}");
    }
    assert_eq!(
        t.read("plain"),
        "",
        "a hook that does not rehearse is not run"
    );
    assert!(t.read("rehearse").lines().any(|l| l == "RUPSD_DRY_RUN=1"));
    assert!(
        r.log.run("rehearse", "commit:2").is_none() && r.log.commit().is_none(),
        "a rehearsal leaves no record"
    );
}

#[tokio::test]
async fn a_finished_hook_is_not_run_again_and_a_started_one_is() {
    let t = Tmp::new("again");
    let script = t.script("h.sh", "exit 0");
    let r = rig(vec![
        def("a", HookTrigger::Shutdown, &script),
        def("b", HookTrigger::Shutdown, &script),
    ]);
    // `a` finished before the restart, `b` only started.
    r.log.started("a", "commit:3", HookTrigger::Shutdown);
    r.log
        .finished("a", "commit:3", HookTrigger::Shutdown, HookResult::Failed);
    r.log.started("b", "commit:3", HookTrigger::Shutdown);
    let names: Vec<String> = r
        .staged
        .plan(&call("commit:3", false))
        .actions
        .iter()
        .map(|a| a.name().to_owned())
        .collect();
    assert_eq!(names, ["b"]);
    // Another commit starts with a clean slate.
    assert_eq!(r.staged.plan(&call("commit:4", false)).actions.len(), 2);
    assert!(
        r.log.run("a", "commit:3").is_none(),
        "the old commit is forgotten"
    );
}

#[tokio::test]
async fn a_failing_hook_and_one_that_cannot_start_end_at_once_and_are_recorded() {
    let t = Tmp::new("fail");
    let failing = t.script("fail.sh", "echo no >&2; exit 3");
    let mut gone = def("gone", HookTrigger::Shutdown, "/x");
    gone.argv = vec![format!("{}/does-not-exist", t.path().display())];
    let r = rig(vec![def("fail", HookTrigger::Shutdown, &failing), gone]);
    let started = std::time::Instant::now();
    let results = run_all(r.staged.plan(&call("commit:5", false))).await;
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(results.iter().all(Result::is_err), "{results:?}");
    assert_eq!(
        r.log.run("fail", "commit:5").unwrap().result.as_deref(),
        Some("failed")
    );
    assert_eq!(
        r.log.run("gone", "commit:5").unwrap().result.as_deref(),
        Some("failed")
    );
}

#[tokio::test]
async fn a_commit_that_did_not_wait_does_not_wait_after_a_restart() {
    let t = Tmp::new("nowait");
    let script = t.script("h.sh", "exit 0");
    let r = rig(vec![def("a", HookTrigger::Shutdown, &script)]);
    let mut first = call("commit:6", false);
    first.no_wait = true;
    assert!(r.staged.plan(&first).no_wait);
    // After the restart the runner does not know why; the record does.
    assert!(r.staged.plan(&call("commit:6", false)).no_wait);
    assert!(!r.staged.plan(&call("commit:7", false)).no_wait);
}

#[test]
fn the_log_forgets_old_countdowns_and_is_quiet_when_nothing_changes() {
    let (log, mut rx) = StagedLog::new(PersistedStaged::default());
    rx.mark_unchanged();
    log.started("a", "countdown:1", HookTrigger::ShutdownPending);
    assert!(rx.has_changed().unwrap());
    rx.mark_unchanged();
    log.started("a", "countdown:1", HookTrigger::ShutdownPending);
    assert!(!rx.has_changed().unwrap(), "the same fact is not a write");
    log.started("a", "countdown:2", HookTrigger::ShutdownPending);
    log.finished("z", "commit:1", HookTrigger::Shutdown, HookResult::Ok);
    log.prune(&["countdown:2"]);
    let st = log.snapshot();
    let keys: Vec<&str> = st.runs.iter().map(|r| r.key.as_str()).collect();
    assert_eq!(keys, ["countdown:2", "commit:1"]);
}

// ---- config ---------------------------------------------------------------

fn parsed(body: &str) -> Result<Vec<HookDef>, String> {
    use rupsd_model::settings::UserConfig;
    let text = format!("schema: 1\nactions:\n  hooks:\n{body}");
    super::super::parse(&UserConfig::from_yaml(&text, "rupsd.yaml").unwrap().hooks)
}

#[test]
fn the_staged_triggers_and_rehearse_are_read() {
    for t in ["shutdown_pending", "shutdown_cancelled", "shutdown"] {
        let d = parsed(&format!(
            "    h:\n      on: {t}\n      command: [/bin/true]\n      rehearse: true\n"
        ))
        .unwrap()
        .remove(0);
        assert_eq!(d.trigger.as_str(), t);
        assert!(d.rehearse, "{t}");
        let d = parsed(&format!(
            "    h:\n      on: {t}\n      command: [/bin/true]\n"
        ))
        .unwrap()
        .remove(0);
        assert!(!d.rehearse, "{t}: off by default");
    }
}

#[test]
fn rehearse_after_and_device_are_config_errors_where_they_make_no_sense() {
    let e =
        parsed("    h:\n      on: on_battery\n      rehearse: true\n      command: [/bin/true]\n")
            .unwrap_err();
    assert!(
        e.contains("actions.hooks.h.rehearse") && e.contains("staged"),
        "{e}"
    );
    let e =
        parsed("    h:\n      on: shutdown\n      rehearse: maybe\n      command: [/bin/true]\n")
            .unwrap_err();
    assert!(
        e.contains("actions.hooks.h.rehearse") && e.contains("bool"),
        "{e}"
    );
    for t in ["shutdown_pending", "shutdown_cancelled", "shutdown"] {
        let e = parsed(&format!(
            "    h:\n      on: {t}\n      after: 5s\n      command: [/bin/true]\n"
        ))
        .unwrap_err();
        assert!(
            e.contains("actions.hooks.h.after") && e.contains(t),
            "{t}: {e}"
        );
        let e = parsed(&format!(
            "    h:\n      on: {t}\n      device: rack\n      command: [/bin/true]\n"
        ))
        .unwrap_err();
        assert!(e.contains("actions.hooks.h.device"), "{t}: {e}");
    }
}

#[test]
fn a_hook_cannot_be_named_like_an_action_or_like_another_hook() {
    let e = parsed("    poweroff:\n      on: shutdown\n      command: [/bin/true]\n").unwrap_err();
    assert!(
        e.contains("actions.hooks.poweroff") && e.contains("action"),
        "{e}"
    );
    // Host sync has an entry of that name in the policy payload.
    let e = parsed("    hostsync:\n      on: shutdown\n      command: [/bin/true]\n").unwrap_err();
    assert!(
        e.contains("actions.hooks.hostsync") && e.contains("host sync"),
        "{e}"
    );
    // Same identifier once normalised: `stop-vms` and `stop_vms`.
    let e = parsed(
        "    stop-vms:\n      on: shutdown\n      command: [/bin/true]\n    stop_vms:\n      on: shutdown\n      command: [/bin/true]\n",
    )
    .unwrap_err();
    assert!(e.contains("stop-vms") && e.contains("stop_vms"), "{e}");
    // Different names are fine.
    parsed("    stop-vms:\n      on: shutdown\n      command: [/bin/true]\n    stop-lxc:\n      on: shutdown\n      command: [/bin/true]\n").unwrap();
}

// ---- the static floors ------------------------------------------------------

fn shutdown_hook(name: &str, secs: u64) -> HookDef {
    let mut d = def(name, HookTrigger::Shutdown, "/x");
    d.timeout = Duration::from_secs(secs);
    d
}

fn lows(host: u64) -> Vec<(String, Duration)> {
    vec![("policy.runtime_low".to_owned(), Duration::from_secs(host))]
}

#[test]
fn the_budget_is_added_to_host_stop_time_in_the_floor_and_names_the_hook() {
    let s = Duration::from_secs;
    // The chain is 4 * 15 + 7 = 67 s, host_stop_time 60 s: 127 s without a hook.
    let hooks = [shutdown_hook("stop-vms", 30)];
    assert!(super::super::floors(&[], &lows(100), s(30), s(15), s(60)).is_empty());
    let w = super::super::floors(&hooks, &lows(150), s(30), s(15), s(60));
    assert_eq!(w.len(), 1, "{w:?}");
    assert_eq!(w[0].key, "policy.runtime_low");
    assert!(
        w[0].message.contains("157s") && w[0].message.contains("stop-vms"),
        "{}",
        w[0].message
    );
    // Enough for the shutdown, not for the shutdown after a deadtime.
    let w = super::super::floors(&hooks, &lows(170), s(30), s(15), s(60));
    assert_eq!(w.len(), 1, "{w:?}");
    assert_eq!(w[0].key, "policy.deadtime");
    assert!(w[0].message.contains("stop-vms"), "{}", w[0].message);
    // Plenty.
    assert!(super::super::floors(&hooks, &lows(300), s(30), s(15), s(60)).is_empty());
    // A device's own threshold is held to it too; a disabled hook sets nothing.
    let mut per = lows(300);
    per.push(("devices.ups.policy.runtime_low".to_owned(), s(100)));
    let w = super::super::floors(&hooks, &per, s(30), s(15), s(60));
    assert_eq!(w[0].key, "devices.ups.policy.runtime_low");
    let mut off = shutdown_hook("off", 60);
    off.enabled = false;
    assert!(super::super::floors(&[off], &lows(100), s(30), s(15), s(60)).is_empty());
}

#[test]
fn a_devices_explain_shows_only_the_warnings_that_are_about_it() {
    let s = Duration::from_secs;
    let hooks = [shutdown_hook("stop-vms", 30)];
    let mut lows = lows(150);
    lows.push(("devices.a.policy.runtime_low".to_owned(), s(100)));
    lows.push(("devices.b.policy.runtime_low".to_owned(), s(100)));
    let all = super::super::floors(&hooks, &lows, s(30), s(15), s(60));
    let keys = |d: &str, own: bool| -> Vec<String> {
        super::super::warnings_for_device(all.clone(), d, own)
            .into_iter()
            .map(|w| w.key)
            .collect()
    };
    // A device with a threshold of its own: that one, not b's, not the host's.
    assert_eq!(keys("a", true), ["devices.a.policy.runtime_low"]);
    assert_eq!(keys("b", true), ["devices.b.policy.runtime_low"]);
    // One that follows the host's: the host's, once, not the others'.
    assert_eq!(keys("c", false), ["policy.runtime_low"]);
}

#[test]
fn the_largest_timeout_names_the_hook_that_sets_the_budget() {
    let hooks = [shutdown_hook("small", 10), shutdown_hook("big", 40)];
    assert_eq!(
        super::super::shutdown_budget(&hooks),
        (Duration::from_secs(40), Some("big"))
    );
}

// ---- a `unit` hook as a `shutdown` hook (fake system bus) ---------------------

fn unit_def(name: &str, unit: &str, secs: u64) -> HookDef {
    HookDef {
        argv: Vec::new(),
        unit: Some(unit.into()),
        timeout: Duration::from_secs(secs),
        ..def(name, HookTrigger::Shutdown, "/unused")
    }
}

fn with_bus(mut r: Rig, fake: &Arc<super::super::fake_systemd::FakeSystemd>, t: &Tmp) -> Rig {
    r.staged = r.staged.with_units(Units::new(
        Arc::new(super::super::fake_systemd::Bus(fake.clone())),
        t.path().join("hooks"),
    ));
    r
}

#[tokio::test]
async fn a_unit_shutdown_hook_runs_under_the_budget_with_its_context() {
    let t = Tmp::new("unit-shutdown");
    let fake = super::super::fake_systemd::FakeSystemd::ok();
    let mut r = with_bus(
        rig(vec![unit_def("stop-vms", "stop-vms.service", 30)]),
        &fake,
        &t,
    );
    assert_eq!(r.staged.budget(), Duration::from_secs(30));
    let plan = r.staged.plan(&call("commit:u1", false));
    assert_eq!(plan.actions.len(), 1);
    let a = plan.actions[0].clone();
    assert!(
        a.clone().check_owned().await.ok,
        "the check asks the fake bus"
    );
    assert_eq!(fake.started(), 0, "the check starts nothing");
    let res = tokio::time::timeout(r.staged.budget(), a.run_owned(BootTime(Duration::ZERO)))
        .await
        .expect("done within the budget");
    assert!(res.is_ok(), "{res:?}");
    assert_eq!(fake.started(), 1);
    let ctx: serde_json::Value = serde_json::from_str(&t.read("hooks/stop-vms.json")).unwrap();
    assert_eq!(ctx["trigger"], "shutdown");
    assert_eq!(ctx["dry_run"], false);
    assert_eq!(ctx["deadline_secs"], 10);
    let ev = r.events.try_recv().unwrap();
    assert_eq!(ev.payload["result"], "ok");
    assert_eq!(ev.payload["unit_result"], "done");
    let run = r.log.run("stop-vms", "commit:u1").unwrap();
    assert_eq!(run.result.as_deref(), Some("ok"));
}

#[tokio::test]
async fn a_unit_shutdown_hook_that_outlasts_its_timeout_is_timed_out_and_left_running() {
    let t = Tmp::new("unit-hang");
    let fake = super::super::fake_systemd::FakeSystemd::ok();
    *fake.result.lock().unwrap() = None;
    {
        let mut p = fake.props.lock().unwrap();
        let p = p.as_mut().unwrap();
        p.timeout_start_usec = 1_000_000;
        p.timeout_stop_usec = 1_000_000;
    }
    let mut r = with_bus(rig(vec![unit_def("slow", "slow.service", 1)]), &fake, &t);
    let plan = r.staged.plan(&call("commit:u2", false));
    let res = tokio::time::timeout(
        r.staged.budget() + Duration::from_secs(2),
        plan.actions[0].clone().run_owned(BootTime(Duration::ZERO)),
    )
    .await
    .expect("the hook's own timeout ends it");
    assert!(res.unwrap_err().detail.contains("timeout"));
    assert!(
        !fake.calls().iter().any(|c| c.starts_with("stop")),
        "never stopped"
    );
    let ev = r.events.try_recv().unwrap();
    assert_eq!(ev.payload["result"], "timeout");
    assert_eq!(
        r.log.run("slow", "commit:u2").unwrap().result.as_deref(),
        Some("timeout")
    );
}

#[test]
fn a_unit_hooks_stop_timeout_is_added_to_the_floor() {
    let s = Duration::from_secs;
    // 67 s of chain, 60 s host_stop_time, a 30 s budget and up to twice
    // 30 s for systemd to stop the unit at power-off (after SIGTERM, then
    // after SIGKILL): 217 s.
    let hooks = [unit_def("stop-vms", "stop-vms.service", 30)];
    let w = super::super::floors(&hooks, &lows(170), s(30), s(15), s(60));
    assert_eq!(w.len(), 1, "{w:?}");
    assert_eq!(w[0].key, "policy.runtime_low");
    assert!(
        w[0].message.contains("217s") && w[0].message.contains("stop the unit"),
        "{}",
        w[0].message
    );
    assert!(super::super::floors(&hooks, &lows(300), s(30), s(15), s(60)).is_empty());
    // A notify unit hook may still run at power-off too.
    let mut notify = unit_def("tell", "tell.service", 20);
    notify.trigger = HookTrigger::OnBattery;
    let w = super::super::floors(&[notify], &lows(140), s(30), s(15), s(60));
    assert!(w[0].message.contains("167s"), "{}", w[0].message);
}

#[tokio::test(start_paused = true)]
async fn a_unit_check_the_bus_does_not_answer_gives_its_own_reason_within_the_runners_limit() {
    let t = Tmp::new("unit-check-hang");
    let fake = super::super::fake_systemd::FakeSystemd::ok();
    *fake.hang_props.lock().unwrap() = true;
    let r = with_bus(rig(vec![unit_def("h", "h.service", 30)]), &fake, &t);
    let plan = r.staged.plan(&call("commit:u3", false));
    let c = tokio::time::timeout(
        crate::daemon::runner::CHECK_TIMEOUT,
        plan.actions[0].clone().check_owned(),
    )
    .await
    .expect("the unit check ends before the runner's limit");
    assert!(!c.ok);
    assert!(c.detail.contains("did not answer"), "{}", c.detail);
}
