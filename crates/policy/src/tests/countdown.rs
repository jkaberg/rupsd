//! Countdown, commit, restore.
use super::*;
use rupsd_types::{ActionProgress, CommitRecord, Rfc3339, Stage};

fn ccfg(grace: u64, live: bool) -> PolicyConfig {
    PolicyConfig {
        grace: Duration::from_secs(grace),
        boot_id: "boot1".into(),
        live,
        ..cfgs(None, &[])
    }
}

fn up(name: &str, v: DeviceView, at: u64) -> (Input, u64) {
    (Input::SourceUpdated(src(name, v)), at)
}

/// Join on line at 1, then low on battery at 2: critical at 2.
fn outage() -> Vec<(Input, u64)> {
    vec![
        (Input::SourceJoined(src("a", ol("a", 1))), 1),
        up("a", ob_low("a", 2), 2),
    ]
}

fn commits(d: &[Decision]) -> Vec<&Decision> {
    d.iter()
        .filter(|d| matches!(d, Decision::Commit { .. }))
        .collect()
}

fn cancels(d: &[Decision]) -> usize {
    d.iter()
        .filter(|d| matches!(d, Decision::Cancelled { .. }))
        .count()
}

fn rec(mode_live: bool, boot: &str) -> CommitRecord {
    let at = Rfc3339("2026-12-09T10:00:00Z".into());
    if mode_live {
        CommitRecord::Live {
            boot_id: boot.into(),
            reason: "a: charge".into(),
            committed_at: at,
            committed_boottime: None,
            hook_budget_ms: None,
            early_starts: 0,
            actions: [(
                "poweroff".to_string(),
                ActionProgress {
                    stage: Stage::PowerOff,
                    attempts: 2,
                    done: false,
                    last_error: None,
                },
            )]
            .into(),
        }
    } else {
        CommitRecord::DryRun {
            boot_id: boot.into(),
            reason: "a: charge".into(),
            committed_at: at,
        }
    }
}

#[test]
fn critical_starts_countdown_with_pending_and_state() {
    let (e, d) = run(Engine::new(ccfg(10, true)), outage());
    assert!(d.contains(&Decision::Critical));
    let p = d
        .iter()
        .find_map(|d| match d {
            Decision::ShutdownPending {
                sources,
                grace,
                commit_at,
                ..
            } => Some((sources.clone(), *grace, *commit_at)),
            _ => None,
        })
        .expect("shutdown_pending");
    assert_eq!(p, (vec![Arc::from("a")], Duration::from_secs(10), t(12)));
    assert!(commits(&d).is_empty());
    let c = e.policy_state().countdown.expect("countdown set");
    assert_eq!(c.ends_at, t(12));
    assert!(e.policy_state().commit.is_none());
}

#[test]
fn countdown_ends_in_one_live_commit() {
    let mut ins = outage();
    ins.push((Input::Tick, 11));
    ins.push((Input::Tick, 12));
    ins.push((Input::Tick, 13));
    let (e, d) = run(Engine::new(ccfg(10, true)), ins);
    let c = commits(&d);
    assert_eq!(c.len(), 1);
    assert!(matches!(
        c[0],
        Decision::Commit { boot_id, mode: CommitMode::Live, at, .. }
            if boot_id == "boot1" && *at == t(12)
    ));
    assert!(e.policy_state().countdown.is_none());
    let ci = e.commit_info().expect("commit");
    assert_eq!(
        (ci.mode, ci.boot_id.as_str(), ci.at),
        (CommitMode::Live, "boot1", t(12))
    );
}

#[test]
fn mains_return_during_countdown_cancels_without_commit() {
    let mut ins = outage();
    ins.push(up("a", ol("a", 6), 6));
    ins.push((Input::Tick, 20));
    let (e, d) = run(Engine::new(ccfg(10, true)), ins);
    assert_eq!(cancels(&d), 1);
    assert!(d.iter().any(
        |x| matches!(x, Decision::Cancelled { after, .. } if *after == Duration::from_secs(4))
    ));
    assert!(commits(&d).is_empty());
    assert!(e.policy_state().countdown.is_none());
}

#[test]
fn mains_return_after_commit_does_not_cancel() {
    let mut ins = outage();
    ins.push((Input::Tick, 12));
    ins.push(up("a", ol("a", 13), 13));
    ins.push((Input::Tick, 14));
    let (e, d) = run(Engine::new(ccfg(10, true)), ins);
    assert_eq!(commits(&d).len(), 1);
    assert_eq!(cancels(&d), 0);
    assert_eq!(e.commit_info().unwrap().mode, CommitMode::Live);
}

#[test]
fn one_live_commit_per_boot_even_with_repeated_critical_edges() {
    let mut ins = outage();
    ins.push((Input::Tick, 12));
    ins.push(up("a", ol("a", 13), 13));
    ins.push(up("a", ob_low("a", 14), 14));
    ins.push((Input::Tick, 30));
    ins.push(up("a", ol("a", 31), 31));
    ins.push(up("a", ob_low("a", 32), 32));
    ins.push((Input::Tick, 60));
    let (_, d) = run(Engine::new(ccfg(10, true)), ins);
    assert_eq!(commits(&d).len(), 1);
}

#[test]
fn grace_zero_commits_on_the_critical_step() {
    let (_, d) = run(Engine::new(ccfg(0, true)), outage());
    let kinds: Vec<_> = d
        .iter()
        .filter(|d| {
            matches!(
                d,
                Decision::Critical | Decision::ShutdownPending { .. } | Decision::Commit { .. }
            )
        })
        .collect();
    assert_eq!(kinds.len(), 3);
    assert!(matches!(kinds[0], Decision::Critical));
    assert!(matches!(kinds[1], Decision::ShutdownPending { .. }));
    assert!(matches!(kinds[2], Decision::Commit { at, .. } if *at == t(2)));
}

#[test]
fn forced_shutdown_runs_countdown_then_commits() {
    let (e, d) = run(
        Engine::new(ccfg(5, true)),
        vec![
            (Input::SourceJoined(src("a", ol("a", 1))), 1),
            (Input::ForceShutdown, 2),
            (Input::Tick, 6),
            (Input::Tick, 7),
        ],
    );
    assert!(commits(&d).len() == 1);
    assert!(d.iter().any(
        |x| matches!(x, Decision::ShutdownPending { reason, .. } if reason.contains("forced"))
    ));
    // mains state is irrelevant once forced
    let (_, d2) = e.step(Input::SourceUpdated(src("a", ol("a", 8))), t(8));
    assert_eq!(cancels(&d2), 0);
}

#[test]
fn forced_countdown_is_not_cancelled_by_mains() {
    let (_, d) = run(
        Engine::new(ccfg(5, true)),
        vec![
            (Input::SourceJoined(src("a", ol("a", 1))), 1),
            (Input::ForceShutdown, 2),
            up("a", ol("a", 3), 3),
            (Input::Tick, 8),
        ],
    );
    assert_eq!(cancels(&d), 0);
    assert_eq!(commits(&d).len(), 1);
}

#[test]
fn dry_run_commit_is_published_but_does_not_count() {
    let mut ins = outage();
    ins.push((Input::Tick, 12));
    let (e, d) = run(Engine::new(ccfg(10, false)), ins);
    assert!(matches!(
        commits(&d)[..],
        [Decision::Commit {
            mode: CommitMode::DryRun,
            ..
        }]
    ));
    assert_eq!(e.commit_info().unwrap().mode, CommitMode::DryRun);
    // mains returns, a second outage: dry-run commits again, still dry-run
    let (e, d) = run(
        e,
        vec![
            up("a", ol("a", 13), 13),
            up("a", ob_low("a", 14), 14),
            (Input::Tick, 30),
        ],
    );
    assert!(matches!(
        commits(&d)[..],
        [Decision::Commit {
            mode: CommitMode::DryRun,
            ..
        }]
    ));
    drop(e);
}

#[test]
fn restored_live_same_boot_resumes_with_a_commit() {
    let (e, d) = Engine::new(ccfg(10, true)).step(Input::RestoreCommit(rec(true, "boot1")), t(1));
    assert!(matches!(
        commits(&d)[..],
        [Decision::Commit { boot_id, mode: CommitMode::Live, reason, .. }]
            if boot_id == "boot1" && reason == "a: charge"
    ));
    assert_eq!(e.commit_info().unwrap().mode, CommitMode::Live);
    // and no second live commit this boot
    let (_, d) = run(e, outage());
    assert!(commits(&d).is_empty());
}

#[test]
fn restored_live_other_boot_is_cleared_never_committed() {
    let (e, d) = Engine::new(ccfg(0, true)).step(Input::RestoreCommit(rec(true, "old")), t(1));
    assert!(commits(&d).is_empty());
    assert!(d.iter().any(|x| matches!(x, Decision::PreviousBootShutdown { prev_boot_id, reason, .. } if prev_boot_id == "old" && reason == "a: charge")));
    assert!(e.commit_info().is_none());
    // this boot may still commit on its own
    let (_, d) = run(e, outage());
    assert_eq!(commits(&d).len(), 1);
}

#[test]
fn empty_configured_boot_id_never_matches_a_record() {
    let mut cfg = ccfg(0, true);
    cfg.boot_id = String::new();
    let (e, d) = Engine::new(cfg).step(Input::RestoreCommit(rec(true, "")), t(1));
    assert!(commits(&d).is_empty());
    assert!(
        d.iter()
            .any(|x| matches!(x, Decision::PreviousBootShutdown { .. }))
    );
    assert!(e.commit_info().is_none());
}

#[test]
fn restored_dry_run_is_never_resumed_live() {
    for boot in ["boot1", "old"] {
        // even if the config has since gone live
        let (e, d) = Engine::new(ccfg(10, true)).step(Input::RestoreCommit(rec(false, boot)), t(1));
        assert!(commits(&d).is_empty(), "{boot}");
        assert!(e.commit_info().is_none(), "{boot}");
        let (_, d) = run(e, vec![(Input::Tick, 50)]);
        assert!(commits(&d).is_empty(), "{boot}");
    }
}

#[test]
fn commit_projection_comes_from_the_callers_record_never_1970() {
    let mut ins = outage();
    ins.push((Input::Tick, 12));
    let (e, _) = run(Engine::new(ccfg(10, true)), ins);
    assert!(e.policy_state().commit.is_none());
    let r = rec(true, "boot1");
    let ps = e.policy_state_with(Some(r.clone()));
    assert_eq!(ps.commit, Some(r));
    assert!(!format!("{ps:?}").contains("1970"));
    assert!(!format!("{:?}", e.policy_state()).contains("1970"));
}

#[test]
fn same_boot_dry_run_record_cleared_is_reported() {
    let (_, d) = Engine::new(ccfg(10, true)).step(Input::RestoreCommit(rec(false, "boot1")), t(1));
    assert!(d.iter().any(
        |x| matches!(x, Decision::DryRunRecordCleared { reason, .. } if reason == "a: charge")
    ));
}

#[test]
fn mode_live_after_dry_run_commit_starts_a_fresh_countdown() {
    let mut ins = outage();
    ins.push((Input::Tick, 12));
    let (e, d) = run(Engine::new(ccfg(10, false)), ins);
    assert_eq!(commits(&d).len(), 1);
    let (e, d) = e.step(Input::Mode(CommitMode::Live), t(13));
    assert!(commits(&d).is_empty());
    assert!(
        d.iter().any(
            |x| matches!(x, Decision::ShutdownPending { commit_at, .. } if *commit_at == t(23))
        )
    );
    assert!(e.commit_info().is_none());
    let (e, d) = e.step(Input::Tick, t(22));
    assert!(commits(&d).is_empty());
    let (e, d) = e.step(Input::Tick, t(23));
    assert!(matches!(
        commits(&d)[..],
        [Decision::Commit { mode: CommitMode::Live, at, .. }] if *at == t(23)
    ));
    assert_eq!(e.commit_info().unwrap().mode, CommitMode::Live);
}

#[test]
fn mode_live_while_supplied_or_counting_only_changes_the_commit_mode() {
    let (e, _) = run(Engine::new(ccfg(10, false)), outage());
    let (e, d) = e.step(Input::Mode(CommitMode::Live), t(5));
    assert!(d.is_empty());
    let (_, d) = e.step(Input::Tick, t(12));
    assert!(matches!(
        commits(&d)[..],
        [Decision::Commit {
            mode: CommitMode::Live,
            ..
        }]
    ));
}

#[test]
fn mode_dry_run_before_commit_makes_it_dry_and_after_live_commit_changes_nothing() {
    let (e, _) = run(Engine::new(ccfg(10, true)), outage());
    let (e, _) = e.step(Input::Mode(CommitMode::DryRun), t(5));
    let (e, d) = e.step(Input::Tick, t(12));
    assert!(matches!(
        commits(&d)[..],
        [Decision::Commit {
            mode: CommitMode::DryRun,
            ..
        }]
    ));
    // live commit then Mode(DryRun): nothing changes
    let (e2, _) = run(Engine::new(ccfg(0, true)), outage());
    let (e2, d) = e2.step(Input::Mode(CommitMode::DryRun), t(3));
    assert!(d.is_empty());
    assert_eq!(e2.commit_info().unwrap().mode, CommitMode::Live);
    drop(e);
}

/// ob_confirm 5 (debounce both ways), grace 20.
fn fcfg() -> PolicyConfig {
    PolicyConfig {
        ob_confirm: Duration::from_secs(5),
        ..ccfg(20, true)
    }
}

/// One update per second so the source timers see continuous reads.
fn seq(from: u64, to: u64, ob: bool) -> Vec<(Input, u64)> {
    (from..=to)
        .map(|at| {
            let v = if ob { ob_low("a", at) } else { ol("a", at) };
            up("a", v, at)
        })
        .collect()
}

#[test]
fn flapping_faster_than_ob_confirm_commits_at_the_original_end() {
    let mut ins = vec![(Input::SourceJoined(src("a", ol("a", 0))), 0)];
    ins.extend(seq(1, 12, true));
    let c = PolicyConfig {
        grace: Duration::from_secs(40),
        ..fcfg()
    };
    let (e, d) = run(Engine::new(c), ins);
    let ends = e.policy_state().countdown.expect("countdown").ends_at;
    assert!(
        d.iter()
            .any(|x| matches!(x, Decision::ShutdownPending { .. }))
    );
    // plain flapping: 2 s on line, 12 s on battery, repeatedly
    let mut ins = vec![];
    let mut at = 13;
    while at + 14 < ends.0.as_secs() {
        ins.extend(seq(at, at + 1, false));
        ins.extend(seq(at + 2, at + 13, true));
        at += 14;
    }
    let (e, d) = run(e, ins);
    assert_eq!(cancels(&d), 0);
    assert!(commits(&d).is_empty());
    assert_eq!(e.policy_state().countdown.expect("kept").ends_at, ends);
    let (_, d) = run(e, seq(at, ends.0.as_secs(), true));
    assert_eq!(cancels(&d), 0);
    assert!(matches!(commits(&d)[..], [Decision::Commit { at, .. }] if *at == ends));
}

#[test]
fn mode_live_clears_a_held_dry_run_commit_even_when_mains_blips() {
    let mut ins = vec![(Input::SourceJoined(src("a", ol("a", 0))), 0)];
    ins.extend(seq(1, 16, true));
    let c = PolicyConfig {
        grace: Duration::from_secs(10),
        live: false,
        ..fcfg()
    };
    let (e, d) = run(Engine::new(c), ins);
    assert!(matches!(
        commits(&d)[..],
        [Decision::Commit {
            mode: CommitMode::DryRun,
            ..
        }]
    ));
    let (e, _) = run(e, seq(17, 18, false));
    let (e, _) = e.step(Input::Mode(CommitMode::Live), t(18));
    let (e, _) = e.step(Input::ForceShutdown, t(19));
    let (_, d) = run(e, (20..=30).map(|at| (Input::Tick, at)).collect());
    assert!(matches!(
        commits(&d)[..],
        [Decision::Commit {
            mode: CommitMode::Live,
            ..
        }]
    ));
}

#[test]
fn mains_held_for_ob_confirm_cancels() {
    let mut ins = vec![(Input::SourceJoined(src("a", ol("a", 0))), 0)];
    ins.extend(seq(1, 12, true));
    let (e, _) = run(Engine::new(fcfg()), ins);
    let (e, d) = run(e, seq(13, 16, false));
    assert_eq!(cancels(&d), 0);
    assert!(e.policy_state().countdown.is_some());
    let (e, d) = run(e, seq(17, 19, false));
    assert_eq!(cancels(&d), 1);
    assert!(e.policy_state().countdown.is_none());
}

fn arb_step() -> impl Strategy<Value = (Input, u64)> {
    let name = prop::sample::select(vec!["a", "b"]);
    (0u8..9, name, any::<bool>(), 0u64..20).prop_map(|(k, n, ob, dt)| {
        let v = if ob { ob_low(n, 0) } else { ol(n, 0) };
        let i = match k {
            0 => Input::SourceUpdated(src(n, v)),
            1 => Input::SourceJoined(src(n, v)),
            2 => Input::ForceShutdown,
            3 => Input::Mode(if ob {
                CommitMode::Live
            } else {
                CommitMode::DryRun
            }),
            4 => Input::RestoreCommit(rec(ob, if dt % 2 == 0 { "boot1" } else { "old" })),
            _ => Input::Tick,
        };
        (i, dt)
    })
}

proptest! {
    #[test]
    fn at_most_one_live_commit_and_none_while_supplied(
        steps in prop::collection::vec(arb_step(), 0..60),
        grace in 0u64..15,
        live in any::<bool>(),
    ) {
        let mut e = Engine::new(PolicyConfig {
            sources: [("a".into(), None), ("b".into(), None)].into(),
            ..ccfg(grace, live)
        });
        let mut now = 0u64;
        let mut live_commits = 0;
        let mut forced = false;
        for (mut i, dt) in steps {
            now += dt;
            // fresh reads carry the step time
            if let Input::SourceUpdated(s) | Input::SourceJoined(s) = &mut i {
                let ob = s.view.snapshot.as_ref().is_some_and(|x| x.status.flags.contains(Flag::OnBattery));
                let n = s.name.clone();
                s.view = if ob { ob_low(&n, now) } else { ol(&n, now) };
            }
            forced |= matches!(i, Input::ForceShutdown);
            let restore = matches!(i, Input::RestoreCommit(_));
            let (n, d) = e.step(i, t(now));
            e = n;
            for x in &d {
                if let Decision::Commit { mode, .. } = x {
                    if *mode == CommitMode::Live { live_commits += 1; }
                    // a countdown only ever starts unsupplied (or forced)
                    prop_assert!(restore || forced || !e.supplied());
                }
            }
        }
        prop_assert!(live_commits <= 1);
    }
}

proptest! {
    #[test]
    fn forced_in_live_mode_always_ends_in_a_live_commit(
        steps in prop::collection::vec(arb_step(), 0..40),
        grace in 0u64..15,
        ob in 0u64..8,
    ) {
        let mut e = Engine::new(PolicyConfig {
            sources: [("a".into(), None), ("b".into(), None)].into(),
            ob_confirm: Duration::from_secs(ob),
            ..ccfg(grace, false)
        });
        let mut now = 0u64;
        let mut live = 0;
        let feed = |e: Engine, i: Input, now: u64, live: &mut u32| {
            let (n, d) = e.step(i, t(now));
            *live += d.iter().filter(|x| matches!(x, Decision::Commit { mode: CommitMode::Live, .. })).count() as u32;
            n
        };
        for (mut i, dt) in steps {
            now += dt;
            if let Input::SourceUpdated(s) | Input::SourceJoined(s) = &mut i {
                let on = s.view.snapshot.as_ref().is_some_and(|x| x.status.flags.contains(Flag::OnBattery));
                let n = s.name.clone();
                s.view = if on { ob_low(&n, now) } else { ol(&n, now) };
            }
            e = feed(e, i, now, &mut live);
        }
        e = feed(e, Input::Mode(CommitMode::Live), now, &mut live);
        e = feed(e, Input::ForceShutdown, now, &mut live);
        for k in 1..=(grace + ob + 1) {
            e = feed(e, Input::Tick, now + k, &mut live);
        }
        prop_assert!(live >= 1, "no live commit after forced shutdown");
        drop(e);
    }
}

// ---- the readings went stale (the host slept) ------------------------

/// The 60 s countdown of `outage()` is running and the clock jumps to 1000.
fn slept() -> Engine {
    let (e, d) = run(Engine::new(ccfg(60, false)), outage());
    assert_eq!(commits(&d).len(), 0);
    let (e, d) = e.step(Input::ReadingsStale, t(1000));
    assert!(commits(&d).is_empty(), "{d:?}");
    e
}

#[test]
fn a_deadline_passed_in_the_sleep_does_not_commit_on_old_readings() {
    let (e, d) = slept().step(Input::Tick, t(1001));
    assert!(commits(&d).is_empty(), "{d:?}");
    // Still on battery in a reading taken after the wake: the original
    // deadline is long past, so it commits now.
    let (_, d) = e.step(Input::SourceUpdated(src("a", ob_low("a", 1002))), t(1002));
    assert_eq!(commits(&d).len(), 1, "{d:?}");
}

#[test]
fn mains_back_after_the_sleep_cancels_instead_of_committing() {
    let (_, d) = slept().step(Input::SourceUpdated(src("a", ol("a", 1002))), t(1002));
    assert!(commits(&d).is_empty(), "{d:?}");
    assert_eq!(cancels(&d), 1, "{d:?}");
}

#[test]
fn no_reading_after_the_wake_commits_when_deadtime_runs_out_from_the_wake() {
    let e = slept();
    // `deadtime` is 30 s: counted from the wake, not from the last reading.
    let (e, d) = e.step(Input::Tick, t(1029));
    assert!(commits(&d).is_empty(), "{d:?}");
    let (_, d) = e.step(Input::Tick, t(1031));
    assert_eq!(commits(&d).len(), 1, "{d:?}");
}

#[test]
fn a_live_commit_stands_through_a_stale_input() {
    let (e, d) = run(Engine::new(ccfg(0, true)), outage());
    assert_eq!(commits(&d).len(), 1);
    let (e, d) = e.step(Input::ReadingsStale, t(1000));
    let (_, d2) = e.step(Input::SourceUpdated(src("a", ol("a", 1002))), t(1002));
    assert_eq!(cancels(&d) + cancels(&d2), 0);
}

#[test]
fn low_battery_in_the_first_fresh_reading_after_the_wake_commits_at_once() {
    let (e, _) = run(
        Engine::new(ccfg(0, false)),
        vec![
            (Input::SourceJoined(src("a", ol("a", 1))), 1),
            up("a", view("a", Power::OnBattery, false, Some(80), 2), 2),
            (Input::ReadingsStale, 1000),
        ],
    );
    let (_, d) = e.step(Input::SourceUpdated(src("a", ob_low("a", 1002))), t(1002));
    assert_eq!(commits(&d).len(), 1, "{d:?}");
}

#[test]
fn one_source_never_read_again_holds_a_commit_for_deadtime_only() {
    let (e, _) = run(
        Engine::new(ccfg(0, false)),
        vec![
            (Input::SourceJoined(src("a", ol("a", 1))), 1),
            (Input::SourceJoined(src("b", ol("b", 1))), 1),
            (Input::ReadingsStale, 1000),
        ],
    );
    // `a` answers and is on battery and low; `b` stays silent.
    let (e, d) = e.step(Input::SourceUpdated(src("a", ob_low("a", 1002))), t(1002));
    assert!(commits(&d).is_empty(), "{d:?}");
    let (e, d) = e.step(Input::Tick, t(1029));
    assert!(commits(&d).is_empty(), "{d:?}");
    let (_, d) = e.step(Input::Tick, t(1030));
    assert_eq!(commits(&d).len(), 1, "{d:?}");
}

#[test]
fn a_second_resume_restarts_the_wait() {
    let e = slept();
    let (e, d) = e.step(Input::ReadingsStale, t(1020));
    assert!(commits(&d).is_empty(), "{d:?}");
    let (e, d) = e.step(Input::Tick, t(1040));
    assert!(commits(&d).is_empty(), "{d:?}");
    let (_, d) = e.step(Input::Tick, t(1051));
    assert_eq!(commits(&d).len(), 1, "{d:?}");
}

#[test]
fn a_flapping_device_after_the_wake_gets_a_fresh_countdown_not_an_old_deadline() {
    let (e, d) = slept().step(Input::SourceUpdated(src("a", ol("a", 1002))), t(1002));
    assert_eq!(cancels(&d), 1, "{d:?}");
    let (_, d) = e.step(Input::SourceUpdated(src("a", ob_low("a", 1003))), t(1003));
    assert!(commits(&d).is_empty(), "{d:?}");
    assert!(
        d.iter()
            .any(|x| matches!(x, Decision::ShutdownPending { .. })),
        "{d:?}"
    );
}

// ---- staged hooks need the countdown to keep one mode ----------

#[test]
fn restart_countdown_ends_the_dry_one_and_starts_a_fresh_one() {
    let (e, _) = run(Engine::new(ccfg(10, false)), outage());
    let (e, d) = e.step(Input::RestartCountdown, t(5));
    let kinds: Vec<&Decision> = d
        .iter()
        .filter(|x| {
            matches!(
                x,
                Decision::Cancelled { .. } | Decision::ShutdownPending { .. }
            )
        })
        .collect();
    assert!(
        matches!(
            kinds[..],
            [
                Decision::Cancelled { after, .. },
                Decision::ShutdownPending { commit_at, .. },
            ] if *after == Duration::from_secs(3) && *commit_at == t(12)
        ),
        "{d:?}"
    );
    // The switch does not move the deadline: it commits at 12, live.
    let (e, d) = e.step(Input::Tick, t(11));
    assert!(commits(&d).is_empty(), "{d:?}");
    let (_, d) = e.step(Input::Tick, t(12));
    assert!(matches!(
        commits(&d)[..],
        [Decision::Commit {
            mode: CommitMode::Live,
            ..
        }]
    ));
}

#[test]
fn restart_countdown_after_the_deadline_commits_at_once_in_live() {
    let (e, _) = run(Engine::new(ccfg(10, false)), outage());
    let (_, d) = e.step(Input::RestartCountdown, t(20));
    let pend = d
        .iter()
        .position(|x| matches!(x, Decision::ShutdownPending { .. }))
        .expect("a pending");
    let com = d
        .iter()
        .position(|x| matches!(x, Decision::Commit { .. }))
        .expect("the commit follows at once");
    assert!(pend < com, "{d:?}");
    assert!(matches!(
        d[com],
        Decision::Commit {
            mode: CommitMode::Live,
            ..
        }
    ));
}

#[test]
fn restart_countdown_without_a_countdown_does_nothing() {
    let (e, _) = Engine::new(ccfg(10, true)).step(Input::SourceJoined(src("a", ol("a", 1))), t(1));
    let (_, d) = e.step(Input::RestartCountdown, t(2));
    assert!(d.is_empty(), "{d:?}");
    // A commit is never touched either.
    let (e, _) = run(Engine::new(ccfg(0, true)), outage());
    let (e, d) = e.step(Input::RestartCountdown, t(3));
    assert!(d.is_empty(), "{d:?}");
    assert_eq!(e.commit_info().unwrap().mode, CommitMode::Live);
}

#[test]
fn the_critical_rules_are_told() {
    let (e, _) = run(Engine::new(ccfg(10, true)), outage());
    assert_eq!(e.critical_rules(), vec![Rule::DeviceLb]);
    let (e, _) = Engine::new(ccfg(10, true)).step(Input::SourceJoined(src("a", ol("a", 1))), t(1));
    assert!(e.critical_rules().is_empty());
}
