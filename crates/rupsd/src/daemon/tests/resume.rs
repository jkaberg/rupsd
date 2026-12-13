//! A resume from suspend. The boot clock counts the sleep, readings
//! do not arrive during it, and the policy must not act on that gap. The
//! fake clock jumps the way a resume does (boot time and the suspended
//! total grow, tokio time does not).

use super::*;

const HOUR: Duration = Duration::from_secs(3600);

/// A 120 s countdown, so a commit before a fresh reading is plain to see.
fn slow(base: &str) -> String {
    format!("{base}policy:\n  grace: 120s\n")
}

/// The outage is on, the countdown running, and the host then sleeps for
/// an hour: `mains_back` says what the UPS reads on waking.
async fn slept_in_a_countdown(rig: &mut Rig, mains_back: bool) {
    rig.advance(4).await;
    rig.bus.add("1-5", sim_device(&ppc_outage()));
    rig.until(EventName::ShutdownPending, 60).await;
    rig.advance(3).await;
    assert_eq!(rig.count(EventName::ShutdownCommitted), 0);
    if mains_back {
        rig.bus.add("1-5", sim_device(&ppc()));
    }
    rig.clock.jump(HOUR);
}

#[tokio::test(start_paused = true)]
async fn a_sleep_longer_than_the_blind_limit_is_not_comms_lost_on_stale_data() {
    // (a) On line, with the opt-in blind rule at 10 minutes. The host
    // sleeps an hour; the first look after the wake sees the last
    // reading an hour old.
    let yaml = format!("{DRY}policy:\n  grace: 120s\n  blind_on_line_after: 10m\n");
    let mut rig = Rig::new("rs-a", Some(&yaml));
    let task = rig.start(FakeHost::new());
    rig.advance(20).await;
    rig.clock.jump(HOUR);
    rig.advance(1).await;
    assert_eq!(rig.count(EventName::HostResumed), 1, "{:?}", rig.names());
    rig.advance(60).await;
    assert_eq!(
        rig.count(EventName::SourceCritical),
        0,
        "stale data went critical: {:?}",
        rig.names()
    );
    assert_eq!(rig.count(EventName::ShutdownPending), 0);
    // Readings after the wake are stamped on the boot timeline, so the
    // device is not seen as silent for the length of the sleep.
    assert_eq!(rig.count(EventName::CommsLost), 0, "{:?}", rig.names());
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_countdown_that_ran_out_in_the_sleep_does_not_commit_with_mains_back() {
    // (b) The deadline passed while asleep; the UPS is on line again.
    let mut rig = Rig::new("rs-b", Some(&slow(DRY)));
    let task = rig.start(FakeHost::new());
    slept_in_a_countdown(&mut rig, true).await;
    rig.advance(2).await;
    assert_eq!(
        rig.count(EventName::ShutdownCommitted),
        0,
        "committed on stale data: {:?}",
        rig.names()
    );
    let e = rig.until(EventName::ShutdownCancelled, 30).await;
    assert_eq!(e.name, EventName::ShutdownCancelled);
    assert_eq!(rig.count(EventName::ShutdownCommitted), 0);
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn still_on_battery_after_the_sleep_the_original_countdown_commits() {
    // The battery drained while asleep: a fresh reading that is still on
    // battery finds the deadline past and commits then, not before.
    let mut rig = Rig::new("rs-b2", Some(&slow(DRY)));
    let task = rig.start(FakeHost::new());
    slept_in_a_countdown(&mut rig, false).await;
    let resumed = rig.until(EventName::HostResumed, 5).await;
    assert_eq!(payload(&resumed, "suspended_s"), &json!(3600));
    let done = rig.until(EventName::ShutdownCommitted, 30).await;
    assert_eq!(payload(&done, "mode"), &json!("dry_run"));
    assert_eq!(rig.count(EventName::ShutdownCancelled), 0);
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_live_commit_is_not_undone_by_a_resume() {
    let mut rig = Rig::new("rs-live", Some(&slow(ENABLED)));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::ActionCheckPassed, 20).await;
    rig.advance(3).await;
    rig.bus.add("1-5", sim_device(&ppc_outage()));
    let done = rig.until(EventName::ShutdownCommitted, 200).await;
    assert_eq!(payload(&done, "mode"), &json!("live"));
    rig.bus.add("1-5", sim_device(&ppc()));
    rig.clock.jump(HOUR);
    rig.advance(20).await;
    assert_eq!(rig.count(EventName::ShutdownCancelled), 0);
    assert_eq!(rig.logind.power_offs(), 1);
    rig.finish(task).await;
}

fn after_hook(rig: &Rig) -> String {
    let body = format!("echo ran >> {0}/ran", rig.dir.path().display());
    let s = hook_script(rig, "h.sh", &body);
    hook_yaml(HOOK_NODE, "late", "on_battery", &s, "      after: 10m\n")
}

#[tokio::test(start_paused = true)]
async fn an_after_timer_that_came_due_in_the_sleep_waits_for_a_reading() {
    // (c) Mains is back after the sleep: the hook must not run at all.
    let mut rig = Rig::new("rs-c", None);
    write_cfg(&rig, &after_hook(&rig));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(2).await;
    rig.bus.add("1-5", sim_device(&ppc_outage()));
    rig.until(EventName::OnBattery, 30).await;
    rig.advance(5).await;
    rig.bus.add("1-5", sim_device(&ppc()));
    rig.clock.jump(HOUR);
    rig.advance(30).await;
    assert_eq!(marker(&rig, "ran"), "", "{:?}", rig.names());
    assert_eq!(rig.count(EventName::HookFinished), 0);
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn an_after_timer_runs_once_a_fresh_reading_says_still_on_battery() {
    let mut rig = Rig::new("rs-c2", None);
    write_cfg(&rig, &after_hook(&rig));
    let task = rig.start(FakeHost::new());
    rig.until(EventName::DeviceAdded, 10).await;
    rig.advance(2).await;
    rig.bus.add("1-5", sim_device(&ppc_outage()));
    rig.until(EventName::OnBattery, 30).await;
    rig.advance(5).await;
    rig.clock.jump(HOUR);
    rig.until(EventName::HookFinished, 30).await;
    rig.advance(2).await;
    assert_eq!(marker(&rig, "ran"), "ran\n");
    in_order(&rig.names(), &["host_resumed", "hook_finished"]);
    rig.finish(task).await;
}

#[tokio::test(start_paused = true)]
async fn a_measured_value_is_aged_from_boot_not_from_the_driver_open() {
    // On battery at 90 % with the charge read once: its stamp counts
    // from boot like every other time, so it is not "stale" at once and
    // the source is not comms lost with no suspend at all.
    let mut rig = Rig::new("rs-ts", Some(DRY));
    shadow_profile(&rig, "status:\n  ignore_device_lb: true\n");
    let task = rig.start(FakeHost::new());
    rig.advance(4).await;
    rig.bus.add("1-5", sim_device(&ppc_outage_charge(90)));
    rig.until(EventName::OutageConfirmed, 60).await;
    // The charge was read a few seconds ago: far inside `stale_after`.
    rig.advance(3).await;
    assert_eq!(rig.count(EventName::CommsLost), 0, "{:?}", rig.names());
    assert_eq!(rig.count(EventName::SourceCritical), 0);
    rig.finish(task).await;
}
