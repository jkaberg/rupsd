//! A held source (a self-test, not an outage). The device's low
//! battery and the charge and runtime thresholds wait; time on battery,
//! comms loss and the runtime floor never do.
use super::*;

fn hold(name: &str, on: bool, at: u64) -> (Input, u64) {
    (
        Input::Hold {
            source: name.into(),
            on,
        },
        at,
    )
}

/// Floor 60 s (the default), runtime_low 300 s.
fn hcfg() -> PolicyConfig {
    dcfg()
}

/// A test: on battery, low battery, charge 5, runtime 400.
fn testing(from: u64, to: u64) -> Vec<(Input, u64)> {
    outage("a", from, to, |_| b(OB).lb().charge(5).runtime(400))
}

fn healthy_then_held() -> Vec<(Input, u64)> {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    ins.push(hold("a", true, 19));
    ins
}

/// The first step time at which `ins` has raised a `SourceCritical`.
fn first_critical(c: &PolicyConfig, ins: &[(Input, u64)]) -> Option<u64> {
    let mut e = Engine::new(c.clone());
    for (i, at) in ins {
        let (n, d) = e.step(i.clone(), t(*at));
        e = n;
        if !rules(&d).is_empty() {
            return Some(*at);
        }
    }
    None
}

#[test]
fn a_held_source_is_not_critical_on_low_battery_charge_or_runtime() {
    let mut ins = healthy_then_held();
    ins.extend(testing(20, 80));
    let (e, d) = run(Engine::new(hcfg()), ins);
    assert!(rules(&d).is_empty(), "{:?}", rules(&d));
    assert!(e.supplied());
    // The readings are still reported as they are.
    assert!(d.iter().any(|x| matches!(x, Decision::OnBattery { .. })));
    assert!(d.iter().any(|x| matches!(x, Decision::LowBattery { .. })));
}

#[test]
fn what_was_held_counts_at_once_when_the_hold_ends() {
    let mut ins = healthy_then_held();
    ins.extend(testing(20, 40));
    let (e, d) = run(Engine::new(hcfg()), ins);
    assert!(rules(&d).is_empty());
    let (e, d) = e.step(hold("a", false, 41).0, t(41));
    assert_eq!(rules(&d), vec![Rule::DeviceLb], "{d:?}");
    assert!(!e.supplied());
}

#[test]
fn a_hold_that_ends_on_line_starts_nothing() {
    let mut ins = healthy_then_held();
    ins.extend(testing(20, 40));
    ins.push(up("a", b(OL).at("a", 41), 41));
    ins.push(hold("a", false, 41));
    ins.extend(steady("a", 42, 90));
    let (e, d) = run(Engine::new(hcfg()), ins);
    assert!(rules(&d).is_empty(), "{:?}", rules(&d));
    assert!(e.supplied());
}

#[test]
fn the_runtime_floor_applies_during_a_hold() {
    let mut ins = healthy_then_held();
    // Runtime 400 until 30, then 60 s: at the floor (host stop + hooks).
    ins.extend(outage("a", 20, 45, |s| {
        b(OB).lb().charge(5).runtime(if s < 30 { 400 } else { 60 })
    }));
    assert_eq!(
        first_critical(&hcfg(), &ins),
        Some(35),
        "30 + threshold_hold"
    );
    let (_, d) = run(Engine::new(hcfg()), ins);
    let x = only(&d, |x| matches!(x, Decision::SourceCritical { .. }));
    assert_eq!(
        x,
        Decision::SourceCritical {
            source: "a".into(),
            rule: Rule::Runtime,
            value: Some(60),
            limit: Some(60),
        }
    );
}

#[test]
fn the_floor_never_reaches_above_runtime_low() {
    let mut c = hcfg();
    c.hold_floor = Duration::from_secs(900);
    let mut ins = healthy_then_held();
    // 400 s is under the floor but above runtime_low (300): nothing.
    ins.extend(outage("a", 20, 45, |_| b(OB).charge(90).runtime(400)));
    assert_eq!(first_critical(&c, &ins), None);
    // At 300 the floor (capped at runtime_low) fires after threshold_hold.
    let mut ins = healthy_then_held();
    ins.extend(outage("a", 20, 45, |s| {
        b(OB).charge(90).runtime(if s < 30 { 400 } else { 300 })
    }));
    assert_eq!(first_critical(&c, &ins), Some(35));
}

#[test]
fn time_on_battery_applies_during_a_hold() {
    let mut c = hcfg();
    c.max_on_battery = Some(Duration::from_secs(30));
    let mut ins = healthy_then_held();
    ins.extend(testing(20, 60));
    let (_, d) = run(Engine::new(c), ins);
    assert_eq!(rules(&d), vec![Rule::MaxOnBattery], "{d:?}");
}

#[test]
fn comms_loss_applies_during_a_hold() {
    let mut ins = healthy_then_held();
    ins.push(up("a", b(OB).lb().charge(5).at("a", 20), 20));
    ins.push(up("a", b(OB).lb().charge(5).at("a", 26), 26));
    ins.extend([tick(40), tick(56)]);
    let (_, d) = run(Engine::new(hcfg()), ins);
    assert_eq!(rules(&d), vec![Rule::CommsLost], "{d:?}");
}

#[test]
fn a_hold_given_before_the_source_joins_applies_when_it_does() {
    let mut ins = vec![hold("a", true, 0), join("a", b(OL).at("a", 0), 0)];
    ins.extend(steady("a", 3, 18));
    ins.extend(testing(20, 60));
    let (_, d) = run(Engine::new(hcfg()), ins);
    assert!(rules(&d).is_empty(), "{:?}", rules(&d));
}

#[test]
fn a_hold_is_for_its_source_only() {
    let mut ins = vec![
        join("a", b(OL).at("a", 0), 0),
        join("b", b(OL).at("b", 0), 0),
        hold("a", true, 1),
    ];
    for s in (3..=18).step_by(3) {
        ins.push(up("a", b(OL).at("a", s), s));
        ins.push(up("b", b(OL).at("b", s), s));
    }
    for s in 20..=40 {
        ins.push(up("a", b(OB).lb().charge(5).at("a", s), s));
        ins.push(up("b", b(OB).lb().charge(5).at("b", s), s));
    }
    let (_, d) = run(Engine::new(hcfg()), ins);
    let crit: Vec<_> = d
        .iter()
        .filter_map(|x| match x {
            Decision::SourceCritical { source, .. } => Some(source.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(crit, ["b"]);
}

type Step = (u8, bool, bool, Option<i64>, Option<i64>);

fn arb_step() -> impl Strategy<Value = Step> {
    (
        0u8..6,
        any::<bool>(),
        any::<bool>(),
        prop::option::of(0i64..101),
        prop::option::of(0i64..900),
    )
}

fn inputs_of(steps: Vec<Step>) -> (Vec<(Input, u64)>, Vec<bool>) {
    let mut ins = vec![join("a", b(OL).at("a", 0), 0)];
    let mut held_at = vec![false];
    let mut held = false;
    for (i, (k, ob, lb, ch, rt)) in steps.into_iter().enumerate() {
        let at = 20 + u64::try_from(i).unwrap();
        let input = match k {
            0 => {
                held = !held;
                hold("a", held, at)
            }
            1 => tick(at),
            _ => {
                let mut x = b(if ob { OB } else { OL });
                if lb {
                    x = x.lb();
                }
                x.charge = ch.map(|c| (c, P::Measured));
                x.runtime = rt.map(|r| (r, P::Measured));
                up("a", x.at("a", at), at)
            }
        };
        ins.push(input);
        held_at.push(held);
    }
    (ins, held_at)
}

proptest! {
    /// A held source is critical only by time on battery, comms loss or
    /// a runtime at or below the floor; the engine stays deterministic.
    #[test]
    fn a_held_source_is_critical_only_by_the_rules_that_always_apply(
        steps in prop::collection::vec(arb_step(), 1..60),
        floor in 0u64..400,
        max_ob in prop::option::of(10u64..120),
    ) {
        let mut c = hcfg();
        c.hold_floor = Duration::from_secs(floor);
        c.max_on_battery = max_ob.map(Duration::from_secs);
        let limit = i64::try_from(floor.min(300)).unwrap();
        let (ins, held_at) = inputs_of(steps);
        let (e1, d1) = run(Engine::new(c.clone()), ins.clone());
        let (e2, d2) = run(Engine::new(c.clone()), ins.clone());
        prop_assert_eq!(&e1, &e2);
        prop_assert_eq!(&d1, &d2);
        let mut e = Engine::new(c);
        for ((i, at), h) in ins.into_iter().zip(held_at) {
            let (n, ds) = e.step(i, t(at));
            e = n;
            if !h {
                continue;
            }
            for d in ds {
                if let Decision::SourceCritical { rule, value, .. } = d {
                    match rule {
                        Rule::MaxOnBattery | Rule::CommsLost => {}
                        Rule::Runtime => prop_assert!(
                            value.is_some_and(|v| v <= limit),
                            "runtime {:?} above the floor {}", value, limit
                        ),
                        r => prop_assert!(false, "{:?} while held", r),
                    }
                }
            }
        }
    }

    /// Without a hold the same inputs decide exactly as before: `Hold`
    /// off on a source that was never held changes nothing.
    #[test]
    fn releasing_a_source_that_was_never_held_changes_nothing(
        steps in prop::collection::vec(arb_step(), 1..60),
    ) {
        let (ins, _) = inputs_of(steps);
        let plain: Vec<_> = ins.iter().filter(|(i, _)| !matches!(i, Input::Hold { .. })).cloned().collect();
        let released: Vec<_> = plain
            .iter()
            .flat_map(|(i, at)| [(i.clone(), *at), hold("a", false, *at)])
            .collect();
        let (_, d1) = run(Engine::new(hcfg()), plain);
        let (_, d2) = run(Engine::new(hcfg()), released);
        prop_assert_eq!(d1, d2);
    }
}
