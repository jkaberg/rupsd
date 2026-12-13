use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rupsd_model::settings::UserConfig;
use rupsd_types::{
    BootTime, CanonicalSnapshot, DeviceKey, DeviceView, Event, EventName, Flag, HookTrigger,
    LifecycleState, PersistedHooks, Power, Rfc3339, Status, StatusFlags,
};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::daemon::TokioClock;
use crate::events;

// ---- config ----------------------------------------------------------

fn raw(yaml: &str) -> BTreeMap<String, Value> {
    let text = format!("schema: 1\nactions:\n  hooks:\n{yaml}");
    UserConfig::from_yaml(&text, "rupsd.yaml").unwrap().hooks
}

fn parsed(yaml: &str) -> Result<Vec<HookDef>, String> {
    parse(&raw(yaml))
}

fn err(yaml: &str) -> String {
    parsed(yaml).unwrap_err()
}

#[test]
fn a_hook_with_only_the_required_keys_gets_the_defaults() {
    let defs = parsed("    log-it:\n      on: on_line\n      command: [/usr/bin/true]\n").unwrap();
    assert_eq!(
        defs,
        vec![HookDef {
            name: "log-it".into(),
            trigger: HookTrigger::OnLine,
            argv: vec!["/usr/bin/true".into()],
            http: None,
            unit: None,
            timeout: Duration::from_secs(10),
            enabled: true,
            device: None,
            after: None,
            rehearse: false,
        }]
    );
}

#[test]
fn every_key_and_every_notify_trigger_is_read() {
    for t in HookTrigger::ALL {
        let y = format!(
            "    h:\n      on: {}\n      command: [/bin/echo, a b]\n      timeout: 1m\n      enabled: false\n      device: rack\n",
            t.as_str()
        );
        let d = parsed(&y).unwrap().remove(0);
        assert_eq!(d.trigger, t);
        assert_eq!(d.argv, ["/bin/echo", "a b"]);
        assert_eq!(d.timeout, Duration::from_secs(60));
        assert!(!d.enabled);
        assert_eq!(d.device.as_deref(), Some("rack"));
    }
    let two = parsed(
        "    a:\n      on: on_line\n      command: [/bin/true]\n    b:\n      on: overload\n      command: [/bin/true]\n",
    )
    .unwrap();
    assert_eq!(two.len(), 2);
}

#[test]
fn no_hooks_is_fine() {
    assert_eq!(parse(&BTreeMap::new()).unwrap(), Vec::new());
}

#[test]
fn names_are_lower_case_words_of_one_to_32_characters() {
    let body = "      on: on_line\n      command: [/bin/true]\n";
    for ok in ["a", "stop-vms", "a_b-9", &"x".repeat(32)] {
        assert!(parsed(&format!("    {ok}:\n{body}")).is_ok(), "{ok}");
    }
    for bad in ["Upper", "has space", "dot.dot", "ä", &"x".repeat(33)] {
        let e = err(&format!("    \"{bad}\":\n{body}"));
        assert!(
            e.contains("actions.hooks") && e.contains("name"),
            "{bad}: {e}"
        );
    }
}

#[test]
fn a_hook_needs_a_trigger_and_it_must_be_one_that_exists_and_is_built() {
    let e = err("    h:\n      command: [/bin/true]\n");
    assert!(
        e.contains("actions.hooks.h.on") && e.contains("required"),
        "{e}"
    );
    let e = err("    h:\n      on: sunrise\n      command: [/bin/true]\n");
    assert!(
        e.contains("actions.hooks.h.on") && e.contains("sunrise"),
        "{e}"
    );
    assert!(
        e.contains("on_battery"),
        "the message lists the triggers: {e}"
    );
    // The staged triggers are accepted.
    for t in ["shutdown", "shutdown_pending", "shutdown_cancelled"] {
        let d = parsed(&format!(
            "    h:\n      on: {t}\n      command: [/bin/true]\n"
        ))
        .unwrap_or_else(|e| panic!("{t}: {e}"));
        assert_eq!(d[0].trigger.as_str(), t);
        assert!(d[0].trigger.is_staged());
    }
    let e = err("    h:\n      on: 5\n      command: [/bin/true]\n");
    assert!(e.contains("actions.hooks.h.on"), "{e}");
}

#[test]
fn a_trigger_or_backend_that_is_not_built_is_a_clear_error() {
    // The `unit` backend is accepted. A bare
    // name is still an error, about the key.
    let e = err("    h:\n      on: on_battery\n      unit: a.service\n");
    assert!(
        e.contains("actions.hooks.h.unit") && !e.contains("not available"),
        "{e}"
    );
    let e = err("    h:\n      on: on_battery\n      rehearse: true\n      command: [/bin/true]\n");
    assert!(
        e.contains("actions.hooks.h.rehearse") && e.contains("not available"),
        "{e}"
    );
}

#[test]
fn a_hook_has_a_command_and_it_is_an_argv() {
    let e = err("    h:\n      on: on_line\n");
    assert!(
        e.contains("actions.hooks.h.command") && e.contains("required"),
        "{e}"
    );
    let e = err("    h:\n      on: on_line\n      command: /bin/true\n");
    assert!(
        e.contains("actions.hooks.h.command") && e.contains("list"),
        "{e}"
    );
    let e = err("    h:\n      on: on_line\n      command: []\n");
    assert!(
        e.contains("actions.hooks.h.command") && e.contains("empty"),
        "{e}"
    );
    let e = err("    h:\n      on: on_line\n      command: [hook.sh]\n");
    assert!(
        e.contains("actions.hooks.h.command") && e.contains("absolute"),
        "{e}"
    );
    let e = err("    h:\n      on: on_line\n      command: [/bin/true, 5]\n");
    assert!(
        e.contains("actions.hooks.h.command") && e.contains("string"),
        "{e}"
    );
}

#[test]
fn timeout_is_a_duration_between_one_second_and_one_minute() {
    let y = |t: &str| {
        format!("    h:\n      on: on_line\n      command: [/bin/true]\n      timeout: {t}\n")
    };
    assert!(parsed(&y("1s")).is_ok());
    assert!(parsed(&y("60s")).is_ok());
    assert!(parsed(&y("1m")).is_ok());
    for bad in ["999ms", "61s", "2m", "10", "\"\"", "soon"] {
        let e = err(&y(bad));
        assert!(e.contains("actions.hooks.h.timeout"), "{bad}: {e}");
    }
}

#[test]
fn enabled_and_device_have_their_types() {
    let e =
        err("    h:\n      on: on_line\n      command: [/bin/true]\n      enabled: yes please\n");
    assert!(
        e.contains("actions.hooks.h.enabled") && e.contains("bool"),
        "{e}"
    );
    let e = err("    h:\n      on: on_line\n      command: [/bin/true]\n      device: 5\n");
    assert!(e.contains("actions.hooks.h.device"), "{e}");
    let e = err("    h:\n      on: on_line\n      command: [/bin/true]\n      device: \"\"\n");
    assert!(e.contains("actions.hooks.h.device"), "{e}");
}

#[test]
fn an_unknown_key_and_a_wrong_shape_are_errors() {
    let e = err("    h:\n      on: on_line\n      command: [/bin/true]\n      colour: red\n");
    assert!(
        e.contains("actions.hooks.h.colour") && e.contains("unknown"),
        "{e}"
    );
    let e = err("    h: on_line\n");
    assert!(e.contains("actions.hooks.h"), "{e}");
    let mut r = BTreeMap::new();
    r.insert("h".to_owned(), json!(["x"]));
    assert!(parse(&r).unwrap_err().contains("actions.hooks.h"));
}

// ---- the command check ---------------------------------------------------------

fn def(name: &str, argv: &[&str], enabled: bool) -> HookDef {
    HookDef {
        name: name.into(),
        trigger: HookTrigger::OnLine,
        argv: argv.iter().map(|s| (*s).to_owned()).collect(),
        http: None,
        unit: None,
        timeout: Duration::from_secs(10),
        enabled,
        device: None,
        after: None,
        rehearse: false,
    }
}

#[test]
fn an_enabled_hook_with_a_bad_command_is_reported_by_name_with_the_reason() {
    let got = command_state(&[
        def("ok", &["/bin/sh"], true),
        def("gone", &["/nonexistent/hook"], true),
        def("home", &["/home/nobody-rupsd/x"], true),
    ]);
    assert_eq!(got.len(), 3);
    assert!(got[0].1.is_ok());
    let e = got[1].1.as_ref().unwrap_err();
    assert!(
        e.contains("/nonexistent/hook") && e.contains("sandbox"),
        "{e}"
    );
    assert!(got[2].1.as_ref().unwrap_err().contains("sandbox"));
}

#[test]
fn a_disabled_hook_is_not_checked_against_the_file_system() {
    assert!(command_state(&[def("off", &["/nonexistent/hook"], false)]).is_empty());
}

// ---- events to triggers --------------------------------------------------

fn at() -> Rfc3339 {
    Rfc3339("2026-12-10T10:00:00Z".into())
}

#[test]
fn the_events_the_policy_raises_are_the_triggers() {
    let dev = |t: HookTrigger, e: Event| {
        let (got, who) = trigger_of(&e).unwrap_or_else(|| panic!("{e:?} is not a trigger"));
        assert_eq!(got, t);
        assert_eq!(who.as_deref(), Some("ups"));
    };
    dev(
        HookTrigger::OnBattery,
        events::on_battery("ups", &at(), None, None),
    );
    dev(
        HookTrigger::OnLine,
        events::on_line("ups", &at(), Duration::from_secs(60), true),
    );
    dev(
        HookTrigger::LowBattery,
        events::low_battery("ups", &at(), Some(20), false),
    );
    dev(
        HookTrigger::CommsLost,
        events::comms_lost(
            "ups",
            &at(),
            &LifecycleState::Lost,
            None,
            None,
            Power::OnLine,
        ),
    );
    dev(
        HookTrigger::CommsRestored,
        events::comms_restored("ups", &at(), Duration::from_secs(9)),
    );
}

#[test]
fn an_unconfirmed_on_line_and_an_ignored_low_battery_are_not_triggers() {
    assert!(
        trigger_of(&events::on_line(
            "ups",
            &at(),
            Duration::from_secs(2),
            false
        ))
        .is_none()
    );
    assert!(trigger_of(&events::low_battery("ups", &at(), None, true)).is_none());
}

#[test]
fn other_events_are_not_triggers() {
    for e in [
        events::outage_confirmed("ups", &at(), Duration::ZERO, None, None),
        events::no_source(&at()),
        events::shutdown_cancelled(&at(), "r", Duration::ZERO),
        events::hook_finished(
            &at(),
            "h",
            HookTrigger::OnLine,
            rupsd_types::HookResult::Ok,
            Some(0),
            None,
            Duration::ZERO,
        ),
    ] {
        assert!(trigger_of(&e).is_none(), "{:?}", e.name);
    }
}

// ---- flags that have no event --------------------------------------------

const STALE: Duration = Duration::from_secs(15);
const SETTLE: Duration = Duration::from_secs(10);

fn secs(n: u64) -> BootTime {
    BootTime(Duration::from_secs(n))
}

fn view(name: &str, read_at: u64, on: &[Flag]) -> DeviceView {
    view_with(name, read_at, on, &[])
}

fn view_with(name: &str, read_at: u64, on: &[Flag], unknown: &[Flag]) -> DeviceView {
    DeviceView {
        name: Arc::from(name),
        key: DeviceKey("k".into()),
        lifecycle: LifecycleState::Online,
        snapshot: Some(Arc::new(CanonicalSnapshot {
            values: BTreeMap::new(),
            status: Status {
                power: Power::OnLine,
                flags: StatusFlags(on.iter().copied().collect::<BTreeSet<_>>()),
                unknown: StatusFlags(unknown.iter().copied().collect::<BTreeSet<_>>()),
            },
            read_at: secs(read_at),
        })),
        last_ok: None,
        profile: None,
    }
}

fn names(v: &[(Arc<str>, HookTrigger)]) -> Vec<(&str, HookTrigger)> {
    v.iter().map(|(n, t)| (&**n, *t)).collect()
}

#[test]
fn a_flag_turning_on_fires_once_after_the_settle_window() {
    let mut w = FlagWatch::default();
    // First snapshot at 100 s, flag off: nothing, and the clock for settle starts.
    assert!(
        w.update(&[view("u", 100, &[])], secs(100), STALE, SETTLE)
            .is_empty()
    );
    let on = [Flag::ReplaceBattery];
    let got = w.update(&[view("u", 111, &on)], secs(111), STALE, SETTLE);
    assert_eq!(names(&got), [("u", HookTrigger::ReplaceBattery)]);
    // Still on, newer snapshots: no second firing.
    for t in 112..130 {
        assert!(
            w.update(&[view("u", t, &on)], secs(t), STALE, SETTLE)
                .is_empty(),
            "{t}"
        );
    }
}

#[test]
fn a_flag_that_turns_on_during_the_settle_window_fires_when_it_ends() {
    let mut w = FlagWatch::default();
    let on = [Flag::Overload];
    assert!(
        w.update(&[view("u", 100, &on)], secs(100), STALE, SETTLE)
            .is_empty()
    );
    assert!(
        w.update(&[view("u", 105, &on)], secs(105), STALE, SETTLE)
            .is_empty()
    );
    let got = w.update(&[view("u", 110, &on)], secs(110), STALE, SETTLE);
    assert_eq!(names(&got), [("u", HookTrigger::Overload)]);
    // The same snapshot seen again (the periodic check) does not repeat it.
    assert!(
        w.update(&[view("u", 110, &on)], secs(111), STALE, SETTLE)
            .is_empty()
    );
}

#[test]
fn a_flag_that_clears_and_returns_fires_again() {
    let mut w = FlagWatch::default();
    let on = [Flag::Overload];
    w.update(&[view("u", 100, &[])], secs(100), STALE, SETTLE);
    assert_eq!(
        w.update(&[view("u", 111, &on)], secs(111), STALE, SETTLE)
            .len(),
        1
    );
    assert!(
        w.update(&[view("u", 112, &[])], secs(112), STALE, SETTLE)
            .is_empty()
    );
    assert_eq!(
        w.update(&[view("u", 113, &on)], secs(113), STALE, SETTLE)
            .len(),
        1
    );
}

#[test]
fn a_stale_snapshot_fires_nothing() {
    let mut w = FlagWatch::default();
    let on = [Flag::ReplaceBattery];
    w.update(&[view("u", 100, &[])], secs(100), STALE, SETTLE);
    // Read at 111, looked at 130: older than stale_after.
    assert!(
        w.update(&[view("u", 111, &on)], secs(130), STALE, SETTLE)
            .is_empty()
    );
    // A fresh one with the flag still on fires: the stale one was only skipped.
    assert_eq!(
        w.update(&[view("u", 131, &on)], secs(131), STALE, SETTLE)
            .len(),
        1
    );
}

#[test]
fn an_older_snapshot_than_one_already_judged_is_not_judged() {
    let mut w = FlagWatch::default();
    let on = [Flag::ReplaceBattery];
    w.update(&[view("u", 100, &[])], secs(100), STALE, SETTLE);
    w.update(&[view("u", 120, &[])], secs(120), STALE, SETTLE);
    assert!(
        w.update(&[view("u", 115, &on)], secs(121), STALE, SETTLE)
            .is_empty()
    );
}

#[test]
fn an_unknown_flag_is_neither_on_nor_off() {
    let mut w = FlagWatch::default();
    w.update(&[view("u", 100, &[])], secs(100), STALE, SETTLE);
    let v = view_with("u", 111, &[Flag::Overload], &[Flag::Overload]);
    assert!(w.update(&[v], secs(111), STALE, SETTLE).is_empty());
}

#[test]
fn devices_and_flags_are_tracked_apart() {
    let mut w = FlagWatch::default();
    w.update(
        &[view("a", 100, &[]), view("b", 100, &[])],
        secs(100),
        STALE,
        SETTLE,
    );
    let got = w.update(
        &[
            view("a", 111, &[Flag::Overload]),
            view("b", 111, &[Flag::Overload, Flag::ReplaceBattery]),
        ],
        secs(111),
        STALE,
        SETTLE,
    );
    let mut got = names(&got);
    got.sort();
    assert_eq!(
        got,
        [
            ("a", HookTrigger::Overload),
            ("b", HookTrigger::ReplaceBattery),
            ("b", HookTrigger::Overload),
        ]
    );
}

// ---- the scheduler, with real processes --------------------------------------

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Tmp {
        let p = std::env::temp_dir().join(format!("rupsd-hooks-{tag}-{}", std::process::id()));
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

fn hook(name: &str, trigger: HookTrigger, script: &str) -> HookDef {
    HookDef {
        name: name.into(),
        trigger,
        argv: vec!["/bin/sh".into(), script.into()],
        http: None,
        unit: None,
        timeout: Duration::from_secs(10),
        enabled: true,
        device: None,
        after: None,
        rehearse: false,
    }
}

fn live(hooks: Vec<HookDef>) -> Arc<Live> {
    Arc::new(Live {
        node: "rack1".into(),
        hooks,
        stale_after: STALE,
        settle: SETTLE,
        devices: BTreeSet::new(),
    })
}

struct Rig {
    live: watch::Sender<Arc<Live>>,
    events: broadcast::Sender<Event>,
    seen: broadcast::Receiver<Event>,
    views: watch::Sender<Vec<DeviceView>>,
    tests: mpsc::Sender<TestRequest>,
    health: watch::Receiver<BTreeMap<String, rupsd_types::Health>>,
    states: watch::Receiver<Vec<HookState>>,
    persist: watch::Receiver<PersistedHooks>,
    clock: Arc<dyn ClockSource>,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    /// `hook_finished` events so far.
    done: Arc<std::sync::atomic::AtomicUsize>,
}

impl Rig {
    fn start(hooks: Vec<HookDef>) -> Rig {
        Rig::start_with(hooks, Duration::from_millis(200))
    }

    fn start_with(hooks: Vec<HookDef>, grace: Duration) -> Rig {
        Rig::start_full(
            hooks,
            grace,
            Arc::new(TokioClock::new(1_800_000_000)),
            PersistedHooks::default(),
        )
    }

    /// A scheduler on `clock`, which may be one an earlier rig ran on (a
    /// restart in the same boot), with what that one left in `restored`.
    fn start_full(
        hooks: Vec<HookDef>,
        grace: Duration,
        clock: Arc<dyn ClockSource>,
        restored: PersistedHooks,
    ) -> Rig {
        Rig::start_full_live(live(hooks), grace, clock, restored)
    }

    fn start_full_live(
        first: Arc<Live>,
        grace: Duration,
        clock: Arc<dyn ClockSource>,
        restored: PersistedHooks,
    ) -> Rig {
        Rig::start_units(first, grace, clock, restored, Units::none())
    }

    /// A scheduler whose `unit` hooks go to `units` (a fake bus).
    fn start_units(
        first: Arc<Live>,
        grace: Duration,
        clock: Arc<dyn ClockSource>,
        restored: PersistedHooks,
        units: Units,
    ) -> Rig {
        let (live_tx, live_rx) = watch::channel(first);
        let (events, _) = broadcast::channel(64);
        let (views, views_rx) = watch::channel(Vec::new());
        let (_policy, policy_rx) = watch::channel(PolicyState {
            sources: Vec::new(),
            min_supplies: 0,
            countdown: None,
            commit: None,
            actions: Vec::new(),
            health: BTreeMap::new(),
            hooks: Vec::new(),
            armed: false,
        });
        std::mem::forget(_policy);
        let (tests, tests_rx) = mpsc::channel(4);
        let (health_tx, health) = watch::channel(BTreeMap::new());
        let (persist_tx, persist) = watch::channel(restored.clone());
        let (states_tx, states) = watch::channel(Vec::new());
        let mut sched = Scheduler::new(
            Inputs {
                live: live_rx,
                events: events.subscribe(),
                views: views_rx,
                policy: policy_rx,
                tests: tests_rx,
                health: health_tx,
            },
            Events {
                tx: events.clone(),
                clock: clock.clone(),
            },
            clock.clone(),
        )
        .with_state(restored, persist_tx)
        .with_units(units)
        .with_states(states_tx);
        sched.grace = grace;
        let cancel = CancellationToken::new();
        let task = tokio::spawn(sched.run(cancel.clone()));
        let done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (count, mut rx) = (done.clone(), events.subscribe());
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(e) if e.name == EventName::HookFinished => {
                        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        Rig {
            live: live_tx,
            seen: events.subscribe(),
            events,
            views,
            tests,
            health,
            states,
            persist,
            clock,
            cancel,
            task,
            done,
        }
    }

    fn done(&self) -> usize {
        self.done.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn send(&self, e: Event) {
        self.events.send(e).unwrap();
    }

    fn on_battery(&self, ups: &str, charge: i64) {
        self.send(events::on_battery(ups, &at(), Some(charge), Some(1180)));
    }

    /// The next `hook_finished`, at most 30 s.
    async fn finished(&mut self) -> Event {
        tokio::time::timeout(PATIENCE, async {
            loop {
                let e = self.seen.recv().await.unwrap();
                if e.name == EventName::HookFinished {
                    return e;
                }
            }
        })
        .await
        .expect("no hook_finished")
    }

    async fn stop(self) {
        self.cancel.cancel();
        tokio::time::timeout(PATIENCE, self.task)
            .await
            .expect("the scheduler did not stop")
            .unwrap();
    }
}

/// How long a test waits for real work: a hook process, a blocking
/// thread, a socket. A busy machine can take seconds; the deadline only
/// bounds a test that would otherwise hang.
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

fn field<'a>(e: &'a Event, k: &str) -> &'a Value {
    e.payload.get(k).unwrap_or(&Value::Null)
}

#[tokio::test]
async fn a_trigger_runs_the_hook_once_and_reports_hook_finished() {
    let tmp = Tmp::new("once");
    let s = tmp.script(
        "h.sh",
        &format!("env > {0}/env; echo run >> {0}/runs", tmp.path().display()),
    );
    let mut rig = Rig::start(vec![hook("tell-me", HookTrigger::OnBattery, &s)]);
    rig.on_battery("rack", 97);
    let e = rig.finished().await;
    assert_eq!(field(&e, "hook"), "tell-me");
    assert_eq!(field(&e, "trigger"), "on_battery");
    assert_eq!(field(&e, "result"), "ok");
    assert_eq!(field(&e, "exit"), 0);
    assert!(field(&e, "duration_ms").is_u64());
    let env = tmp.read("env");
    for want in [
        "RUPSD_HOOK=tell-me",
        "RUPSD_TRIGGER=on_battery",
        "RUPSD_NODE=rack1",
        "RUPSD_DEVICE=rack",
        "RUPSD_BATTERY_CHARGE=97",
        "RUPSD_BATTERY_RUNTIME=1180",
        "RUPSD_POWER=on_battery",
        "RUPSD_DRY_RUN=1",
    ] {
        assert!(env.lines().any(|l| l == want), "{want} not in {env}");
    }
    assert!(!env.contains("RUPSD_TEST"), "{env}");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(tmp.read("runs"), "run\n", "exactly once");
    rig.stop().await;
}

#[tokio::test]
async fn a_failing_hook_reports_its_exit_status() {
    let tmp = Tmp::new("fail");
    let s = tmp.script("h.sh", "exit 3");
    let mut rig = Rig::start(vec![hook("h", HookTrigger::OnBattery, &s)]);
    rig.on_battery("u", 90);
    let e = rig.finished().await;
    assert_eq!(
        (field(&e, "result"), field(&e, "exit")),
        (&json!("failed"), &json!(3))
    );
    rig.stop().await;
}

#[tokio::test]
async fn only_matching_enabled_hooks_run() {
    let tmp = Tmp::new("match");
    let mk = |n: &str| {
        tmp.script(
            &format!("{n}.sh"),
            &format!("echo {n} >> {}/ran", tmp.path().display()),
        )
    };
    let mut on = hook("on", HookTrigger::OnBattery, &mk("on"));
    on.device = Some("a".into());
    let mut off = hook("off", HookTrigger::OnBattery, &mk("off"));
    off.enabled = false;
    let other = hook("other", HookTrigger::OnLine, &mk("other"));
    let any = hook("any", HookTrigger::OnBattery, &mk("any"));
    let mut rig = Rig::start(vec![on, off, other, any]);
    rig.on_battery("b", 90);
    rig.finished().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        tmp.read("ran"),
        "any\n",
        "a device filter, enabled and the trigger all count"
    );
    rig.on_battery("a", 90);
    rig.finished().await;
    rig.finished().await;
    let ran = tmp.read("ran");
    let mut lines: Vec<&str> = ran.lines().collect();
    lines.sort_unstable();
    assert_eq!(lines, ["any", "any", "on"]);
    rig.stop().await;
}

#[tokio::test]
async fn a_trigger_while_it_runs_is_coalesced_to_one_rerun_with_the_newest_event() {
    let tmp = Tmp::new("coalesce");
    let s = tmp.script(
        "h.sh",
        &format!("echo \"start $RUPSD_BATTERY_CHARGE\" >> {0}/log; until [ -e {0}/go ]; do sleep 0.02; done; echo \"end $RUPSD_BATTERY_CHARGE\" >> {0}/log", tmp.path().display()),
    );
    let mut rig = Rig::start(vec![hook("h", HookTrigger::OnBattery, &s)]);
    rig.on_battery("u", 90);
    until("the first run", || tmp.read("log").contains("start 90")).await;
    rig.on_battery("u", 80);
    rig.on_battery("u", 70);
    // Both triggers arrived while the first run was held at the gate.
    std::fs::write(tmp.path().join("go"), "").unwrap();
    rig.finished().await;
    rig.finished().await;
    until("the rerun to end", || tmp.read("log").contains("end 70")).await;
    assert_eq!(tmp.read("log"), "start 90\nend 90\nstart 70\nend 70\n");
    rig.stop().await;
}

#[tokio::test]
async fn a_hanging_hook_blocks_neither_the_loop_nor_other_hooks() {
    let tmp = Tmp::new("hang");
    let slow = tmp.script(
        "slow.sh",
        &format!("echo $$ > {}/slow.pid; sleep 60", tmp.path().display()),
    );
    let fast = tmp.script("fast.sh", "exit 0");
    let mut rig = Rig::start(vec![
        hook("slow", HookTrigger::OnBattery, &slow),
        hook("fast", HookTrigger::OnBattery, &fast),
    ]);
    rig.on_battery("u", 90);
    let e = rig.finished().await;
    assert_eq!(field(&e, "hook"), "fast");
    // The loop still answers: a test of the fast hook goes through at once.
    let (tx, rx) = oneshot::channel();
    rig.tests
        .send(TestRequest {
            name: "fast".into(),
            reply: tx,
        })
        .await
        .unwrap();
    let r = tokio::time::timeout(PATIENCE, rx)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(r["result"], "ok");
    rig.stop().await;
}

fn dead(pid: i32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(s) => s
            .rsplit(')')
            .next()
            .is_some_and(|r| r.trim_start().starts_with('Z')),
        Err(_) => true,
    }
}

/// The pid in `name`: the file exists before it has its content, so
/// wait until it parses.
async fn pid_of(tmp: &Tmp, name: &str) -> i32 {
    let end = std::time::Instant::now() + PATIENCE;
    loop {
        if let Ok(p) = tmp.read(name).trim().parse() {
            return p;
        }
        assert!(std::time::Instant::now() < end, "no pid in {name}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn a_timeout_ends_the_hook_and_kills_its_group() {
    let tmp = Tmp::new("timeout");
    let s = tmp.script(
        "h.sh",
        &format!(
            "sleep 60 & echo $! > {}/sleeper.pid; wait",
            tmp.path().display()
        ),
    );
    let mut d = hook("h", HookTrigger::OnBattery, &s);
    d.timeout = Duration::from_secs(2);
    let mut rig = Rig::start(vec![d]);
    rig.on_battery("u", 90);
    let e = rig.finished().await;
    assert_eq!(field(&e, "result"), "timeout");
    let sleeper = pid_of(&tmp, "sleeper.pid").await;
    until("the sleeper to die", || dead(sleeper)).await;
    rig.stop().await;
}

#[tokio::test]
async fn running_hooks_are_killed_when_the_daemon_stops() {
    let tmp = Tmp::new("stop");
    // More output than a pipe holds first: the write only finishes once
    // the run reads it, so the pid shows up after the run holds the child,
    // not while the spawn is still on its blocking thread.
    let s = tmp.script(
        "h.sh",
        &format!(
            "head -c 200000 /dev/zero; sleep 60 & echo $! > {}/sleeper.pid; wait",
            tmp.path().display()
        ),
    );
    let rig = Rig::start(vec![hook("h", HookTrigger::OnBattery, &s)]);
    rig.on_battery("u", 90);
    until("the hook to start", || {
        tmp.path().join("sleeper.pid").exists()
    })
    .await;
    let sleeper = pid_of(&tmp, "sleeper.pid").await;
    assert!(!dead(sleeper));
    rig.stop().await;
    until("the sleeper to die", || dead(sleeper)).await;
}

#[tokio::test]
async fn a_command_that_fails_the_check_at_spawn_is_a_failed_run() {
    let mut d = hook("gone", HookTrigger::OnBattery, "x");
    d.argv = vec!["/nonexistent/hook".into()];
    let mut rig = Rig::start(vec![d]);
    rig.on_battery("u", 90);
    let e = rig.finished().await;
    assert_eq!(
        (field(&e, "result"), e.payload.contains_key("exit")),
        (&json!("failed"), false)
    );
    rig.stop().await;
}

#[tokio::test]
async fn a_reload_adds_changes_and_removes_hooks() {
    let tmp = Tmp::new("reload");
    let mk = |n: &str| {
        tmp.script(
            &format!("{n}.sh"),
            &format!("echo {n} >> {}/ran", tmp.path().display()),
        )
    };
    let mut rig = Rig::start(Vec::new());
    rig.on_battery("u", 90);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(tmp.read("ran"), "", "no hooks yet");
    // Added.
    rig.live
        .send_replace(live(vec![hook("h", HookTrigger::OnBattery, &mk("one"))]));
    rig.on_battery("u", 90);
    rig.finished().await;
    // Changed: the same name runs another command.
    rig.live
        .send_replace(live(vec![hook("h", HookTrigger::OnBattery, &mk("two"))]));
    rig.on_battery("u", 90);
    rig.finished().await;
    // Removed.
    rig.live.send_replace(live(Vec::new()));
    rig.on_battery("u", 90);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(tmp.read("ran"), "one\ntwo\n");
    rig.stop().await;
}

#[tokio::test]
async fn a_rerun_waiting_when_its_hook_is_removed_does_not_run() {
    let tmp = Tmp::new("removed");
    let s = tmp.script(
        "h.sh",
        &format!(
            "echo r >> {0}/ran; until [ -e {0}/go ]; do sleep 0.02; done",
            tmp.path().display()
        ),
    );
    let mut rig = Rig::start(vec![hook("h", HookTrigger::OnBattery, &s)]);
    rig.on_battery("u", 90);
    until("the run", || tmp.read("ran") == "r\n").await;
    rig.on_battery("u", 80);
    rig.live.send_replace(live(Vec::new()));
    std::fs::write(tmp.path().join("go"), "").unwrap();
    rig.finished().await;
    // A rerun would start at once; give it time to show.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(tmp.read("ran"), "r\n");
    rig.stop().await;
}

#[tokio::test]
async fn a_flag_turning_on_runs_its_hook() {
    let tmp = Tmp::new("flag");
    let s = tmp.script(
        "h.sh",
        &format!(
            "echo \"$RUPSD_TRIGGER $RUPSD_DEVICE\" >> {}/ran",
            tmp.path().display()
        ),
    );
    let mut rig = Rig::start(vec![hook("h", HookTrigger::Overload, &s)]);
    let now = TokioClock::new(1_800_000_000).boot_now();
    let read = now.0.as_secs();
    let _ = read;
    // Views carry the boot-time of the clock the scheduler uses.
    let t = |back: u64| BootTime(now.0 - Duration::from_secs(back));
    let mk = |at: BootTime, on: bool| {
        let mut v = view("u", 0, if on { &[Flag::Overload] } else { &[] });
        if let Some(s) = v.snapshot.take() {
            let mut s = (*s).clone();
            s.read_at = at;
            v.snapshot = Some(Arc::new(s));
        }
        v
    };
    rig.views.send_replace(vec![mk(t(12), false)]);
    tokio::time::sleep(Duration::from_millis(100)).await;
    rig.views.send_replace(vec![mk(t(0), true)]);
    let e = rig.finished().await;
    assert_eq!(field(&e, "trigger"), "overload");
    assert_eq!(tmp.read("ran"), "overload u\n");
    rig.stop().await;
}

// ---- rupsd hook test ------------------------------------------------------------

async fn test_hook(rig: &Rig, name: &str) -> Result<Value, (ErrorCode, String)> {
    let (tx, rx) = oneshot::channel();
    rig.tests
        .send(TestRequest {
            name: name.into(),
            reply: tx,
        })
        .await
        .unwrap();
    tokio::time::timeout(PATIENCE, rx).await.unwrap().unwrap()
}

#[tokio::test]
async fn hook_test_runs_the_hook_with_a_synthetic_event_and_returns_its_output() {
    let tmp = Tmp::new("test");
    let s = tmp.script(
        "h.sh",
        "echo \"test=$RUPSD_TEST trigger=$RUPSD_TRIGGER\"; echo oops >&2; exit 2",
    );
    let mut d = hook("h", HookTrigger::LowBattery, &s);
    d.enabled = false;
    let mut rig = Rig::start(vec![d]);
    let r = test_hook(&rig, "h").await.unwrap();
    assert_eq!(r["result"], "failed");
    assert_eq!(r["exit"], 2);
    assert_eq!(r["stdout"], "test=1 trigger=low_battery\n");
    assert_eq!(r["stderr"], "oops\n");
    assert!(r["duration_ms"].is_u64());
    // It went the real path: the event is published.
    let e = rig.finished().await;
    assert_eq!(
        (field(&e, "hook"), field(&e, "result")),
        (&json!("h"), &json!("failed"))
    );
    // And it is the hook's last run in `status`, as a real run would be.
    until("the last run", || {
        hook_state(&rig, "h").is_some_and(|h| h.last_run.is_some())
    })
    .await;
    assert_eq!(
        hook_state(&rig, "h").unwrap().last_run.unwrap().exit,
        Some(2)
    );
    rig.stop().await;
}

#[tokio::test]
async fn hook_test_refuses_an_unknown_name_and_a_hook_that_is_running() {
    let tmp = Tmp::new("testbusy");
    let s = tmp.script(
        "h.sh",
        &format!(
            "echo up > {0}/up; until [ -e {0}/go ]; do sleep 0.02; done",
            tmp.path().display()
        ),
    );
    let rig = Rig::start(vec![hook("h", HookTrigger::OnBattery, &s)]);
    let (code, msg) = test_hook(&rig, "nope").await.unwrap_err();
    assert_eq!(code, ErrorCode::BadRequest);
    assert!(msg.contains("nope"), "{msg}");
    rig.on_battery("u", 90);
    until("the run", || tmp.path().join("up").exists()).await;
    let (code, _) = test_hook(&rig, "h").await.unwrap_err();
    assert_eq!(code, ErrorCode::Busy);
    std::fs::write(tmp.path().join("go"), "").unwrap();
    rig.stop().await;
}

// ---- hardening --------------------------------------------------------------------

#[tokio::test]
async fn one_hook_keeps_the_newest_event_of_every_device() {
    let tmp = Tmp::new("devices");
    let s = tmp.script(
        "h.sh",
        &format!(
            "echo \"$RUPSD_DEVICE $RUPSD_BATTERY_CHARGE\" >> {0}/log; until [ -e {0}/go ]; do sleep 0.02; done",
            tmp.path().display()
        ),
    );
    let mut rig = Rig::start(vec![hook("h", HookTrigger::OnBattery, &s)]);
    for (dev, c) in [("a", 90), ("b", 80), ("c", 70)] {
        rig.on_battery(dev, c);
    }
    until("all three to run", || tmp.read("log").lines().count() == 3).await;
    // While a, b and c are held at the gate, each gets a newer event.
    rig.on_battery("a", 60);
    rig.on_battery("b", 50);
    rig.on_battery("c", 40);
    std::fs::write(tmp.path().join("go"), "").unwrap();
    for _ in 0..6 {
        rig.finished().await;
    }
    let log = tmp.read("log");
    let mut lines: Vec<&str> = log.lines().collect();
    lines.sort_unstable();
    assert_eq!(
        lines,
        ["a 60", "a 90", "b 50", "b 80", "c 40", "c 70"],
        "{log}"
    );
    rig.stop().await;
}

#[tokio::test]
async fn a_hook_whose_command_fails_the_check_is_degraded_until_it_passes() {
    let tmp = Tmp::new("health");
    let cmd = tmp.path().join("later");
    let mut d = hook("h", HookTrigger::OnBattery, "x");
    d.argv = vec![cmd.display().to_string()];
    let mut rig = Rig::start(vec![d]);
    let name = "hook.h".to_owned();
    until("a health entry", || rig.health.borrow().contains_key(&name)).await;
    let h = rig
        .health
        .borrow()
        .get(&name)
        .cloned()
        .expect("a health entry");
    assert_eq!(h.state, rupsd_types::HealthState::Degraded);
    assert!(
        h.detail.contains(&cmd.display().to_string()),
        "{}",
        h.detail
    );
    // It does not run, and says so.
    rig.on_battery("u", 90);
    let e = rig.finished().await;
    assert_eq!(field(&e, "result"), "failed");
    // The file appears: the next check clears the entry.
    std::fs::write(&cmd, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&cmd, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    rig.on_battery("u", 90);
    rig.finished().await;
    until("the entry to clear", || {
        !rig.health.borrow().contains_key(&name)
    })
    .await;
    rig.stop().await;
}

#[test]
fn an_http_url_is_shown_as_its_scheme_and_host_only() {
    for (url, want) in [
        (
            "https://u:p@ntfy.example/ups?auth=x#f",
            "https://ntfy.example/...",
        ),
        (
            "HTTP://hc.example:8080/ping/0e7a-uuid",
            "http://hc.example:8080/...",
        ),
        ("https://[fd00::1]:8443?x=1", "https://[fd00::1]:8443/..."),
        ("http://ha.lan", "http://ha.lan/..."),
        ("ftp://x/secret", "<invalid>"),
    ] {
        assert_eq!(HttpHook::new(url, None, None).shown(), want, "{url}");
    }
}

fn hook_state(rig: &Rig, name: &str) -> Option<HookState> {
    rig.states.borrow().iter().find(|h| h.name == name).cloned()
}

#[tokio::test]
async fn status_shows_each_hook_with_its_check_and_its_last_run() {
    let tmp = Tmp::new("states");
    let s = tmp.script("h.sh", "exit 3");
    let missing = tmp.path().join("missing");
    let mut broken = hook("broken", HookTrigger::OnLine, "x");
    broken.argv = vec![missing.display().to_string(), "--token=abc".into()];
    let mut off = hook("off", HookTrigger::LowBattery, &s);
    off.enabled = false;
    let mut rig = Rig::start(vec![
        hook("tell-me", HookTrigger::OnBattery, &s),
        broken,
        off,
    ]);
    until("the check of broken", || {
        rig.health.borrow().contains_key("hook.broken")
            && hook_state(&rig, "broken").is_some_and(|h| h.check != "not checked yet")
    })
    .await;
    let names: Vec<String> = rig.states.borrow().iter().map(|h| h.name.clone()).collect();
    assert_eq!(names, ["broken", "off", "tell-me"]);
    let b = hook_state(&rig, "broken").unwrap();
    assert_eq!(b.check, rig.health.borrow()["hook.broken"].detail);
    assert_eq!(b.backend, HookBackend::Command);
    assert_eq!(b.trigger, HookTrigger::OnLine);
    // The path only: an argument may be a secret.
    assert_eq!(b.target, missing.display().to_string());
    let o = hook_state(&rig, "off").unwrap();
    assert!(!o.enabled);
    assert_eq!(o.check, "disabled");
    let t = hook_state(&rig, "tell-me").unwrap();
    assert!(t.enabled);
    assert_eq!(t.check, "ok");
    assert_eq!(t.target, "/bin/sh");
    assert_eq!(t.last_run, None);
    rig.on_battery("rack", 90);
    let e = loop {
        let e = rig.finished().await;
        if field(&e, "hook") == "tell-me" {
            break e;
        }
    };
    until("the last run", || {
        hook_state(&rig, "tell-me").is_some_and(|h| h.last_run.is_some())
    })
    .await;
    let run = hook_state(&rig, "tell-me").unwrap().last_run.unwrap();
    assert_eq!(run.result, HookResult::Failed);
    assert_eq!(run.exit, Some(3));
    assert_eq!(run.at, e.at);
    assert_eq!(Some(run.duration_ms), field(&e, "duration_ms").as_u64());
    assert_eq!(run.http_status, None);
    rig.stop().await;
}

#[tokio::test]
async fn a_reload_that_changes_a_hook_drops_its_last_run_and_one_that_does_not_keeps_it() {
    let tmp = Tmp::new("states-reload");
    let s = tmp.script("h.sh", "exit 0");
    let other = tmp.script("other.sh", "exit 0");
    let first = hook("tell-me", HookTrigger::OnBattery, &s);
    let mut rig = Rig::start(vec![first.clone()]);
    rig.on_battery("rack", 90);
    rig.finished().await;
    until("the last run", || {
        hook_state(&rig, "tell-me").is_some_and(|h| h.last_run.is_some())
    })
    .await;
    // The same hook again, and one only switched off: the run stays.
    let mut off = first.clone();
    off.enabled = false;
    for same in [first.clone(), off] {
        rig.live.send(live(vec![same.clone()])).unwrap();
        until("the reload", || {
            hook_state(&rig, "tell-me").is_some_and(|h| h.enabled == same.enabled)
        })
        .await;
        assert!(hook_state(&rig, "tell-me").unwrap().last_run.is_some());
    }
    // A new target, a new trigger or a new backend under the same name is
    // another hook: its last run is not the old one's.
    let mut target = first.clone();
    target.argv = vec![other.clone()];
    let mut trigger = first.clone();
    trigger.trigger = HookTrigger::OnLine;
    let mut backend = first.clone();
    backend.argv = Vec::new();
    backend.http = Some(HttpHook::new("http://ntfy.example/x", None, None));
    for changed in [target, trigger, backend] {
        rig.live.send(live(vec![first.clone()])).unwrap();
        until("the first hook back", || {
            hook_state(&rig, "tell-me").is_some_and(|h| h.enabled && h.target == "/bin/sh")
        })
        .await;
        rig.on_battery("rack", 90);
        rig.finished().await;
        until("the last run", || {
            hook_state(&rig, "tell-me").is_some_and(|h| h.last_run.is_some())
        })
        .await;
        rig.live.send(live(vec![changed.clone()])).unwrap();
        until("the run to go", || {
            hook_state(&rig, "tell-me").is_some_and(|h| h.last_run.is_none())
        })
        .await;
    }
    rig.stop().await;
}

#[tokio::test]
async fn a_run_of_the_runner_is_the_last_run_too_and_a_removed_hook_leaves() {
    let mut stop = hook("stop-vms", HookTrigger::Shutdown, "x");
    stop.argv = Vec::new();
    stop.unit = Some("rupsd-stop-vms.service".into());
    let rig = Rig::start(vec![stop.clone()]);
    until("the state", || hook_state(&rig, "stop-vms").is_some()).await;
    let s = hook_state(&rig, "stop-vms").unwrap();
    assert_eq!(s.backend, HookBackend::Unit);
    assert_eq!(s.target, "rupsd-stop-vms.service");
    // The runner's `shutdown` hooks tell only through the event.
    let report = HookReport {
        result: HookResult::Timeout,
        exit: None,
        duration: Duration::from_millis(25_000),
        stdout: String::new(),
        stderr: String::new(),
        truncated: false,
        note: None,
        http_status: None,
        unit_result: Some("timeout".into()),
    };
    let e = events::hook_finished_report(&at(), "stop-vms", HookTrigger::Shutdown, &report);
    rig.send(e);
    until("the runner's run", || {
        hook_state(&rig, "stop-vms").is_some_and(|h| h.last_run.is_some())
    })
    .await;
    let run = hook_state(&rig, "stop-vms").unwrap().last_run.unwrap();
    assert_eq!(run.result, HookResult::Timeout);
    assert_eq!(run.unit_result.as_deref(), Some("timeout"));
    assert_eq!(run.duration_ms, 25_000);
    assert_eq!(run.exit, None);
    // A run of a hook that is not configured is not shown.
    rig.send(events::hook_finished_report(
        &at(),
        "gone",
        HookTrigger::OnLine,
        &report,
    ));
    rig.live.send(live(Vec::new())).unwrap();
    until("no hooks", || rig.states.borrow().is_empty()).await;
    rig.stop().await;
}

#[tokio::test]
async fn an_http_hook_shows_no_secret() {
    let tmp = Tmp::new("http-state");
    let token = tmp.path().join("token");
    std::fs::write(&token, "s3cret-token\n").unwrap();
    std::fs::set_permissions(&token, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let mut d = hook("tell-me", HookTrigger::OnBattery, "x");
    d.argv = Vec::new();
    d.http = Some(HttpHook::new(
        "http://user:pw@ntfy.example:8080/webhook-id-123?auth=tok#frag",
        Some(&token.display().to_string()),
        None,
    ));
    let rig = Rig::start(vec![d]);
    until("the check", || {
        hook_state(&rig, "tell-me").is_some_and(|h| h.check != "not checked yet")
    })
    .await;
    let s = hook_state(&rig, "tell-me").unwrap();
    assert_eq!(s.backend, HookBackend::Http);
    assert_eq!(s.target, "http://ntfy.example:8080/...");
    let wire = serde_json::to_string(&*rig.states.borrow()).unwrap();
    for secret in [
        "user",
        "pw",
        "webhook-id-123",
        "auth",
        "tok",
        "frag",
        "s3cret",
    ] {
        assert!(!wire.contains(secret), "{secret} in {wire}");
    }
    rig.stop().await;
}

// ---- `after` timers, on the paused clock -------------------------------

fn parsed_after(trigger: &str, after: &str) -> Result<Vec<HookDef>, String> {
    parsed(&format!(
        "    h:\n      on: {trigger}\n      after: {after}\n      command: [/bin/true]\n"
    ))
}

#[test]
fn after_is_read_on_the_three_triggers_that_have_an_opposite() {
    for t in ["on_battery", "low_battery", "comms_lost"] {
        let d = parsed_after(t, "5m").unwrap().remove(0);
        assert_eq!(d.after, Some(Duration::from_secs(300)), "{t}");
    }
    let d = parsed_after("on_battery", "90s").unwrap().remove(0);
    assert_eq!(d.after, Some(Duration::from_secs(90)));
}

#[test]
fn after_on_any_other_trigger_is_a_config_error() {
    for t in ["on_line", "comms_restored", "replace_battery", "overload"] {
        let e = parsed_after(t, "5m").unwrap_err();
        assert!(
            e.contains("actions.hooks.h.after")
                && e.contains("on_battery, low_battery and comms_lost"),
            "{t}: {e}"
        );
    }
}

#[test]
fn after_is_a_positive_duration() {
    for bad in ["soon", "5", "\"\"", "0s", "5 minutes"] {
        let e = parsed_after("on_battery", bad).unwrap_err();
        assert!(e.contains("actions.hooks.h.after"), "{bad}: {e}");
    }
    let e = parsed("    h:\n      on: on_battery\n      after: [5]\n      command: [/bin/true]\n")
        .unwrap_err();
    assert!(e.contains("actions.hooks.h.after"), "{e}");
}

fn after_hook(name: &str, trigger: HookTrigger, script: &str, after_s: u64) -> HookDef {
    HookDef {
        after: Some(Duration::from_secs(after_s)),
        rehearse: false,
        ..hook(name, trigger, script)
    }
}

/// Real time for the children to run: while this waits on the blocking
/// pool the paused clock does not jump.
async fn real_ms(ms: u64) {
    tokio::task::spawn_blocking(move || std::thread::sleep(Duration::from_millis(ms)))
        .await
        .unwrap();
}

/// Let the scheduler take what was just sent. It handles an event, a
/// reading or a reload on this runtime without blocking, so handing it
/// the thread is enough: no real time has to pass.
async fn take() {
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
}

/// Wait, in real time with the paused clock held, until `n` runs have
/// finished in all. A hook is a real process: a busy machine can take
/// seconds to run it, and moving the clock under a running hook would
/// time it out.
async fn runs_done(rig: &Rig, n: usize) {
    let end = std::time::Instant::now() + PATIENCE;
    while rig.done() < n {
        assert!(
            std::time::Instant::now() < end,
            "{} of {n} runs finished",
            rig.done()
        );
        real_ms(10).await;
    }
}

/// Move the paused clock, after what was just sent has been taken, and
/// wait for the runs the timers that came due started (a reading just
/// sent can make one due before the clock moves).
async fn adv(rig: &Rig, secs: u64) {
    let (before, done) = (state_of(rig).fired, rig.done());
    take().await;
    tokio::time::advance(Duration::from_secs(secs)).await;
    take().await;
    let started = state_of(rig)
        .fired
        .iter()
        .filter(|f| !before.contains(f))
        .count();
    runs_done(rig, done + started).await;
}

/// Wait, the paused clock held, until the log reads `want`.
async fn ran_is(tmp: &Tmp, want: &str) {
    let end = std::time::Instant::now() + PATIENCE;
    while tmp.read("ran") != want {
        assert!(
            std::time::Instant::now() < end,
            "the log is {:?}, not {want:?}",
            tmp.read("ran")
        );
        real_ms(10).await;
    }
}

fn logger(tmp: &Tmp) -> String {
    tmp.script(
        "h.sh",
        &format!(
            "echo \"$RUPSD_DEVICE $RUPSD_AFTER_S $RUPSD_TRIGGER\" >> {}/ran",
            tmp.path().display()
        ),
    )
}

impl Rig {
    fn comms_lost(&self, ups: &str) {
        self.send(events::comms_lost(
            ups,
            &at(),
            &LifecycleState::Online,
            None,
            None,
            Power::OnLine,
        ));
    }

    fn on_line(&self, ups: &str, confirmed: bool) {
        self.send(events::on_line(
            ups,
            &at(),
            Duration::from_secs(5),
            confirmed,
        ));
    }

    /// A snapshot read now, with the low-battery flag as given.
    fn low_flag(&self, ups: &str, on: bool) {
        let now = self.clock.boot_now();
        let mut v = view(ups, 0, if on { &[Flag::LowBattery] } else { &[] });
        if let Some(s) = v.snapshot.take() {
            let mut s = (*s).clone();
            s.read_at = now;
            v.snapshot = Some(Arc::new(s));
        }
        self.views.send_replace(vec![v]);
    }
}

/// Let the scheduler take what was just sent.
async fn settle() {
    take().await;
}

#[tokio::test(start_paused = true)]
async fn an_after_timer_fires_at_the_time_and_not_before() {
    let tmp = Tmp::new("after-time");
    let s = logger(&tmp);
    let rig = Rig::start(vec![after_hook("h", HookTrigger::OnBattery, &s, 300)]);
    rig.on_battery("rack", 90);
    settle().await;
    assert_eq!(tmp.read("ran"), "", "not at the trigger");
    adv(&rig, 299).await;
    assert_eq!(tmp.read("ran"), "", "not before the time");
    adv(&rig, 1).await;
    assert_eq!(tmp.read("ran"), "rack 300 on_battery\n");
    adv(&rig, 900).await;
    assert_eq!(tmp.read("ran"), "rack 300 on_battery\n", "once");
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn the_opposite_transition_drops_the_timer() {
    let tmp = Tmp::new("after-cancel-ob");
    let s = logger(&tmp);
    let rig = Rig::start(vec![after_hook("h", HookTrigger::OnBattery, &s, 300)]);
    rig.on_battery("rack", 90);
    adv(&rig, 100).await;
    rig.on_line("rack", false);
    adv(&rig, 100).await;
    rig.on_line("rack", true);
    adv(&rig, 600).await;
    assert_eq!(tmp.read("ran"), "");
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_blip_ends_the_timer_and_the_next_outage_fires_again() {
    let tmp = Tmp::new("after-blip");
    let s = logger(&tmp);
    let rig = Rig::start(vec![after_hook("h", HookTrigger::OnBattery, &s, 300)]);
    rig.on_battery("rack", 90);
    adv(&rig, 100).await;
    // The outage ended before ob_confirm: the engine says so with an
    // unconfirmed on_line, and that is the only one it sends.
    rig.on_line("rack", false);
    adv(&rig, 600).await;
    assert_eq!(tmp.read("ran"), "", "mains was back");
    assert!(state_of(&rig).is_empty(), "{:?}", state_of(&rig));
    rig.on_battery("rack", 90);
    adv(&rig, 299).await;
    assert_eq!(tmp.read("ran"), "", "counted from the new outage");
    adv(&rig, 1).await;
    assert_eq!(tmp.read("ran"), "rack 300 on_battery\n");
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn comms_restored_drops_a_comms_lost_timer() {
    let tmp = Tmp::new("after-comms");
    let s = logger(&tmp);
    let rig = Rig::start(vec![after_hook("h", HookTrigger::CommsLost, &s, 120)]);
    rig.comms_lost("rack");
    adv(&rig, 60).await;
    rig.send(events::comms_restored(
        "rack",
        &at(),
        Duration::from_secs(60),
    ));
    adv(&rig, 300).await;
    assert_eq!(tmp.read("ran"), "", "restored in time");
    rig.comms_lost("rack");
    adv(&rig, 119).await;
    assert_eq!(tmp.read("ran"), "");
    adv(&rig, 1).await;
    assert_eq!(tmp.read("ran"), "rack 120 comms_lost\n");
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn low_battery_clearing_drops_a_low_battery_timer() {
    let tmp = Tmp::new("after-low");
    let s = logger(&tmp);
    let rig = Rig::start(vec![after_hook("h", HookTrigger::LowBattery, &s, 60)]);
    rig.send(events::low_battery("rack", &at(), Some(8), false));
    rig.low_flag("rack", true);
    adv(&rig, 30).await;
    assert_eq!(tmp.read("ran"), "", "the flag still on keeps it pending");
    rig.low_flag("rack", false);
    adv(&rig, 100).await;
    assert_eq!(tmp.read("ran"), "", "cleared in time");
    rig.send(events::low_battery("rack", &at(), Some(8), false));
    rig.low_flag("rack", true);
    adv(&rig, 60).await;
    assert_eq!(tmp.read("ran"), "rack 60 low_battery\n");
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_ignored_low_battery_starts_no_timer() {
    let tmp = Tmp::new("after-low-ignored");
    let s = logger(&tmp);
    let rig = Rig::start(vec![after_hook("h", HookTrigger::LowBattery, &s, 60)]);
    rig.send(events::low_battery("rack", &at(), Some(8), true));
    adv(&rig, 300).await;
    assert_eq!(tmp.read("ran"), "");
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn timers_of_two_devices_are_independent() {
    let tmp = Tmp::new("after-two");
    let s = logger(&tmp);
    let rig = Rig::start(vec![after_hook("h", HookTrigger::OnBattery, &s, 300)]);
    rig.on_battery("a", 90);
    adv(&rig, 100).await;
    rig.on_battery("b", 90);
    adv(&rig, 100).await;
    rig.on_battery("c", 90);
    rig.on_line("c", true);
    adv(&rig, 100).await;
    assert_eq!(tmp.read("ran"), "a 300 on_battery\n");
    adv(&rig, 100).await;
    assert_eq!(tmp.read("ran"), "a 300 on_battery\nb 300 on_battery\n");
    adv(&rig, 1000).await;
    assert_eq!(tmp.read("ran").lines().count(), 2, "c was dropped");
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn the_device_filter_applies_to_a_timer() {
    let tmp = Tmp::new("after-filter");
    let s = logger(&tmp);
    let mut h = after_hook("h", HookTrigger::OnBattery, &s, 10);
    h.device = Some("b".into());
    let rig = Rig::start(vec![h]);
    rig.on_battery("a", 90);
    rig.on_battery("b", 90);
    adv(&rig, 10).await;
    assert_eq!(tmp.read("ran"), "b 10 on_battery\n");
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_new_outage_arms_the_timer_again() {
    let tmp = Tmp::new("after-again");
    let s = logger(&tmp);
    let rig = Rig::start(vec![after_hook("h", HookTrigger::OnBattery, &s, 60)]);
    rig.on_battery("rack", 90);
    adv(&rig, 60).await;
    rig.on_line("rack", true);
    adv(&rig, 10).await;
    rig.on_battery("rack", 90);
    adv(&rig, 59).await;
    assert_eq!(tmp.read("ran").lines().count(), 1);
    adv(&rig, 1).await;
    assert_eq!(tmp.read("ran").lines().count(), 2);
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_hook_without_after_still_runs_at_the_trigger() {
    let tmp = Tmp::new("after-plain");
    let s = logger(&tmp);
    let rig = Rig::start(vec![
        hook("now", HookTrigger::OnBattery, &s),
        after_hook("later", HookTrigger::OnBattery, &s, 60),
    ]);
    rig.on_battery("rack", 90);
    // Only the plain hook.
    ran_is(&tmp, "rack  on_battery\n").await;
    runs_done(&rig, 1).await;
    adv(&rig, 60).await;
    assert_eq!(tmp.read("ran").lines().count(), 2);
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_removed_device_drops_its_timers() {
    let tmp = Tmp::new("after-removed");
    let s = logger(&tmp);
    let rig = Rig::start(vec![after_hook("h", HookTrigger::OnBattery, &s, 300)]);
    rig.views
        .send_replace(vec![view("a", 0, &[]), view("b", 0, &[])]);
    settle().await;
    rig.on_battery("a", 90);
    rig.on_battery("b", 90);
    adv(&rig, 100).await;
    rig.views.send_replace(vec![view("b", 0, &[])]);
    adv(&rig, 300).await;
    assert_eq!(tmp.read("ran"), "b 300 on_battery\n");
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn hook_test_ignores_after() {
    let tmp = Tmp::new("after-test");
    let s = logger(&tmp);
    let rig = Rig::start(vec![after_hook("h", HookTrigger::OnBattery, &s, 300)]);
    // Not `test_hook`: its timeout would let the paused clock jump.
    let (reply, mut rx) = oneshot::channel();
    rig.tests
        .send(TestRequest {
            name: "h".into(),
            reply,
        })
        .await
        .unwrap();
    let end = std::time::Instant::now() + PATIENCE;
    let r = loop {
        match rx.try_recv() {
            Ok(r) => break r.unwrap(),
            Err(oneshot::error::TryRecvError::Empty) => {
                assert!(std::time::Instant::now() < end, "the run is not done");
                real_ms(10).await;
            }
            Err(e) => panic!("{e}"),
        }
    };
    assert_eq!(r["result"], "ok");
    assert_eq!(tmp.read("ran"), "  on_battery\n", "ran at once, no after_s");
    rig.stop().await;
}

// restart

fn state_of(rig: &Rig) -> PersistedHooks {
    rig.persist.borrow().clone()
}

#[tokio::test(start_paused = true)]
async fn a_restart_before_expiry_fires_once_at_the_original_time() {
    let tmp = Tmp::new("after-restart-pending");
    let s = logger(&tmp);
    let hooks = vec![after_hook("h", HookTrigger::OnBattery, &s, 300)];
    let rig = Rig::start(hooks.clone());
    let clock = rig.clock.clone();
    rig.on_battery("rack", 90);
    adv(&rig, 100).await;
    let kept = state_of(&rig);
    assert_eq!(kept.conditions.len(), 1, "{kept:?}");
    rig.stop().await;
    tokio::time::advance(Duration::from_secs(50)).await;
    let rig = Rig::start_full(hooks, Duration::from_millis(200), clock, kept);
    // The first reading after the restart: still on battery.
    rig.views
        .send_replace(vec![power_view(&rig, "rack", Power::OnBattery, &[])]);
    adv(&rig, 149).await;
    assert_eq!(tmp.read("ran"), "", "100 + 50 + 149 is 299 s in");
    adv(&rig, 1).await;
    assert_eq!(tmp.read("ran"), "rack 300 on_battery\n");
    adv(&rig, 1000).await;
    assert_eq!(tmp.read("ran").lines().count(), 1);
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_restart_after_the_time_fires_at_once_and_once() {
    let tmp = Tmp::new("after-restart-late");
    let s = logger(&tmp);
    let hooks = vec![after_hook("h", HookTrigger::OnBattery, &s, 300)];
    let rig = Rig::start(hooks.clone());
    let clock = rig.clock.clone();
    rig.on_battery("rack", 90);
    adv(&rig, 10).await;
    let kept = state_of(&rig);
    rig.stop().await;
    tokio::time::advance(Duration::from_secs(1000)).await;
    let rig = Rig::start_full(hooks, Duration::from_millis(200), clock, kept);
    // The first reading after the restart: still on battery.
    rig.views
        .send_replace(vec![power_view(&rig, "rack", Power::OnBattery, &[])]);
    ran_is(&tmp, "rack 300 on_battery\n").await;
    runs_done(&rig, 1).await;
    adv(&rig, 1000).await;
    assert_eq!(tmp.read("ran").lines().count(), 1);
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_restart_after_firing_does_not_fire_again() {
    let tmp = Tmp::new("after-restart-fired");
    let s = logger(&tmp);
    let hooks = vec![after_hook("h", HookTrigger::OnBattery, &s, 60)];
    let rig = Rig::start(hooks.clone());
    let clock = rig.clock.clone();
    rig.on_battery("rack", 90);
    adv(&rig, 60).await;
    assert_eq!(tmp.read("ran").lines().count(), 1);
    let kept = state_of(&rig);
    assert_eq!(kept.fired.len(), 1, "{kept:?}");
    assert_eq!(
        (
            kept.fired[0].hook.as_str(),
            &*kept.fired[0].device,
            kept.fired[0].trigger.as_str()
        ),
        ("h", "rack", "on_battery")
    );
    rig.stop().await;
    let rig = Rig::start_full(
        hooks.clone(),
        Duration::from_millis(200),
        clock.clone(),
        kept,
    );
    adv(&rig, 1000).await;
    assert_eq!(tmp.read("ran").lines().count(), 1);
    // The outage ends: the set is cleared and the next outage fires again.
    rig.on_line("rack", true);
    settle().await;
    assert!(state_of(&rig).is_empty(), "{:?}", state_of(&rig));
    rig.on_battery("rack", 90);
    adv(&rig, 60).await;
    assert_eq!(tmp.read("ran").lines().count(), 2);
    rig.stop().await;
}

// reload

#[tokio::test(start_paused = true)]
async fn a_changed_after_is_counted_from_the_condition_start() {
    let tmp = Tmp::new("after-reload-change");
    let s = logger(&tmp);
    let rig = Rig::start(vec![after_hook("h", HookTrigger::OnBattery, &s, 300)]);
    rig.on_battery("rack", 90);
    adv(&rig, 100).await;
    rig.live
        .send_replace(live(vec![after_hook("h", HookTrigger::OnBattery, &s, 150)]));
    adv(&rig, 49).await;
    assert_eq!(tmp.read("ran"), "", "100 + 49 is 149 s in");
    adv(&rig, 1).await;
    assert_eq!(tmp.read("ran"), "rack 150 on_battery\n");
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_longer_after_postpones_a_pending_timer() {
    let tmp = Tmp::new("after-reload-longer");
    let s = logger(&tmp);
    let rig = Rig::start(vec![after_hook("h", HookTrigger::OnBattery, &s, 300)]);
    rig.on_battery("rack", 90);
    adv(&rig, 100).await;
    rig.live.send_replace(live(vec![after_hook(
        "h",
        HookTrigger::OnBattery,
        &s,
        1000,
    )]));
    adv(&rig, 500).await;
    assert_eq!(tmp.read("ran"), "");
    adv(&rig, 400).await;
    assert_eq!(tmp.read("ran"), "rack 1000 on_battery\n");
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_shorter_after_that_has_already_passed_fires_at_once() {
    let tmp = Tmp::new("after-reload-passed");
    let s = logger(&tmp);
    let rig = Rig::start(vec![after_hook("h", HookTrigger::OnBattery, &s, 300)]);
    rig.on_battery("rack", 90);
    adv(&rig, 100).await;
    rig.live
        .send_replace(live(vec![after_hook("h", HookTrigger::OnBattery, &s, 50)]));
    ran_is(&tmp, "rack 50 on_battery\n").await;
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_removed_hook_drops_its_timer() {
    let tmp = Tmp::new("after-reload-removed");
    let s = logger(&tmp);
    let rig = Rig::start(vec![after_hook("h", HookTrigger::OnBattery, &s, 300)]);
    rig.on_battery("rack", 90);
    adv(&rig, 100).await;
    rig.live.send_replace(live(Vec::new()));
    adv(&rig, 500).await;
    assert_eq!(tmp.read("ran"), "");
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_removed_hook_forgets_that_it_fired() {
    let tmp = Tmp::new("after-reload-forget");
    let s = logger(&tmp);
    let rig = Rig::start(vec![after_hook("h", HookTrigger::OnBattery, &s, 60)]);
    rig.on_battery("rack", 90);
    adv(&rig, 60).await;
    assert_eq!(state_of(&rig).fired.len(), 1);
    rig.live.send_replace(live(Vec::new()));
    settle().await;
    assert!(state_of(&rig).fired.is_empty(), "{:?}", state_of(&rig));
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_hook_added_during_the_condition_counts_from_its_start() {
    let tmp = Tmp::new("after-reload-added");
    let s = logger(&tmp);
    let rig = Rig::start(Vec::new());
    rig.on_battery("rack", 90);
    adv(&rig, 200).await;
    rig.live
        .send_replace(live(vec![after_hook("h", HookTrigger::OnBattery, &s, 300)]));
    adv(&rig, 99).await;
    assert_eq!(tmp.read("ran"), "");
    adv(&rig, 1).await;
    assert_eq!(tmp.read("ran"), "rack 300 on_battery\n");
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_hook_added_when_no_condition_is_known_waits_for_a_trigger() {
    let tmp = Tmp::new("after-reload-unknown");
    let s = logger(&tmp);
    let rig = Rig::start(Vec::new());
    adv(&rig, 200).await;
    rig.live
        .send_replace(live(vec![after_hook("h", HookTrigger::OnBattery, &s, 10)]));
    adv(&rig, 500).await;
    assert_eq!(tmp.read("ran"), "");
    rig.on_battery("rack", 90);
    adv(&rig, 10).await;
    assert_eq!(tmp.read("ran"), "rack 10 on_battery\n");
    rig.stop().await;
}

// ---- restart with the world changed ------------------------------------------

/// A snapshot read now with the given power and flags.
fn power_view(rig: &Rig, ups: &str, power: Power, on: &[Flag]) -> DeviceView {
    let mut v = view(ups, 0, on);
    if let Some(s) = v.snapshot.take() {
        let mut s = (*s).clone();
        s.read_at = rig.clock.boot_now();
        s.status.power = power;
        v.snapshot = Some(Arc::new(s));
    }
    v
}

async fn restarted(tmp: &Tmp, trigger: HookTrigger, kept_for: u64) -> (Rig, String) {
    let s = logger(tmp);
    let hooks = vec![after_hook("h", trigger, &s, 300)];
    let rig = Rig::start(hooks.clone());
    let clock = rig.clock.clone();
    match trigger {
        HookTrigger::LowBattery => rig.send(events::low_battery("rack", &at(), Some(5), false)),
        HookTrigger::CommsLost => rig.comms_lost("rack"),
        _ => rig.on_battery("rack", 90),
    }
    adv(&rig, 10).await;
    let kept = state_of(&rig);
    rig.stop().await;
    tokio::time::advance(Duration::from_secs(kept_for)).await;
    (
        Rig::start_full(hooks, Duration::from_millis(200), clock, kept),
        s,
    )
}

#[tokio::test(start_paused = true)]
async fn a_restored_timer_waits_for_a_fresh_reading_and_is_dropped_if_mains_is_back() {
    let tmp = Tmp::new("after-restart-back");
    let (rig, _) = restarted(&tmp, HookTrigger::OnBattery, 1000).await;
    adv(&rig, 500).await;
    assert_eq!(tmp.read("ran"), "", "no reading yet: nothing fires");
    rig.views
        .send_replace(vec![power_view(&rig, "rack", Power::OnLine, &[])]);
    adv(&rig, 500).await;
    assert_eq!(tmp.read("ran"), "", "mains is back");
    assert!(state_of(&rig).is_empty(), "{:?}", state_of(&rig));
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_restored_timer_fires_once_a_fresh_reading_confirms_it() {
    let tmp = Tmp::new("after-restart-confirmed");
    let (rig, _) = restarted(&tmp, HookTrigger::OnBattery, 1000).await;
    adv(&rig, 5).await;
    assert_eq!(tmp.read("ran"), "");
    rig.views
        .send_replace(vec![power_view(&rig, "rack", Power::OnBattery, &[])]);
    adv(&rig, 1).await;
    assert_eq!(tmp.read("ran"), "rack 300 on_battery\n");
    adv(&rig, 1000).await;
    assert_eq!(tmp.read("ran").lines().count(), 1);
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_restored_low_battery_timer_is_dropped_when_the_flag_is_gone() {
    let tmp = Tmp::new("after-restart-low");
    let (rig, _) = restarted(&tmp, HookTrigger::LowBattery, 1000).await;
    rig.views
        .send_replace(vec![power_view(&rig, "rack", Power::OnBattery, &[])]);
    adv(&rig, 500).await;
    assert_eq!(tmp.read("ran"), "");
    assert!(state_of(&rig).is_empty(), "{:?}", state_of(&rig));
    rig.stop().await;
}

// ---- low battery as the engine reads it -----------------------------------------

#[tokio::test(start_paused = true)]
async fn shutdown_imminent_alone_holds_low_battery_and_clearing_it_drops_the_timer() {
    let tmp = Tmp::new("after-low-imminent");
    let s = logger(&tmp);
    let rig = Rig::start(vec![after_hook("h", HookTrigger::LowBattery, &s, 60)]);
    rig.send(events::low_battery("rack", &at(), Some(8), false));
    adv(&rig, 10).await;
    rig.views.send_replace(vec![power_view(
        &rig,
        "rack",
        Power::OnBattery,
        &[Flag::ShutdownImminent],
    )]);
    adv(&rig, 10).await;
    assert_eq!(state_of(&rig).conditions.len(), 1, "still low");
    adv(&rig, 40).await;
    assert_eq!(tmp.read("ran"), "rack 60 low_battery\n");
    // Cleared, then it can start again.
    rig.views
        .send_replace(vec![power_view(&rig, "rack", Power::OnBattery, &[])]);
    adv(&rig, 5).await;
    assert!(state_of(&rig).is_empty());
    rig.send(events::low_battery("rack", &at(), Some(8), false));
    adv(&rig, 60).await;
    assert_eq!(tmp.read("ran").lines().count(), 2);
    rig.stop().await;
}

// ---- devices no longer configured -----------------------------------------------

fn live_with(hooks: Vec<HookDef>, devices: &[&str]) -> Arc<Live> {
    let mut l = (*live(hooks)).clone();
    l.devices = devices.iter().map(|d| (*d).to_owned()).collect();
    Arc::new(l)
}

#[tokio::test(start_paused = true)]
async fn timers_of_a_device_that_is_not_configured_are_dropped_at_restore_and_reload() {
    let tmp = Tmp::new("after-unconfigured");
    let s = logger(&tmp);
    let hooks = vec![after_hook("h", HookTrigger::OnBattery, &s, 300)];
    let rig = Rig::start(hooks.clone());
    let clock = rig.clock.clone();
    rig.on_battery("old", 90);
    rig.on_battery("new", 90);
    adv(&rig, 10).await;
    let kept = state_of(&rig);
    assert_eq!(kept.conditions.len(), 2);
    rig.stop().await;
    // Restore: the config now knows only `new`.
    let rig = Rig::start_full_live(
        live_with(hooks.clone(), &["new"]),
        Duration::from_millis(200),
        clock,
        kept,
    );
    let k = state_of(&rig);
    assert_eq!(k.conditions.len(), 1, "{k:?}");
    assert_eq!(&*k.conditions[0].device, "new");
    // Reload: `new` goes too.
    rig.live.send_replace(live_with(hooks, &["other"]));
    adv(&rig, 1).await;
    assert!(state_of(&rig).is_empty(), "{:?}", state_of(&rig));
    rig.stop().await;
}

// ---- the http backend --------------------------------------------------------

#[test]
fn an_http_hook_is_read_with_its_defaults_and_its_options() {
    let d = parsed(
        "    h:\n      on: on_battery\n      http: {url: \"http://127.0.0.1:8080/a?b=c\"}\n",
    )
    .unwrap()
    .remove(0);
    assert_eq!(
        d.http,
        Some(HttpHook::new("http://127.0.0.1:8080/a?b=c", None, None))
    );
    assert!(d.argv.is_empty());
    assert_eq!(d.timeout, Duration::from_secs(10));
    let d = parsed(
        "    h:\n      on: on_battery\n      http: {url: \"https://ntfy.example/ups\", secret_file: /etc/rupsd/ntfy.token, timeout: 3s}\n",
    )
    .unwrap()
    .remove(0);
    assert_eq!(d.timeout, Duration::from_secs(3));
    assert_eq!(
        d.http.unwrap().secret_file.as_deref(),
        Some("/etc/rupsd/ntfy.token")
    );
    let d = parsed(
        "    h:\n      on: on_battery\n      timeout: 4s\n      http: {url: \"http://[::1]:9/\"}\n",
    )
    .unwrap()
    .remove(0);
    assert_eq!(d.timeout, Duration::from_secs(4));
}

#[test]
fn an_http_hook_with_a_bad_config_is_a_load_error_that_names_the_key() {
    let h = |http: &str| format!("    h:\n      on: on_battery\n      http: {http}\n");
    for (http, key, word) in [
        ("{url: \"ftp://x/\"}", "http.url", "http"),
        ("{url: \"x.example/a\"}", "http.url", "http"),
        ("{url: \"http://\"}", "http.url", "host"),
        ("{url: \"http:///path\"}", "http.url", "host"),
        ("{url: \"http://user:pw@x.example/\"}", "http.url", "user"),
        ("{url: \"http://user@x.example/\"}", "http.url", "user"),
        ("{url: \"http://x.example:99999/\"}", "http.url", "port"),
        ("{url: \"http://x ample/\"}", "http.url", "space"),
        ("{}", "http.url", "required"),
        ("{url: 5}", "http.url", "string"),
        ("\"http://x.example/\"", "http", "mapping"),
        (
            "{url: \"http://x/\", secret_file: relative.token}",
            "http.secret_file",
            "absolute",
        ),
        (
            "{url: \"http://x/\", secret_file: \"\"}",
            "http.secret_file",
            "absolute",
        ),
        ("{url: \"http://x/\", extra: 1}", "http.extra", "unknown"),
        (
            "{url: \"http://x/\", timeout: 0s}",
            "http.timeout",
            "between",
        ),
        (
            "{url: \"http://x/\", timeout: 2m}",
            "http.timeout",
            "between",
        ),
    ] {
        let e = err(&h(http));
        assert!(
            e.contains(&format!("actions.hooks.h.{key}")) && e.contains(word),
            "{http}: {e}"
        );
        assert!(
            !e.contains("pw"),
            "{http}: the error must not echo a password: {e}"
        );
    }
    let e = err(
        "    h:\n      on: on_battery\n      command: [/bin/true]\n      http: {url: \"http://x/\"}\n",
    );
    assert!(
        e.contains("actions.hooks.h") && e.contains("exactly one"),
        "{e}"
    );
    let e = err("    h:\n      on: on_battery\n");
    assert!(
        e.contains("actions.hooks.h") && e.contains("one of command, http or unit"),
        "{e}"
    );
    let e = err(
        "    h:\n      on: on_battery\n      timeout: 3s\n      http: {url: \"http://x/\", timeout: 3s}\n",
    );
    assert!(
        e.contains("actions.hooks.h.timeout") && e.contains("once"),
        "{e}"
    );
}

#[test]
fn an_http_hook_may_name_a_ca_file_that_is_added_to_the_system_roots() {
    let d = parsed(
        "    a:\n      on: on_battery\n      http: {url: \"https://gotify.lan/m\", ca_file: /etc/rupsd/lan-ca.pem}\n",
    )
    .unwrap()
    .remove(0);
    assert_eq!(
        d.http,
        Some(HttpHook::new(
            "https://gotify.lan/m",
            None,
            Some("/etc/rupsd/lan-ca.pem")
        ))
    );
    for bad in ["relative.pem", "\"\""] {
        let e = err(&format!(
            "    h:\n      on: on_battery\n      http: {{url: \"https://x/\", ca_file: {bad}}}\n"
        ));
        assert!(
            e.contains("actions.hooks.h.http.ca_file") && e.contains("absolute"),
            "{e}"
        );
    }
}

mod http_run {
    use super::*;
    use std::net::SocketAddr;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[derive(Clone)]
    enum Answer {
        Status(u16),
        Redirect(String),
        /// Accept, read, never answer.
        Silent,
        /// 100 and 102 interim answers, then this status.
        Interim(u16),
        /// A status line and headers ended by bare line feeds.
        BareLf(u16),
    }

    struct Server {
        addr: SocketAddr,
        requests: Arc<Mutex<Vec<String>>>,
        /// Connections that ended (the peer closed or reset).
        ended: Arc<AtomicUsize>,
        connections: Arc<AtomicUsize>,
    }

    impl Server {
        fn url(&self, path: &str) -> String {
            format!("http://{}{path}", self.addr)
        }
        fn count(&self) -> usize {
            self.requests.lock().unwrap().len()
        }
        fn last(&self) -> String {
            self.requests
                .lock()
                .unwrap()
                .last()
                .cloned()
                .expect("a request")
        }
    }

    async fn serve(answer: Answer) -> Server {
        serve_with(answer, false).await
    }

    /// One connection: read a request, record it, answer as told.
    async fn conn<S: AsyncRead + AsyncWrite + Unpin>(
        mut sock: S,
        reqs: Arc<Mutex<Vec<String>>>,
        ended: Arc<AtomicUsize>,
        answer: Answer,
    ) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 2048];
        loop {
            if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
                let want = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .and_then(|n| n.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if buf.len() >= end + 4 + want {
                    break;
                }
            }
            match sock.read(&mut chunk).await {
                Ok(0) | Err(_) => {
                    ended.fetch_add(1, Ordering::SeqCst);
                    return;
                }
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        reqs.lock()
            .unwrap()
            .push(String::from_utf8_lossy(&buf).into_owned());
        let reply = match &answer {
            Answer::Status(c) => {
                format!("HTTP/1.1 {c} X\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbody")
            }
            Answer::Redirect(to) => format!(
                "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ),
            Answer::Interim(c) => format!(
                "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 102 Processing\r\nX-A: b\r\n\r\nHTTP/1.1 {c} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ),
            Answer::BareLf(c) => format!("HTTP/1.1 {c} X\nContent-Length: 0\n\n"),
            Answer::Silent => loop {
                // Hold the connection until the client goes.
                match sock.read(&mut chunk).await {
                    Ok(0) | Err(_) => {
                        ended.fetch_add(1, Ordering::SeqCst);
                        return;
                    }
                    Ok(_) => {}
                }
            },
        };
        let _ = sock.write_all(reply.as_bytes()).await;
        let _ = sock.shutdown().await;
    }

    fn acceptor() -> tokio_rustls::TlsAcceptor {
        use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(include_bytes!(
            "../../../tests/fixtures/http-test-leaf.pem"
        ))
        .collect::<Result<_, _>>()
        .unwrap();
        let key = PrivateKeyDer::from_pem_slice(include_bytes!(
            "../../../tests/fixtures/http-test-leaf.key"
        ))
        .unwrap();
        #[allow(deprecated)]
        let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
        let cfg = tokio_rustls::rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap();
        tokio_rustls::TlsAcceptor::from(Arc::new(cfg))
    }

    async fn serve_with(answer: Answer, tls: bool) -> Server {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let s = Server {
            addr: l.local_addr().unwrap(),
            requests: Arc::default(),
            ended: Arc::default(),
            connections: Arc::default(),
        };
        let (reqs, ended, conns) = (s.requests.clone(), s.ended.clone(), s.connections.clone());
        let acceptor = tls.then(acceptor);
        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = l.accept().await else {
                    return;
                };
                conns.fetch_add(1, Ordering::SeqCst);
                let (reqs, ended, answer) = (reqs.clone(), ended.clone(), answer.clone());
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    match acceptor {
                        Some(a) => {
                            if let Ok(sock) = a.accept(sock).await {
                                conn(sock, reqs, ended, answer).await;
                            }
                        }
                        None => conn(sock, reqs, ended, answer).await,
                    }
                });
            }
        });
        s
    }

    fn http_hook(url: &str, secret_file: Option<&Path>, timeout: Duration) -> HookDef {
        HookDef {
            name: "tell-me".into(),
            trigger: HookTrigger::OnBattery,
            argv: Vec::new(),
            http: Some(HttpHook::new(
                url,
                secret_file.map(|p| p.display().to_string()).as_deref(),
                None,
            )),
            unit: None,
            timeout,
            enabled: true,
            device: None,
            after: None,
            rehearse: false,
        }
    }

    fn secret(tmp: &Tmp, text: &str, mode: u32) -> PathBuf {
        let p = tmp.path().join("token");
        std::fs::write(&p, text).unwrap();
        std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
        p
    }

    fn parts(raw: &str) -> (String, Vec<String>, Value) {
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        let mut lines = head.lines();
        let first = lines.next().unwrap().to_owned();
        let headers = lines.map(str::to_ascii_lowercase).collect();
        (
            first,
            headers,
            serde_json::from_str(body).expect("a JSON body"),
        )
    }

    const WAIT: Duration = PATIENCE;

    #[tokio::test]
    async fn one_post_carries_the_fields_as_a_flat_json_object() {
        let srv = serve(Answer::Status(204)).await;
        let mut rig = Rig::start(vec![http_hook(
            &srv.url("/hook/abc?k=v"),
            None,
            Duration::from_secs(5),
        )]);
        rig.on_battery("rack", 97);
        let e = rig.finished().await;
        assert_eq!(field(&e, "result"), "ok");
        assert_eq!(field(&e, "http_status"), 204);
        assert!(e.payload.get("exit").is_none(), "{e:?}");
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(srv.count(), 1, "one attempt");
        let (first, headers, body) = parts(&srv.last());
        assert_eq!(first, "POST /hook/abc?k=v HTTP/1.1");
        assert!(
            headers
                .iter()
                .any(|h| h == "content-type: application/json"),
            "{headers:?}"
        );
        assert!(
            headers.iter().any(|h| h == &format!("host: {}", srv.addr)),
            "{headers:?}"
        );
        assert!(
            !headers.iter().any(|h| h.starts_with("authorization")),
            "{headers:?}"
        );
        let o = body.as_object().unwrap();
        assert_eq!(body["hook"], "tell-me");
        assert_eq!(body["trigger"], "on_battery");
        assert_eq!(body["node"], "rack1");
        assert_eq!(body["device"], "rack");
        assert_eq!(body["power"], "on_battery");
        assert_eq!(body["battery_charge"], 97);
        assert_eq!(body["battery_runtime"], 1180);
        assert_eq!(body["dry_run"], true);
        assert!(body["timestamp"].is_string() && body["reason"].is_string());
        assert!(body["after_s"].is_null(), "{body}");
        for k in ["deadline_secs", "on_battery_secs"] {
            assert!(
                o.contains_key(k),
                "{k} is present, null when unknown: {body}"
            );
        }
        assert!(!o.contains_key("PATH") && !o.contains_key("test"), "{body}");
        assert!(
            o.values().all(|v| !v.is_object() && !v.is_array()),
            "flat: {body}"
        );
        rig.stop().await;
    }

    #[tokio::test]
    async fn a_test_run_says_so_and_returns_the_status() {
        let srv = serve(Answer::Status(200)).await;
        let rig = Rig::start(vec![http_hook(&srv.url("/"), None, Duration::from_secs(5))]);
        let (reply, rx) = oneshot::channel();
        rig.tests
            .send(TestRequest {
                name: "tell-me".into(),
                reply,
            })
            .await
            .unwrap();
        let r = tokio::time::timeout(WAIT, rx)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(r["result"], "ok");
        assert_eq!(r["http_status"], 200);
        assert_eq!(parts(&srv.last()).2["test"], true);
        rig.stop().await;
    }

    #[tokio::test]
    async fn the_bearer_comes_from_the_file_trimmed_and_is_read_at_each_call() {
        let tmp = Tmp::new("bearer");
        let srv = serve(Answer::Status(200)).await;
        let tok = secret(&tmp, "  tk_first-1\n", 0o600);
        let mut rig = Rig::start(vec![http_hook(
            &srv.url("/"),
            Some(&tok),
            Duration::from_secs(5),
        )]);
        rig.on_battery("u", 90);
        assert_eq!(field(&rig.finished().await, "result"), "ok");
        assert!(
            parts(&srv.last())
                .1
                .iter()
                .any(|h| h == "authorization: bearer tk_first-1")
        );
        secret(&tmp, "tk_second\r\n\r\n", 0o640);
        rig.on_battery("u", 90);
        assert_eq!(field(&rig.finished().await, "result"), "ok");
        assert!(
            parts(&srv.last())
                .1
                .iter()
                .any(|h| h == "authorization: bearer tk_second"),
            "{:?}",
            parts(&srv.last()).1
        );
        assert_eq!(srv.count(), 2);
        rig.stop().await;
    }

    #[tokio::test]
    async fn a_world_readable_or_missing_or_empty_secret_file_is_a_health_entry_not_a_start_failure()
     {
        let tmp = Tmp::new("badsecret");
        let srv = serve(Answer::Status(200)).await;
        let tok = secret(&tmp, "tk_world\n", 0o644);
        let mut rig = Rig::start(vec![http_hook(
            &srv.url("/"),
            Some(&tok),
            Duration::from_secs(5),
        )]);
        until("health", || {
            rig.health.borrow().contains_key("hook.tell-me")
        })
        .await;
        let h = rig.health.borrow().get("hook.tell-me").cloned().unwrap();
        assert_eq!(h.state, rupsd_types::HealthState::Degraded);
        assert!(
            h.detail.contains("secret_file") && h.detail.contains("readable"),
            "{}",
            h.detail
        );
        assert!(!h.detail.contains("tk_world"), "{}", h.detail);
        rig.on_battery("u", 90);
        let e = rig.finished().await;
        assert_eq!(field(&e, "result"), "failed");
        assert_eq!(srv.count(), 0, "it does not call out");
        // Fixed: the next run goes and clears the entry.
        secret(&tmp, "tk_world\n", 0o600);
        rig.on_battery("u", 90);
        assert_eq!(field(&rig.finished().await, "result"), "ok");
        until("health cleared", || {
            !rig.health.borrow().contains_key("hook.tell-me")
        })
        .await;
        for (text, why) in [("", "empty"), ("a b\n", "usable")] {
            secret(&tmp, text, 0o600);
            rig.on_battery("u", 90);
            let e = rig.finished().await;
            assert_eq!(field(&e, "result"), "failed", "{text:?}");
            assert_eq!(srv.count(), 1, "{text:?}: no call");
            assert!(
                rig.health
                    .borrow()
                    .get("hook.tell-me")
                    .is_some_and(|h| h.detail.contains(why)),
                "{text:?}: {:?}",
                rig.health.borrow()
            );
        }
        std::fs::remove_file(&tok).unwrap();
        rig.on_battery("u", 90);
        assert_eq!(field(&rig.finished().await, "result"), "failed");
        assert!(
            rig.health
                .borrow()
                .get("hook.tell-me")
                .is_some_and(|h| h.detail.contains("secret_file"))
        );
        rig.stop().await;
    }

    #[tokio::test]
    async fn anything_but_2xx_is_a_failure_with_the_status() {
        for code in [301u16, 400, 401, 404, 500, 503] {
            let srv = serve(Answer::Status(code)).await;
            let mut rig = Rig::start(vec![http_hook(&srv.url("/"), None, Duration::from_secs(5))]);
            rig.on_battery("u", 90);
            let e = rig.finished().await;
            assert_eq!(field(&e, "result"), "failed", "{code}");
            assert_eq!(field(&e, "http_status"), code);
            rig.stop().await;
        }
        for code in [200u16, 201, 202, 299] {
            let srv = serve(Answer::Status(code)).await;
            let mut rig = Rig::start(vec![http_hook(&srv.url("/"), None, Duration::from_secs(5))]);
            rig.on_battery("u", 90);
            let e = rig.finished().await;
            assert_eq!(field(&e, "result"), "ok", "{code}");
            assert_eq!(field(&e, "http_status"), code);
            rig.stop().await;
        }
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed() {
        let target = serve(Answer::Status(200)).await;
        let srv = serve(Answer::Redirect(target.url("/elsewhere"))).await;
        let mut rig = Rig::start(vec![http_hook(&srv.url("/"), None, Duration::from_secs(5))]);
        rig.on_battery("u", 90);
        let e = rig.finished().await;
        assert_eq!(field(&e, "result"), "failed");
        assert_eq!(field(&e, "http_status"), 302);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            target.connections.load(Ordering::SeqCst),
            0,
            "the target was never called"
        );
        rig.stop().await;
    }

    #[tokio::test]
    async fn a_server_that_never_answers_ends_at_the_timeout_and_the_request_is_stopped() {
        let srv = serve(Answer::Silent).await;
        let mut rig = Rig::start(vec![http_hook(&srv.url("/"), None, Duration::from_secs(1))]);
        let t = std::time::Instant::now();
        rig.on_battery("u", 90);
        let e = rig.finished().await;
        assert_eq!(field(&e, "result"), "timeout");
        assert!(e.payload.get("http_status").is_none());
        let took = t.elapsed();
        assert!(
            took >= Duration::from_millis(900) && took < Duration::from_secs(4),
            "{took:?}"
        );
        assert_eq!(srv.count(), 1, "one attempt");
        until("the connection closed", || {
            srv.ended.load(Ordering::SeqCst) == 1
        })
        .await;
        rig.stop().await;
    }

    #[tokio::test]
    async fn a_refused_connection_is_a_failure_without_a_status() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", l.local_addr().unwrap());
        drop(l);
        let mut rig = Rig::start(vec![http_hook(&url, None, Duration::from_secs(5))]);
        rig.on_battery("u", 90);
        let e = rig.finished().await;
        assert_eq!(field(&e, "result"), "failed");
        assert!(e.payload.get("http_status").is_none());
        rig.stop().await;
    }

    #[tokio::test]
    async fn https_to_a_plain_port_fails_and_does_not_fall_back_to_plain_text() {
        let srv = serve(Answer::Status(200)).await;
        let url = format!("https://{}/", srv.addr);
        let mut rig = Rig::start(vec![http_hook(&url, None, Duration::from_secs(1))]);
        rig.on_battery("u", 90);
        let e = rig.finished().await;
        // The plain server waits for a request that never comes.
        assert_ne!(field(&e, "result"), "ok");
        assert_eq!(srv.count(), 0);
        rig.stop().await;
    }

    fn with_ca(mut def: HookDef, ca: Option<&str>) -> HookDef {
        let h = def.http.take().unwrap();
        def.http = Some(HttpHook::new(&h.url, h.secret_file.as_deref(), ca));
        def
    }

    const CA: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/http-test-ca.pem"
    );

    #[tokio::test]
    async fn https_verifies_against_the_hooks_own_ca_added_to_the_system_roots() {
        let srv = serve_with(Answer::Status(200), true).await;
        let url = format!("https://{}/x", srv.addr);
        let mut rig = Rig::start(vec![with_ca(
            http_hook(&url, None, Duration::from_secs(5)),
            Some(CA),
        )]);
        rig.on_battery("u", 90);
        let e = rig.finished().await;
        assert_eq!(field(&e, "result"), "ok", "{e:?}");
        assert_eq!(field(&e, "http_status"), 200);
        assert_eq!(srv.count(), 1);
        assert!(parts(&srv.last()).0.starts_with("POST /x "));
        rig.stop().await;
    }

    #[tokio::test]
    async fn https_without_the_ca_fails_verification_and_sends_nothing() {
        let srv = serve_with(Answer::Status(200), true).await;
        let url = format!("https://{}/", srv.addr);
        let rig = Rig::start(vec![http_hook(&url, None, Duration::from_secs(5))]);
        let (reply, rx) = oneshot::channel();
        rig.tests
            .send(TestRequest {
                name: "tell-me".into(),
                reply,
            })
            .await
            .unwrap();
        let e = tokio::time::timeout(WAIT, rx)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(e["result"], "failed", "{e}");
        assert!(e["note"].as_str().unwrap().contains("TLS"), "{e}");
        assert_eq!(srv.count(), 0, "the request was never sent");
        rig.stop().await;
    }

    #[tokio::test]
    async fn https_to_a_name_the_certificate_does_not_cover_fails() {
        let srv = serve_with(Answer::Status(200), true).await;
        // The certificate is for 127.0.0.1 only.
        let url = format!("https://localhost:{}/", srv.addr.port());
        let rig = Rig::start(vec![with_ca(
            http_hook(&url, None, Duration::from_secs(5)),
            Some(CA),
        )]);
        let (reply, rx) = oneshot::channel();
        rig.tests
            .send(TestRequest {
                name: "tell-me".into(),
                reply,
            })
            .await
            .unwrap();
        let e = tokio::time::timeout(WAIT, rx)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(e["result"], "failed", "{e}");
        assert!(e["note"].as_str().unwrap().contains("TLS"), "{e}");
        assert_eq!(srv.count(), 0);
        rig.stop().await;
    }

    #[tokio::test]
    async fn a_bad_ca_file_is_a_health_entry_and_the_hook_does_not_call_out() {
        let tmp = Tmp::new("badca");
        let srv = serve_with(Answer::Status(200), true).await;
        let url = format!("https://{}/", srv.addr);
        let junk = tmp.path().join("ca.pem");
        std::fs::write(&junk, "not a certificate\n").unwrap();
        let junk = junk.display().to_string();
        let mut rig = Rig::start(vec![with_ca(
            http_hook(&url, None, Duration::from_secs(5)),
            Some(&junk),
        )]);
        until("health", || {
            rig.health.borrow().contains_key("hook.tell-me")
        })
        .await;
        assert!(
            rig.health.borrow()["hook.tell-me"]
                .detail
                .contains("ca_file"),
            "{:?}",
            rig.health.borrow()
        );
        rig.on_battery("u", 90);
        assert_eq!(field(&rig.finished().await, "result"), "failed");
        assert_eq!(srv.count(), 0);
        rig.stop().await;
    }

    #[tokio::test]
    async fn the_client_config_is_built_once_per_definition_not_per_call() {
        let srv = serve_with(Answer::Status(200), true).await;
        let url = format!("https://{}/", srv.addr);
        let def = with_ca(http_hook(&url, None, Duration::from_secs(5)), Some(CA));
        let h = def.http.clone().unwrap();
        let mut rig = Rig::start(vec![def]);
        for _ in 0..3 {
            rig.on_battery("u", 90);
            assert_eq!(field(&rig.finished().await, "result"), "ok");
        }
        assert_eq!(srv.count(), 3);
        // The scheduler works on clones of the definition: they share
        // one cell, so the count is that of the definition.
        assert_eq!(h.builds(), 1);
        rig.stop().await;
    }

    #[tokio::test]
    async fn interim_1xx_answers_are_skipped_to_the_final_status() {
        let srv = serve(Answer::Interim(204)).await;
        let mut rig = Rig::start(vec![http_hook(&srv.url("/"), None, Duration::from_secs(5))]);
        rig.on_battery("u", 90);
        let e = rig.finished().await;
        assert_eq!(field(&e, "result"), "ok", "{e:?}");
        assert_eq!(field(&e, "http_status"), 204);
        let srv = serve(Answer::Interim(500)).await;
        rig.live.send_replace(live(vec![http_hook(
            &srv.url("/"),
            None,
            Duration::from_secs(5),
        )]));
        rig.on_battery("u", 90);
        let e = rig.finished().await;
        assert_eq!(
            (field(&e, "result"), field(&e, "http_status")),
            (&json!("failed"), &json!(500))
        );
        rig.stop().await;
    }

    #[tokio::test]
    async fn a_status_line_ended_by_a_bare_line_feed_is_read() {
        let srv = serve(Answer::BareLf(200)).await;
        let mut rig = Rig::start(vec![http_hook(&srv.url("/"), None, Duration::from_secs(5))]);
        rig.on_battery("u", 90);
        let e = rig.finished().await;
        assert_eq!(field(&e, "result"), "ok", "{e:?}");
        assert_eq!(field(&e, "http_status"), 200);
        rig.stop().await;
    }

    #[test]
    fn debug_output_keeps_the_path_and_query_of_the_url_out() {
        let h = HttpHook::new(
            "https://hooks.example:8443/api/webhook/SECRETID?key=SECRETQ",
            Some("/etc/rupsd/t"),
            None,
        );
        let d = format!("{h:?}");
        assert!(!d.contains("SECRETID") && !d.contains("SECRETQ"), "{d}");
        assert!(d.contains("hooks.example:8443"), "{d}");
    }

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buf {
        type Writer = Buf;
        fn make_writer(&'a self) -> Buf {
            self.clone()
        }
    }

    #[tokio::test]
    async fn the_secret_is_in_no_event_no_log_no_error_and_no_debug_output() {
        let tmp = Tmp::new("nosecret");
        let token = "tk_SECRET_9f3a";
        let tok = secret(&tmp, &format!("{token}\n"), 0o600);
        let logs = Buf::default();
        // With one scoped subscriber alive, tracing computes the interest
        // of a callsite first hit on another thread from that thread's
        // (empty) default and caches it as disabled. A second one makes it
        // ask every live subscriber, this test's included.
        let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let _g = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(logs.clone())
                .with_max_level(tracing::Level::TRACE)
                .finish(),
        );
        let ok = serve(Answer::Status(200)).await;
        let bad = serve(Answer::Status(500)).await;
        let silent = serve(Answer::Silent).await;
        let gone = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            format!("http://{}/", l.local_addr().unwrap())
        };
        let mut seen = String::new();
        for url in [ok.url("/"), bad.url("/"), gone, silent.url("/")] {
            let def = http_hook(&url, Some(&tok), Duration::from_secs(1));
            seen.push_str(&format!("{def:?}"));
            let mut rig = Rig::start(vec![def]);
            rig.on_battery("u", 90);
            let e = rig.finished().await;
            seen.push_str(&format!("{e:?}"));
            let (reply, rx) = oneshot::channel();
            rig.tests
                .send(TestRequest {
                    name: "tell-me".into(),
                    reply,
                })
                .await
                .unwrap();
            seen.push_str(&format!(
                "{:?}",
                tokio::time::timeout(WAIT, rx).await.unwrap().unwrap()
            ));
            seen.push_str(&format!("{:?}", rig.health.borrow()));
            rig.stop().await;
        }
        let logged = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
        assert!(
            logged.contains("hook finished"),
            "the log was captured: {logged}"
        );
        assert!(
            !logged.contains(token) && !seen.contains(token),
            "{logged}\n{seen}"
        );
        assert!(
            ok.last()
                .to_ascii_lowercase()
                .contains(&token.to_ascii_lowercase()),
            "it was sent"
        );
    }
}

mod unit;
