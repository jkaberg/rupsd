//! The self-test rules end to end, on the simulated bus (it takes
//! the write and lets the test change report bytes mid-run) and the
//! paused clock. A self-test discharges the battery and reads like an
//! outage; it must neither start a shutdown nor hide a real one.

use super::*;

const START: &str = "test.battery.start.quick";

/// The PPC and the low transfer point the device does not report (170 V).
/// `more` goes under the device.
fn st_cfg(more: &str) -> String {
    format!(
        "schema: 1\nnode: testnode\ndevices:\n  ups:\n    match: {{ hid: {{ port: \"1-5\" }} }}\n    variables:\n      input.transfer.low: {{ value: 170 }}\n{more}"
    )
}

/// `st_cfg` with an `on_battery` and a `low_battery` hook that write to
/// `ran` in the rig's dir.
fn st_cfg_hooks(rig: &Rig, more: &str) -> String {
    let s = hook_script(
        rig,
        "h.sh",
        &format!(
            "echo \"$RUPSD_TRIGGER\" >> {}/ran",
            rig.dir.path().display()
        ),
    );
    format!(
        "{}actions:\n  hooks:\n    ob:\n      on: on_battery\n      command: [/bin/sh, {s}]\n    lb:\n      on: low_battery\n      command: [/bin/sh, {s}]\n",
        st_cfg(more)
    )
}

fn set(rig: &Rig, id: u8, bytes: &[u8]) {
    for kind in [ReportKind::Feature, ReportKind::Input] {
        rig.bus.set_report("1-5", kind, id, bytes);
    }
}

/// Status report 0x01: mains, low battery, discharging.
fn status(rig: &Rig, mains: bool, low: bool) {
    let (ac, chg, dis) = if mains { (1, 1, 0) } else { (0, 0, 1) };
    set(rig, 1, &[1, ac, u8::from(low), chg, dis, 1, 0, 0]);
}

/// The test result (0x24): 5 in progress, 1 passed.
fn result(rig: &Rig, code: u8) {
    set(rig, 0x24, &[0x24, code]);
}

/// Charge (percent) and runtime (seconds), report 0x06.
fn charge(rig: &Rig, pct: u8, runtime: u16) {
    let [lo, hi] = runtime.to_le_bytes();
    set(rig, 6, &[6, pct, lo, hi]);
}

/// Input voltage, report 0x31.
fn volts(rig: &Rig, v: u16) {
    let [lo, hi] = v.to_le_bytes();
    set(rig, 0x31, &[0x31, lo, hi]);
}

/// The device reports a test running, on battery, low battery on and
/// the charge dipping: everything an outage looks like.
fn testing(rig: &Rig) {
    result(rig, 5);
    status(rig, false, true);
    charge(rig, 20, 2000);
}

async fn ready(rig: &mut Rig) {
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(12).await;
}

async fn start_test(rig: &mut Rig) -> Value {
    rig.ask(&command_line("ups", START)).await
}

fn code(r: &Value) -> &Value {
    &r["error"]["code"]
}

async fn restart(
    rig: &mut Rig,
    task: tokio::task::JoinHandle<Result<(), StartupError>>,
) -> tokio::task::JoinHandle<Result<(), StartupError>> {
    rig.finish(task).await;
    rig.cancel = CancellationToken::new();
    let t = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    t
}

fn hold_of(st: &Value) -> Value {
    st["result"]["policy"]["sources"][0]["hold"].clone()
}

fn no_shutdown(rig: &Rig) {
    for n in [EventName::SourceCritical, EventName::ShutdownPending] {
        let hit: Vec<_> = rig.seen.iter().filter(|e| e.name == n).collect();
        assert!(hit.is_empty(), "{hit:?} in {:?}", rig.names());
    }
}

#[tokio::test(start_paused = true)]
async fn a_start_is_refused_on_battery() {
    let mut rig = Rig::new("st-ob", Some(&st_cfg("")));
    let task = rig.start(FakeHost::new());
    ready(&mut rig).await;
    status(&rig, false, false);
    rig.advance(6).await;
    let r = start_test(&mut rig).await;
    assert_eq!(code(&r), "on_battery", "{r}");
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_start_is_refused_on_a_device_with_no_runtime() {
    let cfg = st_cfg("").replace(
        "    variables:\n",
        "    variables:\n      battery.runtime: { remove: true }\n",
    );
    let mut rig = Rig::new("st-nort", Some(&cfg));
    let task = rig.start(FakeHost::new());
    ready(&mut rig).await;
    let r = start_test(&mut rig).await;
    assert_eq!(code(&r), "no_runtime", "{r}");
    let e = rig.until(EventName::DeviceCommand, 2).await;
    assert_eq!(payload(&e, "reason"), "no_runtime");
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_start_is_refused_while_a_test_runs() {
    let mut rig = Rig::new("st-inprog", Some(&st_cfg("")));
    let task = rig.start(FakeHost::new());
    ready(&mut rig).await;
    result(&rig, 5);
    rig.advance(6).await;
    let r = start_test(&mut rig).await;
    assert_eq!(code(&r), "in_progress", "{r}");
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_start_is_refused_while_a_shutdown_is_in_progress() {
    let mut rig = Rig::new("st-shut", Some(&st_cfg("")));
    let task = rig.start(FakeHost::new());
    ready(&mut rig).await;
    let r = rig
        .ask(r#"{"v":1,"id":"s","op":"shutdown","args":{"reason":"test"}}"#)
        .await;
    assert_eq!(r["ok"], json!(true), "{r}");
    rig.until(EventName::ShutdownCommitted, 10).await;
    let r = start_test(&mut rig).await;
    assert_eq!(code(&r), "shutdown_in_progress", "{r}");
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn one_start_a_day_and_a_restart_does_not_reset_it() {
    let mut rig = Rig::new("st-daily", Some(&st_cfg("")));
    let task = rig.start(FakeHost::new());
    ready(&mut rig).await;
    let r = start_test(&mut rig).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    rig.advance(3).await;
    let r = start_test(&mut rig).await;
    assert_eq!(code(&r), "daily_limit", "{r}");
    // Stopping a test is never limited.
    let r = rig.ask(&command_line("ups", "test.battery.stop")).await;
    assert_ne!(code(&r), "daily_limit", "{r}");
    let task = restart(&mut rig, task).await;
    rig.advance(12).await;
    let r = start_test(&mut rig).await;
    assert_eq!(code(&r), "daily_limit", "after a restart: {r}");
    let st = read_state(&rig);
    assert_eq!(st["self_test"]["starts"][0]["device"], "ups", "{st}");
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_normal_test_starts_no_countdown_and_runs_no_hook() {
    let mut rig = Rig::new("st-normal", None);
    write_cfg(&rig, &st_cfg_hooks(&rig, ""));
    let task = rig.start(FakeHost::new());
    ready(&mut rig).await;
    let r = start_test(&mut rig).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    testing(&rig);
    let e = rig.until(EventName::SelfTestStarted, 10).await;
    assert!(
        payload(&e, "origin")
            .as_str()
            .unwrap()
            .starts_with("control"),
        "{e:?}"
    );
    rig.advance(5).await;
    let st = rig.status().await;
    assert!(hold_of(&st)["ends_by"].is_number(), "{st}");
    // Long enough for low battery, the charge rule and on-battery hooks.
    rig.advance(20).await;
    result(&rig, 1);
    status(&rig, true, false);
    charge(&rig, 90, 2000);
    let e = rig.until(EventName::SelfTestFinished, 10).await;
    assert_eq!(payload(&e, "ended"), "flag_cleared", "{e:?}");
    assert_eq!(payload(&e, "result"), "passed", "{e:?}");
    assert!(payload(&e, "duration_s").as_u64().unwrap() >= 20, "{e:?}");
    rig.advance(30).await;
    no_shutdown(&rig);
    assert_eq!(rig.count(EventName::HookFinished), 0, "{:?}", rig.names());
    assert_eq!(marker(&rig, "ran"), "");
    assert!(hold_of(&rig.status().await).is_null());
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn mains_lost_during_a_test_ends_the_hold_and_the_held_hooks_fire() {
    let mut rig = Rig::new("st-lost", None);
    write_cfg(&rig, &st_cfg_hooks(&rig, ""));
    let task = rig.start(FakeHost::new());
    ready(&mut rig).await;
    assert_eq!(start_test(&mut rig).await["ok"], json!(true));
    testing(&rig);
    rig.until(EventName::SelfTestStarted, 10).await;
    rig.advance(10).await;
    no_shutdown(&rig);
    assert_eq!(rig.count(EventName::HookFinished), 0, "{:?}", rig.names());
    // Mains goes: below the 170 V transfer point.
    volts(&rig, 0);
    let e = rig.until(EventName::SelfTestFinished, 10).await;
    assert_eq!(payload(&e, "ended"), "input_lost", "{e:?}");
    // The normal rules at once: the device's low battery has held.
    let c = rig.until(EventName::SourceCritical, 5).await;
    assert_eq!(payload(&c, "rule"), "device_lb", "{c:?}");
    rig.until(EventName::ShutdownPending, 5).await;
    // The held hooks fire now that the outage is real.
    rig.advance(5).await;
    let ran = marker(&rig, "ran");
    assert!(
        ran.contains("on_battery") && ran.contains("low_battery"),
        "{ran:?}"
    );
    in_order(
        &rig.names(),
        &[
            "self_test_started",
            "on_battery",
            "self_test_finished",
            "hook_finished",
        ],
    );
    rig.finish(task).await;
}

/// `st_cfg` as the PowerWalker reports it: no low transfer point and no
/// nominal voltage, only the input voltage.
fn bare_cfg(more: &str) -> String {
    st_cfg(more).replace("      input.transfer.low: { value: 170 }\n", "")
}

#[tokio::test(start_paused = true)]
async fn mains_lost_ends_the_hold_on_a_device_with_no_transfer_point() {
    // Half the 230 V of the last reading on line: 100 V is mains gone.
    for (tag, v) in [("st-bare0", 0), ("st-bare100", 100)] {
        let mut rig = Rig::new(tag, Some(&bare_cfg("")));
        let task = rig.start(FakeHost::new());
        ready(&mut rig).await;
        assert_eq!(start_test(&mut rig).await["ok"], json!(true));
        testing(&rig);
        rig.until(EventName::SelfTestStarted, 10).await;
        // A sagging but present mains keeps the hold.
        volts(&rig, 200);
        rig.advance(10).await;
        no_shutdown(&rig);
        assert_eq!(rig.count(EventName::SelfTestFinished), 0, "{tag}");
        volts(&rig, v);
        let e = rig.until(EventName::SelfTestFinished, 10).await;
        assert_eq!(payload(&e, "ended"), "input_lost", "{tag}: {e:?}");
        rig.until(EventName::SourceCritical, 5).await;
        rig.finish(task).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_device_with_no_runtime_gets_no_hold_for_its_own_test() {
    let cfg = st_cfg("").replace(
        "    variables:\n",
        "    variables:\n      battery.runtime: { remove: true }\n",
    );
    let mut rig = Rig::new("st-nort-dev", Some(&cfg));
    let task = rig.start(FakeHost::new());
    ready(&mut rig).await;
    // The device starts a test on its own: on battery, charge high.
    result(&rig, 5);
    status(&rig, false, false);
    charge(&rig, 90, 0);
    rig.until(EventName::OnBattery, 10).await;
    rig.advance(5).await;
    // A real outage follows, the test result still reading in progress
    // and the input voltage stale: nothing could end a hold, and with no
    // runtime there is no floor under it.
    status(&rig, false, true);
    charge(&rig, 5, 0);
    let c = rig.until(EventName::SourceCritical, 15).await;
    assert_eq!(payload(&c, "rule"), "device_lb", "{c:?}");
    rig.until(EventName::ShutdownPending, 5).await;
    assert_eq!(
        rig.count(EventName::SelfTestStarted),
        0,
        "{:?}",
        rig.names()
    );
    assert!(hold_of(&rig.status().await).is_null());
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_test_that_never_clears_ends_at_the_cap() {
    let mut rig = Rig::new(
        "st-cap",
        Some(&st_cfg("    self_test:\n      hold_max: 20s\n")),
    );
    let task = rig.start(FakeHost::new());
    ready(&mut rig).await;
    assert_eq!(start_test(&mut rig).await["ok"], json!(true));
    testing(&rig);
    rig.until(EventName::SelfTestStarted, 10).await;
    let at = tokio::time::Instant::now();
    let e = rig.until(EventName::SelfTestFinished, 40).await;
    assert_eq!(payload(&e, "ended"), "cap", "{e:?}");
    assert_eq!(payload(&e, "result"), "in_progress", "{e:?}");
    let took = at.elapsed();
    assert!(took <= Duration::from_secs(21), "{took:?}");
    // Nothing before the cap, the normal rules from it.
    let c = rig.until(EventName::SourceCritical, 5).await;
    in_order(&rig.names(), &["self_test_finished", "source_critical"]);
    assert_eq!(rig.count(EventName::SourceCritical), 1);
    assert_eq!(payload(&c, "rule"), "device_lb", "{c:?}");
    // A test still reported does not start a second hold.
    rig.advance(30).await;
    assert_eq!(rig.count(EventName::SelfTestStarted), 1);
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn the_runtime_floor_starts_the_countdown_during_a_hold() {
    let mut rig = Rig::new("st-floor", Some(&st_cfg("")));
    let task = rig.start(FakeHost::new());
    ready(&mut rig).await;
    assert_eq!(start_test(&mut rig).await["ok"], json!(true));
    testing(&rig);
    rig.until(EventName::SelfTestStarted, 10).await;
    rig.advance(8).await;
    no_shutdown(&rig);
    // 30 s left: less than host_stop_time (60 s) and no hook budget.
    charge(&rig, 20, 30);
    let c = rig.until(EventName::SourceCritical, 15).await;
    assert_eq!(payload(&c, "rule"), "runtime", "{c:?}");
    rig.until(EventName::ShutdownCommitted, 5).await;
    assert_eq!(rig.count(EventName::SelfTestFinished), 0, "still held");
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_restart_ends_a_hold_it_cannot_tell_from_an_outage() {
    // No transfer point, no nominal voltage, and the last reading on line
    // went with the old process: nothing left to tell mains gone.
    let mut rig = Rig::new(
        "st-restart-bare",
        Some(&bare_cfg("    self_test:\n      hold_max: 120s\n")),
    );
    let task = rig.start(FakeHost::new());
    ready(&mut rig).await;
    assert_eq!(start_test(&mut rig).await["ok"], json!(true));
    testing(&rig);
    rig.until(EventName::SelfTestStarted, 10).await;
    rig.advance(5).await;
    no_shutdown(&rig);
    let task = restart(&mut rig, task).await;
    let e = rig.until(EventName::SelfTestFinished, 10).await;
    assert_eq!(payload(&e, "ended"), "no_reference", "{e:?}");
    let c = rig.until(EventName::SourceCritical, 5).await;
    assert_eq!(payload(&c, "rule"), "device_lb", "{c:?}");
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_restart_mid_hold_keeps_it_and_does_not_extend_it() {
    let mut rig = Rig::new(
        "st-restart",
        Some(&st_cfg("    self_test:\n      hold_max: 40s\n")),
    );
    let task = rig.start(FakeHost::new());
    ready(&mut rig).await;
    assert_eq!(start_test(&mut rig).await["ok"], json!(true));
    testing(&rig);
    rig.until(EventName::SelfTestStarted, 10).await;
    let began = tokio::time::Instant::now();
    rig.advance(5).await;
    let before = hold_of(&rig.status().await);
    assert!(before["ends_by"].is_number(), "{before}");
    let task = restart(&mut rig, task).await;
    rig.advance(3).await;
    let after = hold_of(&rig.status().await);
    assert_eq!(after, before, "the same hold, the same cap");
    rig.advance(10).await;
    no_shutdown(&rig);
    let e = rig.until(EventName::SelfTestFinished, 40).await;
    assert_eq!(payload(&e, "ended"), "cap", "{e:?}");
    let took = began.elapsed();
    assert!(took <= Duration::from_secs(42), "the cap moved: {took:?}");
    // Not announced twice.
    assert_eq!(
        rig.count(EventName::SelfTestStarted),
        1,
        "{:?}",
        rig.names()
    );
    rig.finish(task).await;
}
