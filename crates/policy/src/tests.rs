use super::*;
use proptest::prelude::*;
use rupsd_types::{
    BootTime, CanonicalSnapshot, Comms, DeviceKey, DeviceView, Flag, LifecycleState, Power,
    Provenance, Scalar, SourceInput, SourceSettings, Status, StatusFlags, Value,
};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

fn t(s: u64) -> BootTime {
    BootTime(Duration::from_secs(s))
}

fn cfg(min: Option<u32>) -> PolicyConfig {
    cfgs(min, &[])
}

/// These tests predate the timers: no confirm, hold, debounce or settle.
fn cfgs(min: Option<u32>, sources: &[(&str, Option<u32>)]) -> PolicyConfig {
    PolicyConfig {
        min_supplies: min,
        sources: sources.iter().map(|(n, p)| ((*n).into(), *p)).collect(),
        ob_confirm: Duration::ZERO,
        lb_debounce: Duration::ZERO,
        threshold_hold: Duration::ZERO,
        settle: Duration::ZERO,
        ..PolicyConfig::default()
    }
}

fn view(name: &str, power: Power, low: bool, charge: Option<i64>, last_ok: u64) -> DeviceView {
    let mut flags = StatusFlags::default();
    flags.insert(match power {
        Power::OnBattery => Flag::OnBattery,
        _ => Flag::OnLine,
    });
    if low {
        flags.insert(Flag::LowBattery);
    }
    let mut values = BTreeMap::new();
    if let Some(c) = charge {
        values.insert(
            Arc::from("battery.charge"),
            Value {
                v: Scalar::Int(c),
                unit: None,
                provenance: Provenance::Measured,
                source: "test".into(),
                inputs: BTreeMap::new(),
                ts: t(last_ok),
            },
        );
    }
    DeviceView {
        name: name.into(),
        key: DeviceKey(format!("hid:{name}")),
        lifecycle: LifecycleState::Online,
        snapshot: Some(Arc::new(CanonicalSnapshot {
            values,
            status: Status {
                power,
                flags,
                unknown: StatusFlags::default(),
            },
            read_at: t(last_ok),
        })),
        last_ok: Some(t(last_ok)),
        profile: None,
    }
}

fn ol(name: &str, at: u64) -> DeviceView {
    view(name, Power::OnLine, false, Some(100), at)
}
fn ob_low(name: &str, at: u64) -> DeviceView {
    view(name, Power::OnBattery, true, Some(50), at)
}

fn src(name: &str, v: DeviceView) -> SourceInput {
    SourceInput {
        name: name.into(),
        view: v,
        settings: SourceSettings::default(),
    }
}

fn run(mut e: Engine, inputs: Vec<(Input, u64)>) -> (Engine, Vec<Decision>) {
    let mut all = vec![];
    for (i, at) in inputs {
        let (n, mut d) = e.step(i, t(at));
        e = n;
        all.append(&mut d);
    }
    (e, all)
}

fn edges(d: &[Decision]) -> Vec<Decision> {
    d.iter()
        .filter(|d| matches!(d, Decision::Critical | Decision::Recovered))
        .cloned()
        .collect()
}

#[test]
fn single_source_critical_once_then_recovered() {
    let (e, d) = run(
        Engine::new(cfg(None)),
        vec![
            (Input::SourceJoined(src("a", ol("a", 1))), 1),
            (Input::SourceUpdated(src("a", ob_low("a", 2))), 2),
            (Input::Tick, 3),
            (Input::SourceUpdated(src("a", ob_low("a", 4))), 4),
            (Input::Tick, 5),
        ],
    );
    assert_eq!(edges(&d), vec![Decision::Critical]);
    assert!(!e.supplied());
    let (e, d) = e.step(Input::SourceUpdated(src("a", ol("a", 6))), t(6));
    assert_eq!(edges(&d), vec![Decision::Recovered]);
    assert!(e.supplied());
}

#[test]
fn charge_at_or_below_low_on_battery_is_critical() {
    let (_, d) = run(
        Engine::new(cfg(None)),
        vec![
            (Input::SourceJoined(src("a", ol("a", 1))), 1),
            (
                Input::SourceUpdated(src("a", view("a", Power::OnBattery, false, Some(31), 2))),
                2,
            ),
            (
                Input::SourceUpdated(src("a", view("a", Power::OnBattery, false, Some(30), 3))),
                3,
            ),
        ],
    );
    assert_eq!(edges(&d), vec![Decision::Critical]);
}

#[test]
fn low_charge_on_line_is_not_critical() {
    let (e, d) = run(
        Engine::new(cfg(None)),
        vec![(
            Input::SourceJoined(src("a", view("a", Power::OnLine, true, Some(5), 1))),
            1,
        )],
    );
    assert!(edges(&d).is_empty());
    assert!(e.supplied());
}

// Several UPSes, nothing configured:
// every power_value 1, min_supplies = the sum, so ANY critical UPS shuts down.
#[test]
fn two_unconfigured_sources_any_critical_is_not_supplied() {
    let (e, d) = run(
        Engine::new(cfg(None)),
        vec![
            (Input::SourceJoined(src("a", ol("a", 1))), 1),
            (Input::SourceJoined(src("b", ol("b", 1))), 1),
            (Input::SourceUpdated(src("b", ob_low("b", 2))), 2),
        ],
    );
    assert_eq!(e.min_supplies(), 2);
    assert_eq!(edges(&d), vec![Decision::Critical]);
    assert!(d.contains(&Decision::Warning(Warning::AssumedSupply {
        source: "b".into()
    })));
}

// dual PSU, both power_value 1, min_supplies 1 configured:
// one critical source leaves the host supplied.
#[test]
fn configured_dual_psu_one_critical_still_supplied() {
    let (e, d) = run(
        Engine::new(cfgs(Some(1), &[("a", Some(1)), ("b", Some(1))])),
        vec![
            (Input::SourceJoined(src("a", ol("a", 1))), 1),
            (Input::SourceJoined(src("b", ol("b", 1))), 1),
            (Input::SourceUpdated(src("b", ob_low("b", 2))), 2),
        ],
    );
    assert!(e.supplied());
    assert!(edges(&d).is_empty());
    let (e, d) = e.step(Input::SourceUpdated(src("a", ob_low("a", 3))), t(3));
    assert!(!e.supplied());
    assert_eq!(edges(&d), vec![Decision::Critical]);
}

// only power_values configured, min_supplies unset:
// min = sum of configured power values; a power_value 0 UPS never counts.
#[test]
fn configured_power_values_default_min_is_their_sum() {
    let (e, d) = run(
        Engine::new(cfgs(None, &[("a", Some(1)), ("sw", Some(0))])),
        vec![
            (Input::SourceJoined(src("a", ol("a", 1))), 1),
            (Input::SourceJoined(src("sw", ol("sw", 1))), 1),
            (Input::SourceUpdated(src("sw", ob_low("sw", 2))), 2),
        ],
    );
    assert_eq!(e.min_supplies(), 1);
    assert!(e.supplied());
    assert!(edges(&d).is_empty());
}

// in a configured setup an unconfigured joiner gets 0 and a warning.
#[test]
fn unconfigured_joiner_in_configured_setup_is_monitored_only() {
    let (e, d) = run(
        Engine::new(cfgs(Some(1), &[("a", Some(1))])),
        vec![
            (Input::SourceJoined(src("a", ol("a", 1))), 1),
            (Input::SourceJoined(src("x", ol("x", 2))), 2),
        ],
    );
    assert!(d.contains(&Decision::Warning(Warning::MonitoredOnly {
        source: "x".into()
    })));
    let ps = e.policy_state();
    assert_eq!(
        ps.sources
            .iter()
            .find(|s| &*s.name == "x")
            .unwrap()
            .power_value,
        0
    );
    assert_eq!(e.min_supplies(), 1);
}

// a later hotplug must not turn "any critical" into "all critical".
#[test]
fn join_recomputes_unconfigured_min() {
    let (e, _) = run(
        Engine::new(cfg(None)),
        vec![
            (Input::SourceJoined(src("a", ol("a", 1))), 1),
            (Input::SourceJoined(src("b", ol("b", 2))), 2),
            (Input::SourceJoined(src("c", ol("c", 3))), 3),
        ],
    );
    assert_eq!(e.min_supplies(), 3);
}

// forget recomputes min_supplies when nothing is configured.
#[test]
fn forget_recomputes_unconfigured_min_not_configured() {
    let joins = |c| {
        vec![
            (Input::SourceJoined(src("a", ol("a", 1))), 1),
            (Input::SourceJoined(src("b", ol("b", 1))), 1),
            (Input::SourceForgotten("b".into()), 2),
        ]
        .into_iter()
        .fold((Engine::new(c), vec![]), |(e, mut all), (i, at)| {
            let (e, mut d) = e.step(i, t(at));
            all.append(&mut d);
            (e, all)
        })
    };
    let (e, _) = joins(cfg(None));
    assert_eq!(e.min_supplies(), 1);
    assert_eq!(e.policy_state().sources.len(), 1);
    let (e, _) = joins(cfg(Some(2)));
    assert_eq!(e.min_supplies(), 2);
}

// Configured (power_value) setups never recompute on forget either.
#[test]
fn forget_in_configured_setup_keeps_min() {
    let (e, _) = run(
        Engine::new(cfgs(None, &[("a", Some(1)), ("b", Some(1)), ("x", None)])),
        vec![
            (Input::SourceJoined(src("a", ol("a", 1))), 1),
            (Input::SourceJoined(src("x", ol("x", 1))), 1),
            (Input::SourceForgotten("x".into()), 2),
        ],
    );
    assert_eq!(e.min_supplies(), 2);
}

// a YAML-named source cannot be forgotten.
#[test]
fn forgetting_a_yaml_named_source_is_refused() {
    let (e, d) = run(
        Engine::new(cfgs(None, &[("a", Some(1)), ("b", Some(1))])),
        vec![
            (Input::SourceJoined(src("a", ol("a", 1))), 1),
            (Input::SourceForgotten("a".into()), 2),
            (Input::SourceForgotten("b".into()), 2),
        ],
    );
    assert_eq!(e.policy_state().sources.len(), 2);
    assert_eq!(e.min_supplies(), 2);
    assert_eq!(
        d.iter()
            .filter(|d| matches!(d, Decision::Warning(Warning::ForgetRefused { .. })))
            .count(),
        2
    );
}

// Join order must not matter: x first, then the YAML-named a and b.
#[test]
fn unconfigured_joiner_first_still_gets_zero() {
    let (e, d) = run(
        Engine::new(cfgs(None, &[("a", Some(1)), ("b", Some(1))])),
        vec![
            (Input::SourceJoined(src("x", ol("x", 1))), 1),
            (Input::SourceJoined(src("a", ol("a", 1))), 1),
            (Input::SourceJoined(src("b", ol("b", 1))), 1),
        ],
    );
    let ps = e.policy_state();
    let pv = |n: &str| {
        ps.sources
            .iter()
            .find(|s| &*s.name == n)
            .unwrap()
            .power_value
    };
    assert_eq!((pv("x"), pv("a"), pv("b")), (0, 1, 1));
    assert_eq!(e.min_supplies(), 2);
    assert!(d.contains(&Decision::Warning(Warning::MonitoredOnly {
        source: "x".into()
    })));
    assert!(edges(&d).is_empty());
}

// Configured sources are expected at every boot; never seen = comms lost, warn only.
#[test]
fn configured_source_never_seen_is_listed_comms_lost_not_critical() {
    let (e, d) = run(
        Engine::new(cfgs(None, &[("a", Some(1)), ("b", Some(1))])),
        vec![
            (Input::Tick, 1),
            (Input::SourceJoined(src("a", ol("a", 2))), 2),
            (Input::Tick, 3),
        ],
    );
    assert!(edges(&d).is_empty());
    assert!(e.supplied());
    let ps = e.policy_state();
    let b = ps.sources.iter().find(|s| &*s.name == "b").unwrap();
    assert_eq!(
        (b.comms, b.critical, b.last_power),
        (Comms::Lost, false, Power::Unknown)
    );
    assert_eq!(ps.min_supplies, 2);
}

#[test]
fn tick_before_any_join_in_configured_mode_is_not_critical() {
    let (e, d) = run(
        Engine::new(cfgs(Some(1), &[("a", Some(1))])),
        vec![(Input::Tick, 1)],
    );
    assert!(edges(&d).is_empty());
    assert!(e.supplied());
    assert_eq!(e.policy_state().sources[0].comms, Comms::Lost);
}

// derived min_supplies 0 means no source feeds this host.
#[test]
fn all_zero_power_values_never_critical_and_warn_once() {
    let (e, d) = run(
        Engine::new(cfgs(None, &[("a", Some(0)), ("b", Some(0))])),
        vec![
            (Input::SourceJoined(src("a", ob_low("a", 1))), 1),
            (Input::Tick, 2),
            (Input::SourceUpdated(src("b", ob_low("b", 3))), 3),
        ],
    );
    assert_eq!(e.min_supplies(), 0);
    assert!(edges(&d).is_empty());
    assert!(e.supplied());
    let n = d
        .iter()
        .filter(|d| **d == Decision::Warning(Warning::NoSupplyingSource))
        .count();
    assert_eq!(n, 1);
}

#[test]
fn no_sources_unconfigured_never_critical_and_warns_once() {
    let (e, d) = run(
        Engine::new(cfg(None)),
        vec![(Input::Tick, 1), (Input::Tick, 2)],
    );
    assert!(e.supplied() && edges(&d).is_empty());
    assert_eq!(
        d.iter()
            .filter(|d| matches!(d, Decision::Warning(_)))
            .cloned()
            .collect::<Vec<_>>(),
        vec![Decision::Warning(Warning::NoSupplyingSource)]
    );
}

#[test]
fn forgetting_the_critical_source_recovers() {
    let (e, d) = run(
        Engine::new(cfg(None)),
        vec![
            (Input::SourceJoined(src("a", ol("a", 1))), 1),
            (Input::SourceJoined(src("b", ol("b", 1))), 1),
            (Input::SourceUpdated(src("b", ob_low("b", 2))), 2),
            (Input::SourceForgotten("b".into()), 3),
        ],
    );
    assert_eq!(edges(&d), vec![Decision::Critical, Decision::Recovered]);
    assert!(e.supplied());
}

#[test]
fn respawn_keeps_state_and_swaps_view() {
    let (e, _) = run(
        Engine::new(cfg(None)),
        vec![
            (Input::SourceJoined(src("a", ol("a", 1))), 1),
            (
                Input::SourceUpdated(src("a", view("a", Power::OnBattery, false, Some(90), 5))),
                5,
            ),
        ],
    );
    let since = e.policy_state().sources[0].on_battery_since;
    assert_eq!(since, Some(t(5)));
    let mut v = view("a", Power::OnBattery, false, Some(80), 9);
    v.key = DeviceKey("hid:new".into());
    let (e, d) = e.step(Input::SourceRespawned(src("a", v)), t(9));
    assert!(d.is_empty());
    let s = &e.policy_state().sources[0];
    assert_eq!(s.on_battery_since, Some(t(5)));
    assert_eq!(s.power_value, 1, "respawn keeps the source's power_value");
    assert_eq!(s.last_power, Power::OnBattery);
}

#[test]
fn policy_state_projection() {
    let (e, _) = run(
        Engine::new(cfg(None)),
        vec![
            (Input::SourceJoined(src("a", ol("a", 1))), 1),
            (Input::Tick, 100),
        ],
    );
    let ps = e.policy_state();
    assert_eq!(ps.min_supplies, 1);
    let s = &ps.sources[0];
    assert_eq!((&*s.name, s.power_value, s.critical), ("a", 1, false));
    assert_eq!(s.last_power, Power::OnLine);
    // last_ok 1 s, now 100 s, stale_after 15 s
    assert_eq!(s.comms, Comms::Lost);
    assert!(ps.countdown.is_none() && ps.commit.is_none());
}

fn arb_input() -> impl Strategy<Value = Input> {
    let name = prop::sample::select(vec!["a", "b", "c"]);
    let v = (
        any::<bool>(),
        any::<bool>(),
        prop::option::of(0i64..101),
        0u64..50,
    );
    (0u8..9, name, v).prop_map(|(k, n, (ob, low, ch, at))| {
        let p = if ob { Power::OnBattery } else { Power::OnLine };
        let s = src(n, view(n, p, low, ch, at));
        match k {
            0 => Input::SourceJoined(s),
            1 => Input::SourceRespawned(s),
            2 => Input::SourceUpdated(s),
            3 => Input::SourceForgotten(n.into()),
            4 => Input::ReadingsStale,
            5 => Input::Mode(CommitMode::Live),
            6 => Input::RestartCountdown,
            7 => Input::Hold {
                source: n.into(),
                on: ob,
            },
            _ => Input::Tick,
        }
    })
}

proptest! {
    #[test]
    fn deterministic_and_edges_alternate(
        ins in prop::collection::vec((arb_input(), 0u64..100), 0..40),
        min in prop::option::of(1u32..4),
        pv in prop::collection::vec(prop::option::of(0u32..3), 3),
    ) {
        let names = ["a", "b", "c"];
        let srcs: Vec<(&str, Option<u32>)> = names.iter().copied().zip(pv).collect();
        let c = cfgs(min, &srcs);
        let sat = c.validate().is_ok();
        let (e1, d1) = run(Engine::new(c.clone()), ins.clone());
        let (e2, d2) = run(Engine::new(c), ins);
        if !sat {
            prop_assert!(edges(&d1).is_empty(), "unsatisfiable config never Critical");
        }
        prop_assert_eq!(&e1, &e2);
        prop_assert_eq!(&d1, &d2);
        // edges strictly alternate, starting with Critical
        let ed = edges(&d1);
        for (i, d) in ed.iter().enumerate() {
            let want = if i.is_multiple_of(2) { Decision::Critical } else { Decision::Recovered };
            prop_assert_eq!(d, &want);
        }
        prop_assert_eq!(e1.supplied(), ed.len().is_multiple_of(2));
    }
}

proptest! {
    #[test]
    fn a_countdown_is_cancelled_only_after_pending_and_commits_in_its_mode(
        ins in prop::collection::vec((arb_input(), 0u64..100), 0..40),
        grace in 0u64..30,
        start_live in any::<bool>(),
    ) {
        let mut c = cfgs(Some(1), &[("a", Some(1)), ("b", Some(1)), ("c", Some(1))]);
        c.grace = Duration::from_secs(grace);
        c.live = start_live;
        let mut e = Engine::new(c);
        let mut live = start_live;
        let mut open: Option<bool> = None;
        for (i, at) in ins {
            // The loop's gate: a running countdown is restarted instead.
            let i = match i {
                Input::Mode(CommitMode::Live) if e.policy_state().countdown.is_some() => {
                    Input::RestartCountdown
                }
                i => i,
            };
            if matches!(i, Input::Mode(CommitMode::Live) | Input::RestartCountdown)
                && (matches!(i, Input::Mode(_)) || e.policy_state().countdown.is_some())
            {
                live = true;
            }
            let (n, ds) = e.step(i, t(at));
            e = n;
            for d in ds {
                match d {
                    Decision::ShutdownPending { .. } => {
                        prop_assert!(open.is_none(), "a second pending while one is open");
                        open = Some(live);
                    }
                    Decision::Cancelled { .. } => {
                        prop_assert!(open.is_some(), "cancelled without a pending");
                        open = None;
                    }
                    Decision::Commit { mode, .. } => {
                        if let Some(m) = open.take() {
                            let want = if m { CommitMode::Live } else { CommitMode::DryRun };
                            prop_assert_eq!(mode, want, "committed in another mode than it counted in");
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

#[test]
fn on_battery_since_is_the_sample_read_time_not_now() {
    let (e, _) = run(
        Engine::new(cfg(None)),
        vec![(
            Input::SourceJoined(src("a", view("a", Power::OnBattery, false, Some(90), 5))),
            12,
        )],
    );
    assert_eq!(e.policy_state().sources[0].on_battery_since, Some(t(5)));
}

#[test]
fn per_device_charge_low_applies() {
    let mut c = cfg(None);
    c.sources.insert("a".into(), None);
    c.source_charge_low.insert("a".into(), 60);
    let (_, d) = run(
        Engine::new(c),
        vec![(
            Input::SourceJoined(src("a", view("a", Power::OnBattery, false, Some(55), 1))),
            1,
        )],
    );
    assert_eq!(edges(&d), vec![Decision::Critical]);
}

#[test]
fn validate_rejects_min_above_sum() {
    let e = cfg(Some(1)).validate().unwrap_err();
    assert_eq!(e, ConfigError::UnsatisfiableMinSupplies { min: 1, sum: 0 });
    let msg = e.to_string();
    assert!(msg.contains('1') && msg.contains('0'));
    let c = cfgs(Some(2), &[("a", Some(1))]);
    assert_eq!(
        c.validate(),
        Err(ConfigError::UnsatisfiableMinSupplies { min: 2, sum: 1 })
    );
    assert!(cfgs(Some(1), &[("a", Some(1))]).validate().is_ok());
}

#[test]
fn unsatisfiable_min_never_critical_warns_once() {
    for c in [cfg(Some(1)), cfgs(Some(2), &[("a", Some(1))])] {
        let w = Warning::UnsatisfiableMinSupplies {
            min: c.min_supplies.unwrap(),
            sum: c.power_sum(),
        };
        let (e, d) = run(
            Engine::new(c),
            vec![
                (Input::Tick, 1),
                (Input::SourceJoined(src("a", ob_low("a", 2))), 2),
                (Input::SourceUpdated(src("a", ob_low("a", 3))), 3),
            ],
        );
        assert!(edges(&d).is_empty() && e.supplied());
        assert_eq!(
            d.iter()
                .filter(|x| **x == Decision::Warning(w.clone()))
                .count(),
            1
        );
    }
}

#[test]
fn join_uses_charge_low_for_unlisted_names() {
    let mut c = cfg(None);
    c.source_charge_low.insert("z".into(), 60);
    let (_, d) = run(
        Engine::new(c),
        vec![(
            Input::SourceJoined(src("z", view("z", Power::OnBattery, false, Some(55), 1))),
            1,
        )],
    );
    assert_eq!(edges(&d), vec![Decision::Critical]);
}

mod countdown;
mod critical;

// Comms are lost when stale, lost or needs-intervention.
// Recovering and Connecting with a fresh last_ok stay ok, because
// stale_after exists to absorb a self-reset.
#[test]
fn comms_lost_on_stale_lost_or_needs_intervention_only() {
    let comms_for = |lc: LifecycleState, now: u64| {
        let mut v = ol("a", 1);
        v.lifecycle = lc;
        let (e, _) = run(
            Engine::new(cfg(None)),
            vec![(Input::SourceJoined(src("a", v)), 1), (Input::Tick, now)],
        );
        e.policy_state().sources[0].comms
    };
    let recovering = || LifecycleState::Recovering {
        cause: rupsd_types::ErrorClass::Timeout,
    };
    for lc in [
        LifecycleState::Online,
        LifecycleState::Degraded,
        LifecycleState::Connecting,
        recovering(),
    ] {
        assert_eq!(comms_for(lc.clone(), 2), Comms::Ok, "{lc:?} fresh");
        assert_eq!(comms_for(lc.clone(), 10_000), Comms::Lost, "{lc:?} stale");
    }
    for lc in [
        LifecycleState::Lost,
        LifecycleState::NeedsIntervention {
            hint: "replug".into(),
        },
    ] {
        assert_eq!(comms_for(lc.clone(), 2), Comms::Lost, "{lc:?} fresh");
    }
}
