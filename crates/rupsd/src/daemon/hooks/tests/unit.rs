//! The `unit` backend in the daemon, against a
//! fake system bus only.
use std::os::unix::fs::{MetadataExt, PermissionsExt};

use super::super::fake_systemd::{Bus, FakeSystemd};
use super::*;

fn unit_hook(name: &str, trigger: HookTrigger, unit: &str) -> HookDef {
    HookDef {
        argv: Vec::new(),
        unit: Some(unit.into()),
        ..hook(name, trigger, "/unused")
    }
}

fn units(fake: &Arc<FakeSystemd>, tmp: &Tmp) -> Units {
    Units::new(Arc::new(Bus(fake.clone())), tmp.path().join("hooks"))
}

fn rig(hooks: Vec<HookDef>, u: Units) -> Rig {
    Rig::start_units(
        live(hooks),
        Duration::from_millis(200),
        Arc::new(TokioClock::new(1_800_000_000)),
        PersistedHooks::default(),
        u,
    )
}

fn mode(p: &Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o7777
}

// ---- config ------------------------------------------------------------------

#[test]
fn a_unit_hook_is_read() {
    let d = parsed("    stop-vms:\n      on: shutdown\n      unit:\n        name: stop-vms.service\n      timeout: 30s\n")
        .unwrap()
        .remove(0);
    assert_eq!(d.unit.as_deref(), Some("stop-vms.service"));
    assert!(d.argv.is_empty() && d.http.is_none());
    assert_eq!(d.timeout, Duration::from_secs(30));
}

#[test]
fn a_unit_name_must_be_a_plain_service() {
    for bad in [
        "stop-vms",
        "stop-vms.timer",
        "vm@1.service",
        "vm@.service",
        "a/b.service",
        "a b.service",
    ] {
        let e = err(&format!(
            "    h:\n      on: shutdown\n      unit:\n        name: \"{bad}\"\n"
        ));
        assert!(e.contains("actions.hooks.h.unit.name"), "{bad}: {e}");
    }
    let e = err("    h:\n      on: shutdown\n      unit: stop-vms.service\n");
    assert!(e.contains("actions.hooks.h.unit"), "{e}");
    let e = err("    h:\n      on: shutdown\n      unit:\n        nam: x.service\n");
    assert!(e.contains("actions.hooks.h.unit.nam"), "{e}");
    let e = err("    h:\n      on: shutdown\n      unit: {}\n");
    assert!(
        e.contains("actions.hooks.h.unit.name") && e.contains("required"),
        "{e}"
    );
}

#[test]
fn a_hook_has_exactly_one_backend_with_unit_among_them() {
    let e = err(
        "    h:\n      on: shutdown\n      command: [/bin/true]\n      unit:\n        name: a.service\n",
    );
    assert!(e.contains("exactly one backend"), "{e}");
    let e = err(
        "    h:\n      on: shutdown\n      http:\n        url: http://h/x\n      unit:\n        name: a.service\n",
    );
    assert!(e.contains("exactly one backend"), "{e}");
    let e = err("    h:\n      on: shutdown\n");
    assert!(e.contains("unit"), "the message names every backend: {e}");
}

// ---- the context file ----------------------------------------------------------

#[test]
fn the_context_file_is_written_whole_with_its_modes() {
    let tmp = Tmp::new("ctx-modes");
    let dir = tmp.path().join("hooks");
    let p = write_context(&dir, "stop-vms", b"{\"a\":1}").unwrap();
    assert_eq!(p, dir.join("stop-vms.json"));
    assert_eq!(mode(&dir), 0o750);
    assert_eq!(mode(&p), 0o640);
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "{\"a\":1}");
    // A second write replaces the file by rename: a reader holding the
    // old one sees it whole, and no temporary file is left behind.
    let before = std::fs::metadata(&p).unwrap().ino();
    write_context(&dir, "stop-vms", b"{\"a\":2}").unwrap();
    assert_ne!(std::fs::metadata(&p).unwrap().ino(), before, "renamed in");
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "{\"a\":2}");
    assert_eq!(mode(&p), 0o640);
    let names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["stop-vms.json"]);
}

#[test]
fn a_context_directory_that_cannot_be_made_is_an_error() {
    let tmp = Tmp::new("ctx-bad");
    std::fs::write(tmp.path().join("file"), "").unwrap();
    assert!(write_context(&tmp.path().join("file/hooks"), "h", b"{}").is_err());
}

// ---- the scheduler ---------------------------------------------------------------

#[tokio::test]
async fn a_trigger_starts_the_unit_after_writing_the_context() {
    let tmp = Tmp::new("unit-run");
    let fake = FakeSystemd::ok();
    let mut rig = rig(
        vec![unit_hook("tell-me", HookTrigger::OnBattery, "tell.service")],
        units(&fake, &tmp),
    );
    rig.on_battery("rack", 97);
    let e = rig.finished().await;
    assert_eq!(field(&e, "result"), "ok");
    assert_eq!(field(&e, "unit_result"), "done");
    assert_eq!(fake.started(), 1);
    let calls = fake.calls();
    let at = |c: &str| calls.iter().rposition(|x| x == c).unwrap();
    assert!(
        at("props tell.service") < at("subscribe"),
        "checked before the run: {calls:?}"
    );
    assert!(at("subscribe") < at("start tell.service"), "{calls:?}");
    let ctx: Value =
        serde_json::from_str(&tmp.read("hooks/tell-me.json")).expect("the context is JSON");
    assert_eq!(ctx["hook"], "tell-me");
    assert_eq!(ctx["trigger"], "on_battery");
    assert_eq!(ctx["node"], "rack1");
    assert_eq!(ctx["device"], "rack");
    assert_eq!(ctx["battery_charge"], 97);
    assert_eq!(ctx["dry_run"], true);
    assert!(ctx.get("test").is_none(), "{ctx}");
    rig.stop().await;
}

#[tokio::test]
async fn a_failed_job_names_its_result() {
    let tmp = Tmp::new("unit-failed");
    let fake = FakeSystemd::ok();
    *fake.result.lock().unwrap() = Some("dependency");
    let mut rig = rig(
        vec![unit_hook("h", HookTrigger::OnBattery, "h.service")],
        units(&fake, &tmp),
    );
    rig.on_battery("u", 90);
    let e = rig.finished().await;
    assert_eq!(field(&e, "result"), "failed");
    assert_eq!(field(&e, "unit_result"), "dependency");
    rig.stop().await;
}

#[tokio::test]
async fn a_failed_check_is_a_degraded_health_entry_and_the_unit_is_not_started() {
    type Case = (&'static str, fn(&FakeSystemd), &'static str);
    let cases: [Case; 2] = [
        (
            "not-found",
            |f| f.props.lock().unwrap().as_mut().unwrap().load_state = "not-found".into(),
            "not-found",
        ),
        (
            "stop",
            |f| {
                f.props.lock().unwrap().as_mut().unwrap().timeout_stop_usec =
                    rupsd_action_host::USEC_INFINITY;
            },
            "TimeoutStopSec=infinity",
        ),
    ];
    for (tag, spoil, want) in cases {
        let tmp = Tmp::new(&format!("unit-check-{tag}"));
        let fake = FakeSystemd::ok();
        spoil(&fake);
        let mut rig = rig(
            vec![unit_hook("h", HookTrigger::OnBattery, "h.service")],
            units(&fake, &tmp),
        );
        let health = rig.health.clone();
        until("the health entry", || {
            health
                .borrow()
                .get("hook.h")
                .is_some_and(|h| h.detail.contains(want))
        })
        .await;
        assert_eq!(
            health.borrow()["hook.h"].state,
            rupsd_types::HealthState::Degraded
        );
        rig.on_battery("u", 90);
        let e = rig.finished().await;
        assert_eq!(field(&e, "result"), "failed", "{tag}");
        assert_eq!(fake.started(), 0, "{tag}: never started");
        assert!(tmp.read("hooks/h.json").is_empty(), "{tag}: no context");
        rig.stop().await;
    }
}

#[tokio::test]
async fn hook_test_on_a_unit_hook_runs_it_and_says_so_in_the_context() {
    let tmp = Tmp::new("unit-test");
    let fake = FakeSystemd::ok();
    let rig = rig(
        vec![unit_hook(
            "stop-vms",
            HookTrigger::OnBattery,
            "stop-vms.service",
        )],
        units(&fake, &tmp),
    );
    let r = test_hook(&rig, "stop-vms").await.unwrap();
    assert_eq!(r["result"], "ok");
    assert_eq!(r["unit_result"], "done");
    assert_eq!(fake.started(), 1);
    let ctx: Value = serde_json::from_str(&tmp.read("hooks/stop-vms.json")).unwrap();
    assert_eq!(ctx["test"], true);
    rig.stop().await;
}

#[tokio::test]
async fn the_check_does_not_ask_polkit_and_a_refused_start_degrades_until_a_run_succeeds() {
    let tmp = Tmp::new("unit-denied");
    let fake = FakeSystemd::ok();
    *fake.denied.lock().unwrap() = true;
    let rig = rig(
        vec![unit_hook(
            "stop-vms",
            HookTrigger::OnBattery,
            "stop-vms.service",
        )],
        units(&fake, &tmp),
    );
    let health = rig.health.clone();
    // The check passes: polkit is proven only by a start.
    let r = test_hook(&rig, "stop-vms").await.unwrap();
    assert_eq!(r["result"], "failed");
    let note = r["note"].as_str().unwrap().to_owned();
    for want in [
        "polkit",
        "rupsd hook scaffold stop-vms",
        "rupsd hook test stop-vms --yes",
    ] {
        assert!(note.contains(want), "{want}: {note}");
    }
    assert_eq!(fake.started(), 1, "the check let it start");
    until("the health entry", || {
        health
            .borrow()
            .get("hook.stop-vms")
            .is_some_and(|h| h.detail.contains("polkit"))
    })
    .await;
    assert_eq!(
        health.borrow()["hook.stop-vms"].state,
        rupsd_types::HealthState::Degraded
    );
    // The rule is installed: the next run succeeds and the entry goes.
    *fake.denied.lock().unwrap() = false;
    let r = test_hook(&rig, "stop-vms").await.unwrap();
    assert_eq!(r["result"], "ok");
    until("the entry clears", || {
        !health.borrow().contains_key("hook.stop-vms")
    })
    .await;
    rig.stop().await;
}

/// Deny the first run of `stop-vms` and wait for its health entry.
async fn denied_rig(tag: &str) -> (Tmp, Arc<FakeSystemd>, Rig) {
    let tmp = Tmp::new(tag);
    let fake = FakeSystemd::ok();
    *fake.denied.lock().unwrap() = true;
    let rig = rig(
        vec![unit_hook(
            "stop-vms",
            HookTrigger::OnBattery,
            "stop-vms.service",
        )],
        units(&fake, &tmp),
    );
    assert_eq!(
        test_hook(&rig, "stop-vms").await.unwrap()["result"],
        "failed"
    );
    let health = rig.health.clone();
    until("the denied entry", || {
        health.borrow().contains_key("hook.stop-vms")
    })
    .await;
    (tmp, fake, rig)
}

#[tokio::test]
async fn a_denied_hook_that_is_disabled_removed_or_switched_is_not_degraded() {
    let changes: [fn(&mut HookDef); 4] = [
        |d| d.enabled = false,
        |d| d.name = "renamed".into(),
        |d| {
            d.unit = None;
            d.argv = vec!["/bin/true".into()];
        },
        |d| d.trigger = HookTrigger::Overload,
    ];
    for (i, change) in changes.into_iter().enumerate() {
        let (_tmp, _fake, rig) = denied_rig(&format!("unit-prune-{i}")).await;
        let mut d = unit_hook("stop-vms", HookTrigger::OnBattery, "stop-vms.service");
        change(&mut d);
        let keep = d.enabled && d.name == "stop-vms" && d.unit.is_some();
        rig.live.send_replace(live(vec![d]));
        let health = rig.health.clone();
        if keep {
            // Still the same unit hook: the denial stands.
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(health.borrow().contains_key("hook.stop-vms"));
        } else {
            until("the entry goes", || {
                !health.borrow().contains_key("hook.stop-vms")
            })
            .await;
        }
        rig.stop().await;
    }
    let (_tmp, _fake, rig) = denied_rig("unit-prune-gone").await;
    rig.live.send_replace(live(vec![]));
    let health = rig.health.clone();
    until("the entry goes", || {
        !health.borrow().contains_key("hook.stop-vms")
    })
    .await;
    rig.stop().await;
}

#[tokio::test]
async fn an_accepted_start_clears_the_denial_even_when_the_job_fails() {
    let (_tmp, fake, rig) = denied_rig("unit-accepted").await;
    *fake.denied.lock().unwrap() = false;
    *fake.result.lock().unwrap() = Some("failed");
    let r = test_hook(&rig, "stop-vms").await.unwrap();
    assert_eq!(r["result"], "failed");
    let health = rig.health.clone();
    until("the denial clears", || {
        !health.borrow().contains_key("hook.stop-vms")
    })
    .await;
    rig.stop().await;
}

#[tokio::test]
async fn a_denied_run_outside_the_scheduler_is_published_at_once() {
    let tmp = Tmp::new("unit-staged-denied");
    let fake = FakeSystemd::ok();
    let u = units(&fake, &tmp);
    let def = unit_hook("stop-vms", HookTrigger::Shutdown, "stop-vms.service");
    let rig = rig(vec![def.clone()], u.clone());
    let health = rig.health.clone();
    // Let the first check settle, so only the run can publish.
    tokio::time::sleep(Duration::from_millis(300)).await;
    *fake.denied.lock().unwrap() = true;
    let ev = HookEvent {
        trigger: HookTrigger::Shutdown,
        device: None,
        timestamp: "2026-12-10T00:00:00Z".into(),
        reason: "r".into(),
        dry_run: false,
        deadline_secs: None,
        power: None,
        charge: None,
        runtime: None,
        on_battery_secs: None,
        after_s: None,
        test: false,
    };
    // As the runner's `shutdown` hook does, with the same units.
    let (report, _) = run_checked(&def, "rack1", &ev, Duration::from_millis(200), &u).await;
    assert_eq!(report.result, HookResult::Failed);
    tokio::time::timeout(Duration::from_secs(3), async {
        while !health.borrow().contains_key("hook.stop-vms") {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("published long before the 30 s recheck");
    rig.stop().await;
}

#[tokio::test]
async fn a_hook_whose_check_has_not_answered_is_not_checked_yet() {
    let tmp = Tmp::new("unit-unchecked");
    let fake = FakeSystemd::ok();
    *fake.hang_props.lock().unwrap() = true;
    let rig = rig(
        vec![unit_hook(
            "stop-vms",
            HookTrigger::Shutdown,
            "stop-vms.service",
        )],
        units(&fake, &tmp),
    );
    until("the state", || hook_state(&rig, "stop-vms").is_some()).await;
    assert_eq!(
        hook_state(&rig, "stop-vms").unwrap().check,
        "not checked yet"
    );
    rig.stop().await;
}
