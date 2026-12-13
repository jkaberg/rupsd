//! Critical rules, guards, events.
use super::*;
use rupsd_types::Provenance as P;
use std::collections::BTreeSet;

const OB: Power = Power::OnBattery;
const OL: Power = Power::OnLine;

/// Docs defaults: ob_confirm 5, lb_debounce 3, threshold_hold 5, deadtime 30,
/// settle 10, stale_after 15, runtime_low 300, charge_low 30.
fn dcfg() -> PolicyConfig {
    PolicyConfig::default()
}

#[derive(Clone)]
struct B {
    power: Power,
    lb: bool,
    extra: Vec<Flag>,
    charge: Option<(i64, P)>,
    runtime: Option<(i64, P)>,
    value_ts: Option<u64>,
    lifecycle: LifecycleState,
    unknown_lb: bool,
}

fn b(power: Power) -> B {
    B {
        power,
        lb: false,
        extra: vec![],
        charge: Some((100, P::Measured)),
        runtime: None,
        value_ts: None,
        lifecycle: LifecycleState::Online,
        unknown_lb: false,
    }
}

impl B {
    fn unknown_lb(mut self) -> Self {
        self.unknown_lb = true;
        self
    }
    fn lb(mut self) -> Self {
        self.lb = true;
        self
    }
    fn charge(mut self, c: i64) -> Self {
        self.charge = Some((c, P::Measured));
        self
    }
    fn charge_p(mut self, c: i64, p: P) -> Self {
        self.charge = Some((c, p));
        self
    }
    fn runtime(mut self, r: i64) -> Self {
        self.runtime = Some((r, P::Measured));
        self
    }
    fn value_ts(mut self, ts: u64) -> Self {
        self.value_ts = Some(ts);
        self
    }
    fn life(mut self, l: LifecycleState) -> Self {
        self.lifecycle = l;
        self
    }
    fn flag(mut self, f: Flag) -> Self {
        self.extra.push(f);
        self
    }
    /// Snapshot and `last_ok` at `at`.
    fn at(self, name: &str, at: u64) -> DeviceView {
        let mut flags = StatusFlags::default();
        match self.power {
            Power::OnBattery => flags.insert(Flag::OnBattery),
            Power::OnLine => flags.insert(Flag::OnLine),
            Power::Unknown => false,
        };
        if self.lb {
            flags.insert(Flag::LowBattery);
        }
        for f in self.extra {
            flags.insert(f);
        }
        let mut unknown = StatusFlags::default();
        if self.unknown_lb {
            unknown.insert(Flag::LowBattery);
        }
        let ts = t(self.value_ts.unwrap_or(at));
        let mut values = BTreeMap::new();
        for (k, v) in [
            ("battery.charge", self.charge),
            ("battery.runtime", self.runtime),
        ] {
            if let Some((n, provenance)) = v {
                values.insert(
                    Arc::from(k),
                    Value {
                        v: Scalar::Int(n),
                        unit: None,
                        provenance,
                        source: "test".into(),
                        inputs: BTreeMap::new(),
                        ts,
                    },
                );
            }
        }
        DeviceView {
            name: name.into(),
            key: DeviceKey(format!("hid:{name}")),
            lifecycle: self.lifecycle,
            snapshot: Some(Arc::new(CanonicalSnapshot {
                values,
                status: Status {
                    power: self.power,
                    flags,
                    unknown,
                },
                read_at: t(at),
            })),
            last_ok: Some(t(at)),
            profile: None,
        }
    }
}

fn up(name: &str, v: DeviceView, at: u64) -> (Input, u64) {
    (Input::SourceUpdated(src(name, v)), at)
}
fn join(name: &str, v: DeviceView, at: u64) -> (Input, u64) {
    (Input::SourceJoined(src(name, v)), at)
}
fn tick(at: u64) -> (Input, u64) {
    (Input::Tick, at)
}
fn crits(d: &[Decision]) -> Vec<Decision> {
    edges(d)
        .into_iter()
        .filter(|d| *d == Decision::Critical)
        .collect()
}
fn rules(d: &[Decision]) -> Vec<Rule> {
    d.iter()
        .filter_map(|d| match d {
            Decision::SourceCritical { rule, .. } => Some(*rule),
            _ => None,
        })
        .collect()
}
fn has(d: &[Decision], x: &Decision) -> bool {
    d.contains(x)
}
/// Healthy on-line updates every 3 s in `from..=to`.
fn steady(name: &str, from: u64, to: u64) -> Vec<(Input, u64)> {
    (from..=to)
        .step_by(3)
        .map(|s| up(name, b(OL).at(name, s), s))
        .collect()
}

#[test]
fn flapping_inside_ob_confirm_is_not_critical() {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    for k in 0..6u64 {
        let s = 20 + k * 4;
        ins.push(up("a", b(OB).lb().charge(5).at("a", s), s));
        ins.push(up("a", b(OL).at("a", s + 2), s + 2));
    }
    let (e, d) = run(Engine::new(dcfg()), ins);
    assert!(crits(&d).is_empty() && e.supplied());
    assert!(rules(&d).is_empty());
    assert!(
        d.iter()
            .any(|d| matches!(d, Decision::OnBattery { source, .. } if &**source == "a"))
    );
    assert!(
        !d.iter()
            .any(|d| matches!(d, Decision::OutageConfirmed { source, .. } if &**source == "a"))
    );
}

#[test]
fn on_line_discharging_self_test_is_not_critical() {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    for s in (3..=120).step_by(3) {
        let v = b(OL)
            .flag(Flag::Discharging)
            .flag(Flag::Calibrating)
            .flag(Flag::TestInProgress)
            .charge(12)
            .runtime(40)
            .at("a", s);
        ins.push(up("a", v, s));
    }
    let (e, d) = run(Engine::new(dcfg()), ins);
    assert!(crits(&d).is_empty() && e.supplied());
}

#[test]
fn comms_lost_on_line_warns_only() {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 9));
    ins.extend([tick(30), tick(500), tick(5000)]);
    let (e, d) = run(Engine::new(dcfg()), ins);
    assert!(crits(&d).is_empty() && e.supplied());
    let n = d
        .iter()
        .filter(|d| matches!(d, Decision::CommsLost { source, .. } if &**source == "a"))
        .count();
    assert_eq!(n, 1, "comms_lost once, on the edge");
    assert_eq!(e.policy_state().sources[0].comms, Comms::Lost);
}

#[test]
fn blind_on_line_after_is_opt_in_and_counted_from_last_ok() {
    let mut c = dcfg();
    c.blind_on_line_after = Some(Duration::from_secs(600));
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 9));
    ins.extend([tick(608)]);
    let (e, d) = run(Engine::new(c), ins);
    assert!(crits(&d).is_empty(), "last_ok 9 + 600 not reached at 608");
    let (_, d2) = e.step(Input::Tick, t(609));
    assert_eq!(crits(&d2), vec![Decision::Critical]);
    assert_eq!(rules(&d2), vec![Rule::CommsLost]);
}

#[test]
fn comms_lost_after_on_battery_is_critical_deadtime_after_last_ok() {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    // confirmed outage: OB at 20, still OB at 26; then silence
    ins.push(up("a", b(OB).at("a", 20), 20));
    ins.push(up("a", b(OB).at("a", 26), 26));
    ins.extend([tick(40), tick(55)]);
    let (e, d) = run(Engine::new(dcfg()), ins);
    assert!(crits(&d).is_empty(), "26 + 30 = 56 not reached");
    assert!(
        d.iter()
            .any(|d| matches!(d, Decision::OutageConfirmed { source, .. } if &**source == "a"))
    );
    let (e, d) = e.step(Input::Tick, t(56));
    assert_eq!(crits(&d), vec![Decision::Critical]);
    assert_eq!(rules(&d), vec![Rule::CommsLost]);
    assert!(!e.supplied());
}

#[test]
fn drop_inside_ob_confirm_still_counts_as_last_seen_on_battery() {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    ins.push(up("a", b(OB).at("a", 20), 20)); // one raw OB sample, never confirmed
    ins.extend([tick(49)]);
    let (e, d) = run(Engine::new(dcfg()), ins);
    assert!(crits(&d).is_empty());
    let (_, d) = e.step(Input::Tick, t(50));
    assert_eq!(crits(&d), vec![Decision::Critical]);
}

#[test]
fn last_seen_on_battery_survives_unknown_samples() {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    ins.push(up("a", b(OB).at("a", 20), 20));
    ins.push(up("a", b(Power::Unknown).at("a", 22), 22));
    ins.push(tick(52));
    let (e, d) = run(Engine::new(dcfg()), ins);
    assert_eq!(crits(&d), vec![Decision::Critical]);
    assert_eq!(e.policy_state().sources[0].last_power, OB);
}

#[test]
fn boot_on_line_with_low_charge_is_never_critical() {
    let mut ins = vec![join("a", b(OL).charge(3).at("a", 0), 0)];
    for s in (3..=120).step_by(3) {
        ins.push(up("a", b(OL).charge(3).at("a", s), s));
    }
    let (e, d) = run(Engine::new(dcfg()), ins);
    assert!(crits(&d).is_empty() && e.supplied());
}

#[test]
fn no_decision_before_first_fresh_snapshot_plus_settle() {
    let mut ins = vec![join("a", b(OB).charge(3).at("a", 0), 0)];
    for s in [3, 6, 9] {
        ins.push(up("a", b(OB).charge(3).at("a", s), s));
    }
    let (e, d) = run(Engine::new(dcfg()), ins);
    assert!(crits(&d).is_empty(), "settle 10 s from the first snapshot");
    let (_, d) = e.step(
        Input::SourceUpdated(src("a", b(OB).charge(3).at("a", 12))),
        t(12),
    );
    assert_eq!(crits(&d), vec![Decision::Critical]);
    assert_eq!(rules(&d), vec![Rule::Charge]);
}

#[test]
fn config_auth_or_parse_error_is_never_critical() {
    for life in [
        LifecycleState::NeedsIntervention {
            hint: "auth".into(),
        },
        LifecycleState::Lost,
    ] {
        let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
        ins.extend(steady("a", 3, 18));
        ins.push(up("a", b(OL).life(life).at("a", 20), 20));
        ins.extend([tick(100), tick(1000)]);
        let (e, d) = run(Engine::new(dcfg()), ins);
        assert!(crits(&d).is_empty() && e.supplied());
        assert_eq!(e.policy_state().sources[0].comms, Comms::Lost);
    }
}

fn outage(name: &str, start: u64, end: u64, f: impl Fn(u64) -> B) -> Vec<(Input, u64)> {
    (start..=end)
        .map(|s| up(name, f(s).at(name, s), s))
        .collect()
}

#[test]
fn charge_must_hold_threshold_hold() {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    ins.extend(outage("a", 20, 30, |_| b(OB).charge(25)));
    let (_, d) = run(Engine::new(dcfg()), ins);
    assert_eq!(crits(&d), vec![Decision::Critical]);
    assert_eq!(rules(&d), vec![Rule::Charge]);
    // first at 25: confirmed 20+5 and held 20+5
    let first = d.iter().position(|x| *x == Decision::Critical).unwrap();
    assert!(matches!(
        d[first - 1],
        Decision::SourceCritical {
            rule: Rule::Charge,
            value: Some(25),
            limit: Some(30),
            ..
        }
    ));
}

#[test]
fn charge_not_held_is_not_critical_and_restarts() {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    // dips below for 4 s, recovers above, dips again: hold restarts
    ins.extend(outage("a", 20, 23, |_| b(OB).charge(25)));
    ins.extend(outage("a", 24, 24, |_| b(OB).charge(50)));
    let (e, d) = run(Engine::new(dcfg()), ins);
    assert!(crits(&d).is_empty());
    let more = outage("a", 25, 29, |_| b(OB).charge(25));
    let (e, d) = run(e, more);
    assert!(crits(&d).is_empty(), "held 4 s from 25, needs 5");
    let (_, d) = e.step(
        Input::SourceUpdated(src("a", b(OB).charge(25).at("a", 30))),
        t(30),
    );
    assert_eq!(crits(&d), vec![Decision::Critical]);
}

#[test]
fn runtime_threshold_held() {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    ins.extend(outage("a", 20, 30, |_| b(OB).runtime(300)));
    let (_, d) = run(Engine::new(dcfg()), ins);
    assert_eq!(rules(&d), vec![Rule::Runtime]);
}

#[test]
fn device_lb_held_lb_debounce_unless_ignored() {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    ins.extend(outage("a", 20, 30, |s| {
        if s >= 22 { b(OB).lb() } else { b(OB) }
    }));
    let (_, d) = run(Engine::new(dcfg()), ins.clone());
    assert_eq!(rules(&d), vec![Rule::DeviceLb]);
    assert!(d.iter().any(
        |d| matches!(d, Decision::LowBattery { source, ignored: false, .. } if &**source == "a")
    ));
    // LB held from 22; confirmed at 25, debounce 3 -> exactly at 25
    let pos = d.iter().position(|x| *x == Decision::Critical).unwrap();
    assert!(pos > 0);

    let mut c = dcfg();
    c.ignore_device_lb.insert("a".into());
    let (e, d) = run(Engine::new(c), ins);
    assert!(crits(&d).is_empty());
    assert!(d.iter().any(
        |d| matches!(d, Decision::LowBattery { source, ignored: true, .. } if &**source == "a")
    ));
    assert!(e.supplied());
}

#[test]
fn lb_flapping_inside_debounce_is_not_critical() {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    ins.extend(outage("a", 20, 40, |s| {
        if s % 3 == 0 { b(OB).lb() } else { b(OB) }
    }));
    let (_, d) = run(Engine::new(dcfg()), ins);
    assert!(crits(&d).is_empty());
}

#[test]
fn max_on_battery_triggers_when_set() {
    let mut c = dcfg();
    c.max_on_battery = Some(Duration::from_secs(60));
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    ins.extend(outage("a", 20, 79, |_| b(OB)));
    let (e, d) = run(Engine::new(c), ins);
    assert!(crits(&d).is_empty());
    let (_, d) = e.step(Input::SourceUpdated(src("a", b(OB).at("a", 80))), t(80));
    assert_eq!(rules(&d), vec![Rule::MaxOnBattery]);
    assert!(matches!(
        d.iter()
            .find(|x| matches!(x, Decision::SourceCritical { .. })),
        Some(Decision::SourceCritical {
            value: Some(60),
            limit: Some(60),
            ..
        })
    ));
}

fn derived_run(p: P, accept: &[&str]) -> (Engine, Vec<Decision>) {
    let mut c = dcfg();
    c.accept_derived = accept
        .iter()
        .map(|s| Arc::from(*s))
        .collect::<BTreeSet<_>>();
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    ins.extend(outage("a", 20, 30, |_| b(OB).charge_p(5, p)));
    run(Engine::new(c), ins)
}

#[test]
fn derived_charge_ignored_unless_accepted() {
    let (e, d) = derived_run(P::Derived, &[]);
    assert!(crits(&d).is_empty());
    assert_eq!(
        e.policy_state().sources[0].inactive_thresholds,
        vec!["battery.charge".to_string(), "battery.runtime".to_string()]
    );
    let (e, d) = derived_run(P::Derived, &["battery.charge"]);
    assert_eq!(crits(&d), vec![Decision::Critical]);
    // runtime has no input at all: inactive too
    assert_eq!(
        e.policy_state().sources[0].inactive_thresholds,
        vec!["battery.runtime".to_string()]
    );
}

#[test]
fn default_provenance_never_feeds_a_threshold() {
    let (e, d) = derived_run(P::Default, &["battery.charge"]);
    assert!(crits(&d).is_empty());
    assert_eq!(
        e.policy_state().sources[0].inactive_thresholds,
        vec!["battery.charge".to_string(), "battery.runtime".to_string()]
    );
}

#[test]
fn configured_and_overridden_feed_thresholds() {
    for p in [P::Configured, P::Overridden] {
        let (_, d) = derived_run(p, &[]);
        assert_eq!(crits(&d), vec![Decision::Critical], "{p:?}");
    }
}

#[test]
fn stale_threshold_input_on_battery_is_comms_lost() {
    // snapshots and last_ok fresh, but the charge value is from t=20
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    ins.push(up("a", b(OB).charge(90).at("a", 20), 20));
    for s in [36, 40, 44, 48] {
        ins.push(up("a", b(OB).charge(90).value_ts(20).at("a", s), s));
    }
    let (e, d) = run(Engine::new(dcfg()), ins);
    assert_eq!(e.policy_state().sources[0].comms, Comms::Lost);
    assert!(
        d.iter()
            .any(|d| matches!(d, Decision::CommsLost { source, .. } if &**source == "a"))
    );
    assert!(
        crits(&d).is_empty(),
        "deadtime counts from the stale input, 20 + 30"
    );
    let (_, d) = e.step(
        Input::SourceUpdated(src("a", b(OB).charge(90).value_ts(20).at("a", 50))),
        t(50),
    );
    assert_eq!(rules(&d), vec![Rule::CommsLost]);
}

#[test]
fn no_active_trigger_warns_once_and_refuses_dry_run_exit() {
    let mut c = dcfg();
    c.ignore_device_lb.insert("a".into());
    let ins = vec![
        join("a", b(OL).charge_p(50, P::Default).at("a", 0), 0),
        up("a", b(OL).charge_p(50, P::Default).at("a", 3), 3),
    ];
    let (e, d) = run(Engine::new(c), ins);
    let n = d
        .iter()
        .filter(|d| matches!(d, Decision::NoTrigger { .. }))
        .count();
    assert_eq!(n, 1);
    assert!(e.refuse_leave_dry_run());
    // a usable trigger clears it
    let (e, _) = e.step(Input::SourceUpdated(src("a", b(OL).at("a", 6))), t(6));
    assert!(!e.refuse_leave_dry_run());
}

#[test]
fn missing_input_is_an_inactive_threshold() {
    let v = b(OL).at("a", 0);
    let (e, _) = run(Engine::new(dcfg()), vec![join("a", v, 0)]);
    assert_eq!(
        e.policy_state().sources[0].inactive_thresholds,
        vec!["battery.runtime".to_string()]
    );
}

#[test]
fn validate_deadtime_bounds() {
    let mut c = dcfg();
    c.deadtime = Duration::from_secs(10);
    assert_eq!(
        c.validate(),
        Err(ConfigError::DeadtimeBelowStale {
            deadtime: Duration::from_secs(10),
            stale_after: Duration::from_secs(15)
        })
    );
    c.deadtime = Duration::from_secs(15);
    assert!(c.validate().is_ok());
    c.deadtime = Duration::from_secs(301);
    c.stale_after = Duration::from_secs(300);
    assert!(c.validate().is_err());
    c.deadtime = Duration::from_secs(300);
    assert!(c.validate().is_ok());
    c.deadtime = Duration::from_secs(301);
    c.stale_after = Duration::from_secs(15);
    let e = c.validate().unwrap_err();
    assert_eq!(
        e,
        ConfigError::DeadtimeAboveMax {
            deadtime: Duration::from_secs(301),
            max: MAX_DEADTIME
        }
    );
    assert!(e.to_string().contains("deadtime"));
}

#[test]
fn healthy_source_has_active_trigger() {
    let (e, d) = run(Engine::new(dcfg()), vec![join("a", b(OL).at("a", 0), 0)]);
    assert!(!e.refuse_leave_dry_run());
    assert!(!d.iter().any(|d| matches!(d, Decision::NoTrigger { .. })));
}

#[test]
fn wedged_second_ups_does_not_block_the_first() {
    let wedged = DeviceView {
        name: "b".into(),
        key: DeviceKey("hid:b".into()),
        lifecycle: LifecycleState::Lost,
        snapshot: None,
        last_ok: None,
        profile: None,
    };
    let mut ins = vec![join("a", b(OL).at("a", 0), 0), join("b", wedged, 0)];
    ins.extend(steady("a", 3, 18));
    ins.extend(outage("a", 20, 30, |_| b(OB).charge(10)));
    let (e, d) = run(Engine::new(dcfg()), ins);
    assert_eq!(rules(&d), vec![Rule::Charge]);
    assert_eq!(crits(&d), vec![Decision::Critical]);
    let ps = e.policy_state();
    let bs = ps.sources.iter().find(|s| &*s.name == "b").unwrap();
    assert_eq!((bs.comms, bs.critical), (Comms::Lost, false));
}

fn restored(last_ok: u64) -> Input {
    Input::Restore(Restored {
        name: "a".into(),
        last_power: OB,
        on_battery_since: Some(t(last_ok - 5)),
        last_ok: Some(t(last_ok)),
        since: t(200),
    })
}

#[test]
fn restored_on_battery_resumes_at_once_deadtime_from_last_ok() {
    let (e, d) = run(Engine::new(dcfg()), vec![(restored(195), 200), tick(224)]);
    assert!(crits(&d).is_empty());
    let (_, d) = e.step(Input::Tick, t(225));
    assert_eq!(crits(&d), vec![Decision::Critical]);
    assert_eq!(rules(&d), vec![Rule::CommsLost]);
}

#[test]
fn restored_expired_deadtime_fresh_online_read_clears() {
    let mut c = dcfg();
    c.restore_wait = Duration::from_secs(20);
    let (e, d) = run(
        Engine::new(c),
        vec![
            (restored(100), 200),
            tick(205),
            up("a", b(OL).at("a", 210), 210),
            tick(230),
            tick(260),
        ],
    );
    assert!(crits(&d).is_empty() && e.supplied());
    assert_eq!(e.policy_state().sources[0].last_power, OL);
}

#[test]
fn restored_expired_deadtime_no_read_is_critical_after_wait() {
    let mut c = dcfg();
    c.restore_wait = Duration::from_secs(20);
    let (e, d) = run(Engine::new(c), vec![(restored(100), 200), tick(219)]);
    assert!(crits(&d).is_empty(), "waits for one fresh read");
    let (_, d) = e.step(Input::Tick, t(220));
    assert_eq!(crits(&d), vec![Decision::Critical]);
}

#[test]
fn restored_source_keeps_its_name_in_state() {
    let (e, _) = run(Engine::new(dcfg()), vec![(restored(100), 101)]);
    let s = &e.policy_state().sources[0];
    assert_eq!(
        (&*s.name, s.last_power, s.on_battery_since),
        ("a", OB, Some(t(95)))
    );
}

#[test]
fn forced_shutdown_is_critical_even_without_sources() {
    let (e, d) = run(
        Engine::new(dcfg()),
        vec![(Input::ForceShutdown, 1), tick(2)],
    );
    assert_eq!(crits(&d), vec![Decision::Critical]);
    assert!(!e.supplied());
}

#[test]
fn no_source_after_settle_with_zero_sources_once() {
    let (_, d) = run(
        Engine::new(dcfg()),
        vec![tick(0), tick(9), tick(10), tick(50)],
    );
    assert_eq!(d.iter().filter(|d| **d == Decision::NoSource).count(), 1);
    let (_, d) = run(Engine::new(dcfg()), vec![tick(0), tick(9)]);
    assert!(!has(&d, &Decision::NoSource));
    let (_, d) = run(
        Engine::new(dcfg()),
        vec![tick(0), join("a", b(OL).at("a", 3), 3), tick(30)],
    );
    assert!(!has(&d, &Decision::NoSource));
}

#[test]
fn events_on_battery_confirmed_and_on_line() {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    ins.extend(outage("a", 20, 26, |_| b(OB)));
    ins.push(up("a", b(OL).at("a", 27), 27));
    let (_, d) = run(Engine::new(dcfg()), ins);
    let ev: Vec<_> = d
        .iter()
        .filter(|d| {
            matches!(
                d,
                Decision::OnBattery { .. }
                    | Decision::OutageConfirmed { .. }
                    | Decision::OnLine { .. }
            )
        })
        .cloned()
        .collect();
    assert!(matches!(
        ev.as_slice(),
        [
            Decision::OnBattery { source: s1, .. },
            Decision::OutageConfirmed { source: s2, .. },
            Decision::OnLine {
                source: s3,
                confirmed: true,
                ..
            },
        ] if [s1, s2, s3].iter().all(|x| &***x == "a")
    ));
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    ins.push(up("a", b(OB).at("a", 20), 20));
    ins.push(up("a", b(OL).at("a", 22), 22));
    let (_, d) = run(Engine::new(dcfg()), ins);
    assert!(d.iter().any(|d| matches!(
        d,
        Decision::OnLine { source, confirmed: false, .. } if &**source == "a"
    )));
}

fn arb_online() -> impl Strategy<Value = (Input, u64)> {
    let name = prop::sample::select(vec!["a", "b"]);
    let life = prop::sample::select(vec![
        LifecycleState::Online,
        LifecycleState::Lost,
        LifecycleState::Degraded,
        LifecycleState::NeedsIntervention { hint: "x".into() },
    ]);
    (
        0u8..4,
        name,
        prop::option::of(0i64..101),
        0u64..300,
        life,
        any::<bool>(),
    )
        .prop_map(|(k, n, ch, at, life, lb)| {
            let mut v = b(OL).life(life);
            v.lb = lb;
            v.charge = ch.map(|c| (c, P::Measured));
            let s = src(n, v.at(n, at));
            let i = match k {
                0 => Input::SourceJoined(s),
                1 => Input::SourceUpdated(s),
                2 => Input::SourceRespawned(s),
                _ => Input::Tick,
            };
            (i, at + 1)
        })
}

proptest! {
    #[test]
    fn always_on_line_is_never_critical(
        mut ins in prop::collection::vec(arb_online(), 0..60),
        late in 0u64..100_000,
    ) {
        ins.sort_by_key(|(_, at)| *at);
        ins.push((Input::Tick, 400 + late));
        let (e, d) = run(Engine::new(dcfg()), ins);
        prop_assert!(crits(&d).is_empty());
        prop_assert!(e.supplied());
    }
}

// An old value ts on line, then one raw OB flap, is no outage.
#[test]
fn stale_value_ts_with_one_ob_flap_is_not_critical() {
    let mut ins = vec![join("a", b(OL).charge(90).value_ts(0).at("a", 0), 0)];
    for s in (3..100).step_by(3) {
        ins.push(up("a", b(OL).charge(90).value_ts(0).at("a", s), s));
    }
    ins.push(up("a", b(OB).charge(90).value_ts(0).at("a", 100), 100));
    ins.push(up("a", b(OL).charge(90).value_ts(0).at("a", 103), 103));
    ins.extend([tick(110), tick(400)]);
    let (_, d) = run(Engine::new(dcfg()), ins);
    assert!(crits(&d).is_empty(), "{d:?}");
}

#[test]
fn confirmed_stale_input_counts_deadtime_from_on_battery_since() {
    let mut ins = vec![join("a", b(OL).charge(90).value_ts(0).at("a", 0), 0)];
    for s in (3..100).step_by(3) {
        ins.push(up("a", b(OL).charge(90).value_ts(0).at("a", s), s));
    }
    for s in 100..=129 {
        ins.push(up("a", b(OB).charge(90).value_ts(0).at("a", s), s));
    }
    let (e, d) = run(Engine::new(dcfg()), ins);
    assert!(crits(&d).is_empty(), "100 + 30 not reached");
    let (_, d) = e.step(
        Input::SourceUpdated(src("a", b(OB).charge(90).value_ts(0).at("a", 130))),
        t(130),
    );
    assert_eq!(rules(&d), vec![Rule::CommsLost]);
}

#[test]
fn configured_values_are_never_stale_checked() {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    for s in 20..=90 {
        ins.push(up(
            "a",
            b(OB).charge_p(90, P::Configured).value_ts(0).at("a", s),
            s,
        ));
    }
    let (e, d) = run(Engine::new(dcfg()), ins);
    assert!(crits(&d).is_empty());
    assert_eq!(e.policy_state().sources[0].comms, Comms::Ok);
}

#[test]
fn respawn_with_empty_view_keeps_last_ok() {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    ins.push(up("a", b(OB).at("a", 20), 20));
    ins.push(up("a", b(OB).at("a", 23), 23));
    let mut v = b(OB).at("a", 24);
    v.snapshot = None;
    v.last_ok = None;
    v.lifecycle = LifecycleState::Connecting;
    ins.push((Input::SourceRespawned(src("a", v)), 24));
    ins.push(tick(52));
    let (e, d) = run(Engine::new(dcfg()), ins);
    assert!(crits(&d).is_empty(), "23 + 30 = 53");
    let (_, d) = e.step(Input::Tick, t(53));
    assert_eq!(crits(&d), vec![Decision::Critical]);
}

#[test]
fn unknown_power_after_on_battery_still_counts_as_on_battery() {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    ins.push(up("a", b(OB).charge(50).at("a", 20), 20));
    for s in 21..=40 {
        ins.push(up("a", b(Power::Unknown).charge(5).at("a", s), s));
    }
    let (_, d) = run(Engine::new(dcfg()), ins);
    assert_eq!(rules(&d), vec![Rule::Charge]);
}

#[test]
fn unknown_power_after_on_line_is_not_on_battery() {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    for s in 3..=60 {
        ins.push(up("a", b(Power::Unknown).charge(5).at("a", s), s));
    }
    let (_, d) = run(Engine::new(dcfg()), ins);
    assert!(crits(&d).is_empty());
}

#[test]
fn restore_is_not_undone_by_the_old_snapshot() {
    let ins = vec![
        join("a", b(OL).at("a", 0), 0),
        (restored(195), 200),
        tick(300),
    ];
    let (e, d) = run(Engine::new(dcfg()), ins);
    assert_eq!(e.policy_state().sources[0].last_power, OB);
    assert_eq!(crits(&d), vec![Decision::Critical]);
}

#[test]
fn forced_marks_every_source_with_rule_forced() {
    let mut ins = vec![
        join("a", b(OL).at("a", 0), 0),
        join("b", b(OL).at("b", 0), 0),
    ];
    ins.extend(steady("a", 3, 12));
    ins.push((Input::ForceShutdown, 13));
    ins.push(tick(14));
    let (e, d) = run(Engine::new(dcfg()), ins);
    let forced: Vec<_> = d
        .iter()
        .filter_map(|d| match d {
            Decision::SourceCritical {
                source,
                rule: Rule::Forced,
                ..
            } => Some(source.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(forced, vec!["a", "b"]);
    assert_eq!(crits(&d), vec![Decision::Critical]);
    assert!(e.policy_state().sources.iter().all(|s| s.critical));
}

#[test]
fn comms_restored_after_comms_lost() {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 9));
    ins.push(tick(30));
    ins.push(up("a", b(OL).at("a", 40), 40));
    let (_, d) = run(Engine::new(dcfg()), ins);
    assert!(
        d.iter()
            .any(|d| matches!(d, Decision::CommsLost { source, .. } if &**source == "a"))
    );
    assert!(
        d.iter()
            .any(|x| matches!(x, Decision::CommsRestored { source, down_for_s } if &**source == "a" && *down_for_s >= 20)),
        "{d:?}"
    );
}

#[test]
fn low_battery_event_fires_on_line_too() {
    let mut ins = vec![join("a", b(OL).lb().at("a", 0), 0)];
    for s in [1, 2, 3, 4] {
        ins.push(up("a", b(OL).lb().at("a", s), s));
    }
    let (_, d) = run(Engine::new(dcfg()), ins);
    assert!(d.iter().any(
        |d| matches!(d, Decision::LowBattery { source, ignored: false, .. } if &**source == "a")
    ));
    assert!(crits(&d).is_empty());
}

#[test]
fn device_lb_never_reported_is_not_an_active_trigger() {
    let mut c = dcfg();
    c.max_on_battery = None;
    let v = |at| b(OL).charge_p(50, P::Default).unknown_lb().at("a", at);
    let (e, d) = run(Engine::new(c), vec![join("a", v(0), 0), up("a", v(3), 3)]);
    assert_eq!(
        d.iter()
            .filter(|d| matches!(d, Decision::NoTrigger { .. }))
            .count(),
        1
    );
    assert!(e.refuse_leave_dry_run());
}

// An OL read from before the restore must not feed thresholds.
#[test]
fn pre_restore_ol_snapshot_does_not_feed_thresholds() {
    let ins = vec![
        (restored(195), 200),
        (
            Input::SourceJoined(src("a", b(OL).charge(10).at("a", 199))),
            200,
        ),
        tick(201),
        tick(206),
        tick(210),
    ];
    let (e, d) = run(Engine::new(dcfg()), ins);
    assert!(
        crits(&d).is_empty() || rules(&d) == vec![Rule::CommsLost],
        "{d:?}"
    );
    assert!(!rules(&d).contains(&Rule::Charge), "{d:?}");
    assert_eq!(e.policy_state().sources[0].last_power, OB);
}

// Only measured values age; overridden never does.
#[test]
fn overridden_old_ts_never_ages_in_an_outage() {
    let ov = |at| b(OB).charge_p(90, P::Overridden).value_ts(0).at("a", at);
    let mut ins = vec![join(
        "a",
        b(OL).charge_p(90, P::Overridden).value_ts(0).at("a", 0),
        0,
    )];
    for s in (3..100).step_by(3) {
        ins.push(up(
            "a",
            b(OL).charge_p(90, P::Overridden).value_ts(0).at("a", s),
            s,
        ));
    }
    for s in (100..160).step_by(2) {
        ins.push(up("a", ov(s), s));
    }
    let (e, d) = run(Engine::new(dcfg()), ins);
    assert!(crits(&d).is_empty(), "{d:?}");
    assert_eq!(e.policy_state().sources[0].comms, Comms::Ok);
}

// The on-battery rule needs ob_confirm even with threshold_hold 0.
#[test]
fn rule1_waits_for_ob_confirm_with_zero_threshold_hold() {
    let mut c = dcfg();
    c.threshold_hold = Duration::ZERO;
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    ins.extend(outage("a", 20, 24, |_| b(OB).charge(10)));
    let (e, d) = run(Engine::new(c), ins);
    assert!(crits(&d).is_empty(), "{d:?}");
    let (_, d) = e.step(
        Input::SourceUpdated(src("a", b(OB).charge(10).at("a", 25))),
        t(25),
    );
    assert_eq!(rules(&d), vec![Rule::Charge]);
}

// The stale rule is gated on a confirmed outage alone.
#[test]
fn stale_input_is_not_comms_lost_before_ob_confirm() {
    let mut ins = vec![join("a", b(OL).charge(90).value_ts(0).at("a", 0), 0)];
    for s in (3..100).step_by(3) {
        ins.push(up("a", b(OL).charge(90).value_ts(0).at("a", s), s));
    }
    ins.push(up("a", b(OB).charge(90).value_ts(0).at("a", 100), 100));
    ins.push(up("a", b(OB).charge(90).value_ts(0).at("a", 102), 102));
    let (e, d) = run(Engine::new(dcfg()), ins);
    assert_eq!(e.policy_state().sources[0].comms, Comms::Ok);
    assert!(
        !d.iter()
            .any(|d| matches!(d, Decision::CommsLost { source, .. } if &**source == "a")),
        "{d:?}"
    );
}

// On-battery LB counts held time from the start of the outage.
#[test]
fn lb_stuck_on_line_needs_debounce_after_outage_starts() {
    let mut c = dcfg();
    c.ob_confirm = Duration::ZERO;
    let mut ins = vec![join("a", b(OL).lb().charge(95).at("a", 0), 0)];
    for s in (3..60).step_by(3) {
        ins.push(up("a", b(OL).lb().charge(95).at("a", s), s));
    }
    for s in 60..=62 {
        ins.push(up("a", b(OB).lb().charge(95).at("a", s), s));
    }
    let (e, d) = run(Engine::new(c), ins);
    assert!(crits(&d).is_empty(), "{d:?}");
    let (_, d) = e.step(
        Input::SourceUpdated(src("a", b(OB).lb().charge(95).at("a", 63))),
        t(63),
    );
    assert_eq!(rules(&d), vec![Rule::DeviceLb]);
}

// A fresh read already applied must survive a late Restore.
#[test]
fn late_restore_does_not_override_a_fresh_read() {
    let late = Input::Restore(Restored {
        name: "a".into(),
        last_power: OB,
        on_battery_since: Some(t(150)),
        last_ok: Some(t(150)),
        since: t(150),
    });
    let ins = vec![
        join("a", b(OL).at("a", 199), 199),
        (late, 200),
        tick(300),
        tick(3000),
    ];
    let (e, d) = run(Engine::new(dcfg()), ins);
    assert!(crits(&d).is_empty(), "{d:?}");
    assert_eq!(e.policy_state().sources[0].last_power, OL);
}

// Decisions carry the engine's own event context.
fn secs_d(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn only<F: Fn(&Decision) -> bool>(d: &[Decision], f: F) -> Decision {
    let v: Vec<_> = d.iter().filter(|x| f(x)).collect();
    assert_eq!(v.len(), 1, "{d:?}");
    v[0].clone()
}

#[test]
fn on_battery_carries_charge_and_runtime() {
    let ins = vec![
        join("a", b(OL).at("a", 0), 0),
        up("a", b(OB).charge(80).runtime(600).at("a", 20), 20),
    ];
    let (_, d) = run(Engine::new(dcfg()), ins);
    let x = only(&d, |x| matches!(x, Decision::OnBattery { .. }));
    assert_eq!(
        x,
        Decision::OnBattery {
            source: "a".into(),
            charge: Some(80.0),
            runtime: Some(secs_d(600)),
        }
    );
}

#[test]
fn on_battery_omits_unknown_charge_and_runtime() {
    let mut v = b(OB);
    v.charge = None;
    let ins = vec![join("a", b(OL).at("a", 0), 0), up("a", v.at("a", 20), 20)];
    let (_, d) = run(Engine::new(dcfg()), ins);
    let x = only(&d, |x| matches!(x, Decision::OnBattery { .. }));
    assert!(matches!(
        x,
        Decision::OnBattery {
            charge: None,
            runtime: None,
            ..
        }
    ));
}

#[test]
fn outage_confirmed_carries_duration_charge_runtime() {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.push(up("a", b(OB).charge(90).at("a", 20), 20));
    ins.push(up("a", b(OB).charge(70).runtime(500).at("a", 26), 26));
    let (_, d) = run(Engine::new(dcfg()), ins);
    let x = only(&d, |x| matches!(x, Decision::OutageConfirmed { .. }));
    assert_eq!(
        x,
        Decision::OutageConfirmed {
            source: "a".into(),
            on_battery_for: secs_d(6),
            charge: Some(70.0),
            runtime: Some(secs_d(500)),
        }
    );
}

#[test]
fn outage_confirmed_counts_from_a_restored_on_battery_since() {
    // restored(195): on_battery_since 190, restore at 200
    let ins = vec![
        (restored(195), 200),
        up("a", b(OB).charge(60).at("a", 205), 205),
    ];
    let (_, d) = run(Engine::new(dcfg()), ins);
    let x = only(&d, |x| matches!(x, Decision::OutageConfirmed { .. }));
    assert!(
        matches!(
            x,
            Decision::OutageConfirmed {
                on_battery_for,
                charge: Some(c),
                runtime: None,
                ..
            } if on_battery_for == secs_d(15) && c == 60.0
        ),
        "{x:?}"
    );
}

#[test]
fn on_line_carries_on_battery_for() {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.push(up("a", b(OB).at("a", 20), 20));
    ins.push(up("a", b(OB).at("a", 26), 26));
    ins.push(up("a", b(OL).at("a", 27), 27));
    let (_, d) = run(Engine::new(dcfg()), ins);
    let x = only(&d, |x| matches!(x, Decision::OnLine { .. }));
    assert_eq!(
        x,
        Decision::OnLine {
            source: "a".into(),
            confirmed: true,
            on_battery_for: secs_d(7),
        }
    );
}

#[test]
fn low_battery_carries_charge() {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    ins.extend(outage("a", 20, 30, |s| {
        if s >= 22 {
            b(OB).lb().charge(44)
        } else {
            b(OB)
        }
    }));
    let (_, d) = run(Engine::new(dcfg()), ins);
    let x = only(&d, |x| matches!(x, Decision::LowBattery { .. }));
    assert_eq!(
        x,
        Decision::LowBattery {
            source: "a".into(),
            ignored: false,
            charge: Some(44.0),
        }
    );
}

#[test]
fn comms_lost_carries_lifecycle_age_and_last_power() {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 9));
    ins.push(tick(30));
    let (_, d) = run(Engine::new(dcfg()), ins);
    let x = only(&d, |x| matches!(x, Decision::CommsLost { .. }));
    assert_eq!(
        x,
        Decision::CommsLost {
            source: "a".into(),
            lifecycle: LifecycleState::Online,
            last_ok_age: Some(secs_d(21)),
            last_power: OL,
        }
    );
}

#[test]
fn comms_lost_age_uses_the_engine_owned_last_ok() {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 9));
    // a respawned view with no last_ok and no snapshot
    let blank = crate::engine::empty_view(&Arc::from("a"), LifecycleState::Lost, None);
    ins.push((Input::SourceRespawned(src("a", blank)), 12));
    ins.push(tick(40));
    let (_, d) = run(Engine::new(dcfg()), ins);
    let x = only(&d, |x| matches!(x, Decision::CommsLost { .. }));
    assert_eq!(
        x,
        Decision::CommsLost {
            source: "a".into(),
            lifecycle: LifecycleState::Lost,
            last_ok_age: Some(secs_d(3)),
            last_power: OL,
        }
    );
}

#[test]
fn on_line_after_a_restore_counts_from_the_restored_since() {
    // restored(195): on_battery_since 190, restore at 200
    let ins = vec![(restored(195), 200), up("a", b(OL).at("a", 205), 205)];
    let (_, d) = run(Engine::new(dcfg()), ins);
    let x = only(&d, |x| matches!(x, Decision::OnLine { .. }));
    assert!(
        matches!(
            x,
            Decision::OnLine { on_battery_for, .. } if on_battery_for == secs_d(15)
        ),
        "{x:?}"
    );
}

#[test]
fn on_line_duration_restarts_on_the_next_outage() {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    ins.push(up("a", b(OB).at("a", 20), 20));
    ins.push(up("a", b(OL).at("a", 22), 22));
    ins.push(up("a", b(OB).at("a", 30), 30));
    ins.push(up("a", b(OL).at("a", 35), 35));
    let (_, d) = run(Engine::new(dcfg()), ins);
    let got: Vec<Duration> = d
        .iter()
        .filter_map(|x| match x {
            Decision::OnLine { on_battery_for, .. } => Some(*on_battery_for),
            _ => None,
        })
        .collect();
    assert_eq!(got, vec![secs_d(2), secs_d(5)]);
}

#[test]
fn a_replayed_pre_restore_snapshot_gives_no_event_context() {
    // restore at 200, on battery since 198 (not yet confirmed)
    let r = Input::Restore(Restored {
        name: "a".into(),
        last_power: OB,
        on_battery_since: Some(t(198)),
        last_ok: Some(t(199)),
        since: t(200),
    });
    // no fresh snapshot ever: the replay's 33 % must not show
    let ins = vec![
        (r, 200),
        up("a", b(OB).charge(33).runtime(90).at("a", 150), 204),
        tick(205),
    ];
    let (_, d) = run(Engine::new(dcfg()), ins);
    let x = only(&d, |x| matches!(x, Decision::OutageConfirmed { .. }));
    assert!(
        matches!(
            x,
            Decision::OutageConfirmed {
                charge: None,
                runtime: None,
                ..
            }
        ),
        "{x:?}"
    );
}

#[test]
fn a_replayed_snapshot_carries_the_last_fresh_values() {
    let r = Input::Restore(Restored {
        name: "a".into(),
        last_power: OB,
        on_battery_since: Some(t(198)),
        last_ok: Some(t(199)),
        since: t(200),
    });
    let ins = vec![
        (r, 200),
        up("a", b(OB).charge(70).runtime(400).at("a", 201), 201),
        up("a", b(OB).charge(33).runtime(90).at("a", 150), 204),
        tick(205),
    ];
    let (_, d) = run(Engine::new(dcfg()), ins);
    let x = only(&d, |x| matches!(x, Decision::OutageConfirmed { .. }));
    assert!(
        matches!(
            x,
            Decision::OutageConfirmed {
                charge: Some(c),
                runtime: Some(r),
                ..
            } if c == 70.0 && r == secs_d(400)
        ),
        "{x:?}"
    );
}

// Per-source settings carried on `SourceInput`.

fn with(mut x: (Input, u64), s: SourceSettings) -> (Input, u64) {
    match &mut x.0 {
        Input::SourceJoined(i) | Input::SourceRespawned(i) | Input::SourceUpdated(i) => {
            i.settings = s;
        }
        _ => unreachable!(),
    }
    x
}

fn secs_of(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// `(source, second)` of every `DeviceLb` critical, stepping by hand.
fn lb_hits(mut e: Engine, ins: Vec<(Input, u64)>) -> Vec<(String, u64)> {
    let mut hits = vec![];
    for (i, at) in ins {
        let (n, d) = e.step(i, t(at));
        e = n;
        for x in d {
            if let Decision::SourceCritical {
                source,
                rule: Rule::DeviceLb,
                ..
            } = x
            {
                hits.push((source.to_string(), at));
            }
        }
    }
    hits
}

/// Two sources on line to 18, then on battery with LB from 20 to 40.
fn two_lb(a: SourceSettings, b_: SourceSettings) -> Vec<(Input, u64)> {
    let mut ins = vec![
        with(join("a", b(OL).at("a", 0), 0), a.clone()),
        with(join("b", b(OL).at("b", 0), 0), b_.clone()),
    ];
    for s in (3..=18).step_by(3) {
        ins.push(with(up("a", b(OL).at("a", s), s), a.clone()));
        ins.push(with(up("b", b(OL).at("b", s), s), b_.clone()));
    }
    for s in 20..=40 {
        ins.push(with(up("a", b(OB).lb().at("a", s), s), a.clone()));
        ins.push(with(up("b", b(OB).lb().at("b", s), s), b_.clone()));
    }
    ins
}

#[test]
fn per_source_lb_debounce_fires_the_short_one_first() {
    let a = SourceSettings {
        lb_debounce: Some(secs_of(1)),
        ..Default::default()
    };
    let b_ = SourceSettings {
        lb_debounce: Some(secs_of(10)),
        ..Default::default()
    };
    let hits = lb_hits(Engine::new(dcfg()), two_lb(a, b_));
    // Confirmed at 25; a held 1 s by then, b held 10 s from 20.
    assert_eq!(hits, vec![("a".into(), 25), ("b".into(), 30)]);
}

#[test]
fn lb_debounce_falls_back_to_the_configured_name_then_the_host() {
    let mut c = dcfg();
    c.lb_debounce = secs_of(10);
    c.source_lb_debounce.insert("a".into(), secs_of(1));
    let hits = lb_hits(
        Engine::new(c),
        two_lb(Default::default(), Default::default()),
    );
    assert_eq!(hits, vec![("a".into(), 25), ("b".into(), 30)]);
}

#[test]
fn ignore_lb_is_per_source() {
    let a = SourceSettings {
        ignore_lb: true,
        ..Default::default()
    };
    let (_, d) = run(Engine::new(dcfg()), two_lb(a, Default::default()));
    let crit: Vec<_> = d
        .iter()
        .filter_map(|x| match x {
            Decision::SourceCritical { source, rule, .. } => Some((source.to_string(), *rule)),
            _ => None,
        })
        .collect();
    assert_eq!(crit, vec![("b".to_string(), Rule::DeviceLb)]);
    assert!(d.iter().any(
        |x| matches!(x, Decision::LowBattery { source, ignored: true, .. } if &**source == "a")
    ));
    assert!(d.iter().any(
        |x| matches!(x, Decision::LowBattery { source, ignored: false, .. } if &**source == "b")
    ));
}

#[test]
fn source_settings_charge_low_beats_the_config_map() {
    let run_with = |settings: SourceSettings, map: Option<u32>| {
        let mut c = dcfg();
        if let Some(n) = map {
            c.source_charge_low.insert("a".into(), n);
        }
        let mut ins = vec![with(join("a", b(OL).at("a", 0), 0), settings.clone())];
        for s in (3..=18).step_by(3) {
            ins.push(with(up("a", b(OL).at("a", s), s), settings.clone()));
        }
        for s in 20..=40 {
            ins.push(with(
                up("a", b(OB).charge(40).at("a", s), s),
                settings.clone(),
            ));
        }
        run(Engine::new(c), ins).1
    };
    // Map says 60 (would trip at 40), the source's own 20 wins.
    let d = run_with(
        SourceSettings {
            charge_low: Some(20),
            ..Default::default()
        },
        Some(60),
    );
    assert!(rules(&d).is_empty());
    // Host 30 would not trip at 40; the source's 50 does, with its limit.
    let d = run_with(
        SourceSettings {
            charge_low: Some(50),
            ..Default::default()
        },
        None,
    );
    assert!(d.iter().any(|x| matches!(
        x,
        Decision::SourceCritical {
            rule: Rule::Charge,
            limit: Some(50),
            ..
        }
    )));
    // Nothing set: the config map still applies.
    let d = run_with(SourceSettings::default(), Some(60));
    assert_eq!(rules(&d), vec![Rule::Charge]);
}

#[test]
fn runtime_low_from_source_settings() {
    let s = SourceSettings {
        runtime_low: Some(secs_of(900)),
        ..Default::default()
    };
    let mut ins = vec![with(join("a", b(OL).at("a", 0), 0), s.clone())];
    ins.extend(
        (3..=18)
            .step_by(3)
            .map(|x| with(up("a", b(OL).at("a", x), x), s.clone())),
    );
    ins.extend((20..=40).map(|x| with(up("a", b(OB).runtime(600).at("a", x), x), s.clone())));
    let (_, d) = run(Engine::new(dcfg()), ins);
    assert_eq!(rules(&d), vec![Rule::Runtime]);
}

#[test]
fn a_settings_update_mid_hold_does_not_reset_the_hold() {
    // Charge 25 from 20 (host 30): the hold runs. At 22 the threshold is
    // raised; the critical still lands when the first hold ends, not later.
    let raised = SourceSettings {
        charge_low: Some(40),
        ..Default::default()
    };
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    ins.extend(outage("a", 20, 21, |_| b(OB).charge(25)));
    ins.extend((22..=40).map(|s| with(up("a", b(OB).charge(25).at("a", s), s), raised.clone())));
    let mut e = Engine::new(dcfg());
    let mut at_crit = None;
    for (i, at) in ins {
        let (n, d) = e.step(i, t(at));
        e = n;
        if d.iter()
            .any(|x| matches!(x, Decision::SourceCritical { .. }))
        {
            at_crit.get_or_insert(at);
        }
    }
    assert_eq!(at_crit, Some(25));
}

#[test]
fn a_restored_source_takes_the_joining_devices_settings() {
    // Restored on battery at 200; the device joins at 201 with the profile's
    // charge_low 50 (host 30): charge 40 holds 5 s, then critical.
    let set = SourceSettings {
        charge_low: Some(50),
        ..Default::default()
    };
    let mut ins = vec![
        (restored(199), 200),
        with(join("a", b(OB).charge(40).at("a", 201), 201), set.clone()),
    ];
    ins.extend((202..=215).map(|s| with(up("a", b(OB).charge(40).at("a", s), s), set.clone())));
    let (_, d) = run(Engine::new(dcfg()), ins);
    assert!(
        d.iter().any(|x| matches!(
            x,
            Decision::SourceCritical {
                rule: Rule::Charge,
                limit: Some(50),
                ..
            }
        )),
        "{d:?}"
    );
}

// `Input::Reconfigure` swaps the thresholds and timings.

fn rcfg() -> PolicyConfig {
    PolicyConfig {
        ob_confirm: Duration::ZERO,
        settle: Duration::ZERO,
        lb_debounce: Duration::ZERO,
        threshold_hold: Duration::from_secs(10),
        charge_low: 20,
        boot_id: "boot1".into(),
        ..PolicyConfig::default()
    }
}

#[test]
fn reconfigure_threshold_applies_from_the_next_step() {
    let c = PolicyConfig {
        threshold_hold: Duration::ZERO,
        ..rcfg()
    };
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    ins.extend(outage("a", 20, 22, |_| b(OB).charge(25)));
    let (e, d) = run(Engine::new(c.clone()), ins);
    assert!(crits(&d).is_empty(), "25 is above charge_low 20");
    let (e, d) = e.step(
        Input::Reconfigure(PolicyConfig {
            charge_low: 30,
            ..c
        }),
        t(23),
    );
    assert!(crits(&d).is_empty(), "timers advance on a sample");
    let (_, d) = e.step(
        Input::SourceUpdated(src("a", b(OB).charge(25).at("a", 24))),
        t(24),
    );
    assert_eq!(crits(&d), vec![Decision::Critical], "{d:?}");
}

#[test]
fn reconfigure_keeps_the_start_of_a_running_hold() {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    ins.extend(outage("a", 20, 21, |_| b(OB).charge(10)));
    let (e, d) = run(Engine::new(rcfg()), ins);
    assert!(crits(&d).is_empty());
    let shorter = PolicyConfig {
        threshold_hold: Duration::from_secs(3),
        ..rcfg()
    };
    let (e, d) = e.step(Input::Reconfigure(shorter), t(22));
    assert!(crits(&d).is_empty(), "held 2 s of 3");
    let (_, d) = e.step(
        Input::SourceUpdated(src("a", b(OB).charge(10).at("a", 23))),
        t(23),
    );
    assert_eq!(crits(&d), vec![Decision::Critical], "hold began at 20");
}

#[test]
fn reconfigure_keeps_boot_id_live_sources_and_min_supplies() {
    let c = PolicyConfig {
        min_supplies: Some(1),
        sources: [("a".into(), Some(1))].into(),
        grace: Duration::ZERO,
        threshold_hold: Duration::ZERO,
        ..rcfg()
    };
    let e = Engine::new(c.clone());
    let (e, _) = e.step(Input::Mode(CommitMode::Live), t(1));
    let other = PolicyConfig {
        min_supplies: Some(5),
        sources: BTreeMap::new(),
        boot_id: "other".into(),
        live: false,
        charge_low: 40,
        ..c
    };
    let (e, _) = e.step(Input::Reconfigure(other), t(2));
    assert_eq!(e.policy_state().min_supplies, 1);
    assert_eq!(e.policy_state().sources.len(), 1);
    let mut ins = vec![join("a", b(OL).at("a", 3), 3)];
    ins.extend(outage("a", 4, 6, |_| b(OB).charge(35)));
    let (_, d) = run(e, ins);
    assert!(
        d.iter().any(|x| matches!(x,
            Decision::Commit { boot_id, mode: CommitMode::Live, .. } if boot_id == "boot1")),
        "{d:?}"
    );
}

#[test]
fn reconfigure_keeps_a_devices_own_settings() {
    let set = SourceSettings {
        charge_low: Some(50),
        ..Default::default()
    };
    let c = PolicyConfig {
        threshold_hold: Duration::ZERO,
        ..rcfg()
    };
    let with = |(i, at): (Input, u64), s: &SourceSettings| match i {
        Input::SourceJoined(mut x) => {
            x.settings = s.clone();
            (Input::SourceJoined(x), at)
        }
        Input::SourceUpdated(mut x) => {
            x.settings = s.clone();
            (Input::SourceUpdated(x), at)
        }
        o => (o, at),
    };
    let e = Engine::new(c.clone());
    let (e, _) = run(e, vec![with(join("a", b(OL).at("a", 0), 0), &set), tick(1)]);
    let (e, _) = e.step(
        Input::Reconfigure(PolicyConfig {
            charge_low: 10,
            ..c
        }),
        t(2),
    );
    let (_, d) = run(
        e,
        vec![
            tick(3),
            with(up("a", b(OB).charge(40).at("a", 4), 4), &set),
            tick(5),
        ],
    );
    assert!(
        d.iter().any(|x| matches!(
            x,
            Decision::SourceCritical {
                rule: Rule::Charge,
                limit: Some(50),
                ..
            }
        )),
        "{d:?}"
    );
}

mod hold;
