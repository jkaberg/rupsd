//! Variables pipeline and status derivation, with a fake driver.
use rupsd_model::registry::Registry;
use rupsd_model::settings::DeviceEntry;
use rupsd_model::variables::{Layer, Pipeline};
use rupsd_types::{
    BootTime, CanonicalSnapshot, FieldPath, Flag, Power, Provenance, RawField, RawSnapshot,
    RawValue, Scalar,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;

fn map(v: Value) -> BTreeMap<String, Value> {
    serde_json::from_value(v).unwrap()
}

fn layer(vars: Value, status: Value) -> Layer {
    Layer {
        variables: map(vars),
        status: map(status),
        ..Layer::default()
    }
}

fn t(s: u64) -> BootTime {
    BootTime(Duration::from_secs(s))
}

fn field(v: RawValue, scaled: Option<f64>) -> RawField {
    RawField {
        value: v,
        scaled,
        out_of_range: false,
        read_at: t(5),
    }
}

fn raw(fields: &[(&str, RawValue, Option<f64>)]) -> RawSnapshot {
    RawSnapshot {
        fields: fields
            .iter()
            .map(|(p, v, s)| (FieldPath((*p).into()), field(v.clone(), *s)))
            .collect(),
    }
}

fn load(layers: &[Layer]) -> Pipeline {
    Pipeline::load(layers, Registry::builtin(), None).unwrap()
}

fn load_err(layers: &[Layer]) -> String {
    Pipeline::load(layers, Registry::builtin(), None)
        .unwrap_err()
        .to_string()
}

fn one(vars: Value) -> Pipeline {
    load(&[layer(vars, json!({}))])
}

fn eval(p: &Pipeline, r: &RawSnapshot) -> CanonicalSnapshot {
    p.evaluate(r, "fake", t(10))
}

fn get<'a>(s: &'a CanonicalSnapshot, name: &str) -> Option<&'a rupsd_types::Value> {
    s.values.get(name)
}

fn int(v: i64) -> RawValue {
    RawValue::Int(v)
}

#[test]
fn from_first_present_wins() {
    let p = one(json!({"battery.charge": {"from": ["fake:a", "fake:b"]}}));
    let s = eval(
        &p,
        &raw(&[("fake:b", int(50), None), ("fake:a", int(70), None)]),
    );
    let v = get(&s, "battery.charge").unwrap();
    assert_eq!(v.v, Scalar::Int(70));
    assert_eq!(v.provenance, Provenance::Measured);
    assert_eq!(v.source, "fake:a");
    assert_eq!(v.ts, t(5));
    let s = eval(&p, &raw(&[("fake:b", int(50), None)]));
    assert_eq!(get(&s, "battery.charge").unwrap().v, Scalar::Int(50));
    assert!(get(&eval(&p, &raw(&[])), "battery.charge").is_none());
}

#[test]
fn from_oid_like_path_and_unit() {
    let p = one(json!({"input.voltage": {"from": ["1.3.6.1.2.1.33.1.2.4.0"]}}));
    let s = eval(&p, &raw(&[("1.3.6.1.2.1.33.1.2.4.0", int(231), None)]));
    let v = get(&s, "input.voltage").unwrap();
    assert_eq!(v.v, Scalar::Float(231.0));
    assert_eq!(v.unit, Some(rupsd_types::Unit::V));
}

#[test]
fn from_entry_with_own_transform() {
    let p = one(
        json!({"input.voltage": {"from": [{"path": "fake:v", "transform": [{"scale": 0.1}]}],
        "transform": [{"round": 0}]}}),
    );
    let s = eval(&p, &raw(&[("fake:v", int(2314), None)]));
    assert_eq!(get(&s, "input.voltage").unwrap().v, Scalar::Float(231.0));
}

#[test]
fn invalid_raw_and_scaled_and_valid() {
    let p = one(json!({"battery.charge": {"from": ["fake:c"], "invalid": [255]}}));
    assert!(
        get(
            &eval(&p, &raw(&[("fake:c", int(255), None)])),
            "battery.charge"
        )
        .is_none()
    );
    assert!(
        get(
            &eval(&p, &raw(&[("fake:c", int(80), None)])),
            "battery.charge"
        )
        .is_some()
    );

    let p = one(json!({"battery.charge": {"from": ["fake:c"], "invalid": {"scaled": [65.534]}}}));
    assert!(
        get(
            &eval(&p, &raw(&[("fake:c", int(65534), Some(65.534))])),
            "battery.charge"
        )
        .is_none()
    );
    // raw 65534 is fine when only scaled is filtered and no scaled is present
    assert!(
        get(
            &eval(&p, &raw(&[("fake:c", int(65534), None)])),
            "battery.charge"
        )
        .is_some()
    );

    let p = one(json!({"battery.charge": {"from": ["fake:c"], "invalid": {"raw": [3]}}}));
    assert!(
        get(
            &eval(&p, &raw(&[("fake:c", int(3), Some(0.3))])),
            "battery.charge"
        )
        .is_none()
    );

    let p = one(json!({"battery.charge": {"from": ["fake:c"], "valid": {"min": 0, "max": 100}}}));
    assert!(
        get(
            &eval(&p, &raw(&[("fake:c", int(101), None)])),
            "battery.charge"
        )
        .is_none()
    );
    assert!(
        get(
            &eval(&p, &raw(&[("fake:c", int(-1), None)])),
            "battery.charge"
        )
        .is_none()
    );
    assert!(
        get(
            &eval(&p, &raw(&[("fake:c", int(100), None)])),
            "battery.charge"
        )
        .is_some()
    );
}

#[test]
fn transforms_start_from_scaled_when_present() {
    let p = one(json!({"input.voltage": {"from": ["fake:v"], "transform": [{"scale": 2}]}}));
    let s = eval(&p, &raw(&[("fake:v", int(1), Some(115.5))]));
    assert_eq!(get(&s, "input.voltage").unwrap().v, Scalar::Float(231.0));
}

fn one_step(step: Value, input: i64) -> Option<Scalar> {
    let p = one(json!({"input.voltage": {"from": ["fake:v"], "transform": [step]}}));
    get(
        &eval(&p, &raw(&[("fake:v", int(input), None)])),
        "input.voltage",
    )
    .map(|v| v.v.clone())
}

#[test]
fn each_transform() {
    assert_eq!(
        one_step(json!({"scale": 0.5}), 10),
        Some(Scalar::Float(5.0))
    );
    assert_eq!(
        one_step(json!({"offset": -3}), 10),
        Some(Scalar::Float(7.0))
    );
    assert_eq!(
        one_step(json!({"clamp": {"min": 0, "max": 8}}), 10),
        Some(Scalar::Float(8.0))
    );
    assert_eq!(
        one_step(json!({"clamp": {"min": 12}}), 10),
        Some(Scalar::Float(12.0))
    );
    assert_eq!(one_step(json!({"round": 1}), 10), Some(Scalar::Float(10.0)));
    // bits: shift, mask
    assert_eq!(
        one_step(json!({"bits": {"shift": 4, "mask": 15}}), 0xA5),
        Some(Scalar::Float(10.0))
    );
}

#[test]
fn round_digits() {
    let p = one(
        json!({"input.voltage": {"from": ["fake:v"], "transform": [{"scale": 0.01}, {"round": 1}]}}),
    );
    let s = eval(&p, &raw(&[("fake:v", int(23149), None)]));
    assert_eq!(get(&s, "input.voltage").unwrap().v, Scalar::Float(231.5));
}

#[test]
fn bits_bit_and_invert_make_booleans() {
    let p = load(&[layer(
        json!({}),
        json!({"on_line": {"from": ["fake:s"], "transform": [{"bits": {"bit": 1}}]},
               "on_battery": {"from": ["fake:s"], "transform": [{"bits": {"bit": 1}}, "invert"]}}),
    )]);
    let s = eval(&p, &raw(&[("fake:s", int(0b10), None)]));
    assert!(s.status.flags.contains(Flag::OnLine));
    assert!(!s.status.flags.contains(Flag::OnBattery));
    assert!(!s.status.unknown.contains(Flag::OnBattery));
}

#[test]
fn enum_hex_and_decimal_keys_and_default() {
    let step =
        json!({"enum": {"1": "enabled", "0x2": "disabled", "0X10": "muted", "default": "enabled"}});
    let p = one(json!({"ups.beeper.status": {"from": ["fake:b"], "transform": [step]}}));
    let get_b = |n: i64| {
        get(
            &eval(&p, &raw(&[("fake:b", int(n), None)])),
            "ups.beeper.status",
        )
        .map(|v| v.v.clone())
    };
    assert_eq!(get_b(1), Some(Scalar::Text("enabled".into())));
    assert_eq!(get_b(2), Some(Scalar::Text("disabled".into())));
    assert_eq!(get_b(16), Some(Scalar::Text("muted".into())));
    assert_eq!(get_b(9), Some(Scalar::Text("enabled".into())));
    let step = json!({"enum": {"1": "enabled"}});
    let p = one(json!({"ups.beeper.status": {"from": ["fake:b"], "transform": [step]}}));
    assert!(
        get(
            &eval(&p, &raw(&[("fake:b", int(9), None)])),
            "ups.beeper.status"
        )
        .is_none()
    );
    let bad = json!({"ups.beeper.status": {"from": ["fake:b"],
        "transform": [{"enum": {"abc": "x"}}]}});
    assert!(Pipeline::load(&[layer(bad, json!({}))], Registry::builtin(), None).is_err());
}

#[test]
fn value_overrides_measured_else_configured() {
    let p = one(
        json!({"ups.realpower.nominal": {"from": ["fake:n"], "value": 720},
                       "ups.power.nominal": {"value": 1000}}),
    );
    let s = eval(&p, &raw(&[("fake:n", int(500), None)]));
    let v = get(&s, "ups.realpower.nominal").unwrap();
    assert_eq!(
        (v.v.clone(), v.provenance),
        (Scalar::Int(720), Provenance::Overridden)
    );
    let v = get(&s, "ups.power.nominal").unwrap();
    assert_eq!(
        (v.v.clone(), v.provenance),
        (Scalar::Int(1000), Provenance::Configured)
    );
    // device path absent: configured
    let s = eval(&p, &raw(&[]));
    assert_eq!(
        get(&s, "ups.realpower.nominal").unwrap().provenance,
        Provenance::Configured
    );
}

#[test]
fn fallback_is_default_and_last() {
    let p = one(json!({"battery.charge": {"from": ["fake:c"], "fallback": 100}}));
    let s = eval(&p, &raw(&[]));
    let v = get(&s, "battery.charge").unwrap();
    assert_eq!(
        (v.v.clone(), v.provenance),
        (Scalar::Int(100), Provenance::Default)
    );
    let s = eval(&p, &raw(&[("fake:c", int(40), None)]));
    assert_eq!(get(&s, "battery.charge").unwrap().v, Scalar::Int(40));
}

#[test]
fn derive_product_of_measured_and_configured() {
    // PPC-like: realpower = load% x 720 W x 0.01
    let p = one(json!({
        "ups.load": {"from": ["fake:load"]},
        "ups.realpower.nominal": {"value": 720},
        "ups.realpower": {"derive": {"product": ["ups.load", "ups.realpower.nominal"], "scale": 0.01}}}));
    let s = eval(&p, &raw(&[("fake:load", int(40), None)]));
    let v = get(&s, "ups.realpower").unwrap();
    assert_eq!(v.v, Scalar::Float(288.0));
    assert_eq!(v.provenance, Provenance::Derived);
    assert_eq!(v.inputs.get("ups.load"), Some(&Provenance::Measured));
    assert_eq!(
        v.inputs.get("ups.realpower.nominal"),
        Some(&Provenance::Configured)
    );
    assert_eq!(v.unit, Some(rupsd_types::Unit::W));
    // missing input -> no value
    assert!(get(&eval(&p, &raw(&[])), "ups.realpower").is_none());
}

#[test]
fn derive_with_default_input_is_default() {
    let p = one(json!({
        "ups.load": {"from": ["fake:load"], "fallback": 50},
        "ups.realpower.nominal": {"value": 720},
        "ups.realpower": {"derive": {"product": ["ups.load", "ups.realpower.nominal"]}}}));
    let s = eval(&p, &raw(&[]));
    assert_eq!(
        get(&s, "ups.realpower").unwrap().provenance,
        Provenance::Default
    );
}

#[test]
fn derive_ts_is_oldest_input() {
    let p = one(json!({
        "ups.load": {"from": ["fake:load"]},
        "ups.realpower.nominal": {"value": 720},
        "ups.realpower": {"derive": {"product": ["ups.load", "ups.realpower.nominal"]}}}));
    let s = eval(&p, &raw(&[("fake:load", int(40), None)]));
    assert_eq!(get(&s, "ups.realpower").unwrap().ts, t(5));
}

#[test]
fn host_only_never_reads_raw() {
    let p = one(json!({"ups.delay.shutdown": {"host_only": true, "value": 20}}));
    let s = eval(&p, &raw(&[("fake:d", int(5), None)]));
    assert_eq!(
        get(&s, "ups.delay.shutdown").unwrap().provenance,
        Provenance::Configured
    );
    assert!(
        Pipeline::load(
            &[layer(
                json!({"ups.delay.shutdown": {"host_only": true, "from": ["fake:d"]}}),
                json!({})
            )],
            Registry::builtin(),
            None
        )
        .is_err()
    );
}

#[test]
fn unmapped_raw_fields_published() {
    let p = one(json!({"battery.charge": {"from": ["fake:charge"]}}));
    let s = eval(
        &p,
        &raw(&[
            ("fake:charge", int(50), None),
            ("fake:extra", int(7), None),
            ("1.3.6.1.2.1.33.1.2.4.0", RawValue::Text("x".into()), None),
        ]),
    );
    let v = get(&s, "raw.fake.fake:extra").unwrap();
    assert_eq!(
        (v.v.clone(), v.provenance),
        (Scalar::Int(7), Provenance::Measured)
    );
    assert!(get(&s, "raw.fake.1.3.6.1.2.1.33.1.2.4.0").is_some());
    assert!(get(&s, "raw.fake.fake:charge").is_none());
}

#[test]
fn unknown_variable_is_load_error_unless_raw() {
    let e = load_err(&[layer(json!({"made.up": {"value": 1}}), json!({}))]);
    assert!(e.contains("made.up"), "{e}");
    assert!(
        Pipeline::load(
            &[layer(
                json!({"raw.fake.x": {"from": ["fake:x"]}}),
                json!({})
            )],
            Registry::builtin(),
            None
        )
        .is_ok()
    );
}

#[test]
fn merge_stage_replaces_whole() {
    let a = layer(
        json!({"input.voltage": {"from": ["fake:a"], "transform": [{"scale": 2}]}}),
        json!({}),
    );
    let b = layer(
        json!({"input.voltage": {"transform": [{"offset": 1}]}}),
        json!({}),
    );
    let p = load(&[a, b]);
    let s = eval(&p, &raw(&[("fake:a", int(10), None)]));
    assert_eq!(get(&s, "input.voltage").unwrap().v, Scalar::Float(11.0));
}

#[test]
fn merge_null_clears_stage() {
    let a = layer(
        json!({"ups.realpower.nominal": {"from": ["fake:n"], "value": 720}}),
        json!({}),
    );
    let b = layer(json!({"ups.realpower.nominal": {"value": null}}), json!({}));
    let p = load(&[a, b]);
    let s = eval(&p, &raw(&[("fake:n", int(500), None)]));
    let v = get(&s, "ups.realpower.nominal").unwrap();
    assert_eq!(
        (v.v.clone(), v.provenance),
        (Scalar::Int(500), Provenance::Measured)
    );
}

#[test]
fn merge_transform_plus_appends() {
    let a = layer(
        json!({"input.voltage": {"from": ["fake:a"], "transform": [{"scale": 2}]}}),
        json!({}),
    );
    let b = layer(
        json!({"input.voltage": {"transform+": [{"offset": 1}]}}),
        json!({}),
    );
    let p = load(&[a, b]);
    let s = eval(&p, &raw(&[("fake:a", int(10), None)]));
    assert_eq!(get(&s, "input.voltage").unwrap().v, Scalar::Float(21.0));
}

#[test]
fn merge_remove() {
    let a = layer(json!({"battery.charge": {"from": ["fake:c"]}}), json!({}));
    let b = layer(json!({"battery.charge": {"remove": true}}), json!({}));
    let p = load(&[a, b]);
    assert!(
        get(
            &eval(&p, &raw(&[("fake:c", int(5), None)])),
            "battery.charge"
        )
        .is_none()
    );
    let c = layer(
        json!({"battery.charge": {"remove": true, "value": 3}}),
        json!({}),
    );
    let e = load_err(&[layer(json!({}), json!({})), c]);
    assert!(e.contains("remove"), "{e}");
}

#[test]
fn removing_a_dependency_is_error() {
    let a = layer(
        json!({"ups.load": {"from": ["fake:l"]},
               "ups.realpower.nominal": {"value": 720},
               "ups.realpower": {"derive": {"product": ["ups.load", "ups.realpower.nominal"]}}}),
        json!({}),
    );
    let b = layer(json!({"ups.load": {"remove": true}}), json!({}));
    let e = load_err(&[a, b]);
    assert!(e.contains("ups.load"), "{e}");
}

#[test]
fn derive_cycle_is_error() {
    let a = layer(
        json!({"ups.realpower": {"derive": {"product": ["ups.load", "ups.realpower.nominal"]}},
               "ups.load": {"derive": {"product": ["ups.realpower", "ups.realpower.nominal"]}},
               "ups.realpower.nominal": {"value": 1}}),
        json!({}),
    );
    let e = load_err(&[a]);
    assert!(e.contains("cycle"), "{e}");
}

#[test]
fn next_keys_are_errors_naming_next() {
    for v in [
        json!({"input.voltage": {"from": [{"path": "fake:a", "decode": "hex"}]}}),
        json!({"input.voltage": {"from": ["fake:a"], "transform": [{"byteswap": true}]}}),
        json!({"input.voltage": {"from": ["fake:a"], "transform": [{"pick_scale": {}}]}}),
        json!({"input.voltage": {"derive": {"ratio": ["a", "b"]}}}),
        json!({"input.voltage": {"derive": {"linear": {}}}}),
    ] {
        let e = load_err(&[layer(v, json!({}))]);
        assert!(e.contains("Next"), "{e}");
    }
}

fn flags_pipeline(means: Option<Value>) -> Pipeline {
    let mut status = json!({
        "on_line": {"from": ["fake:ol"]},
        "on_battery": {"from": ["fake:ob"]},
        "discharging": {"from": ["fake:dis"]},
        "low_battery": {"from": ["fake:lb"]},
        "charging": {"from": ["fake:chg"]},
        "overload": {"from": ["fake:ovl"]},
        "replace_battery": {"from": ["fake:rb"]},
        "buck": {"from": ["fake:buck"]},
        "shutdown_imminent": {"from": ["fake:fsd"]},
    });
    if let Some(m) = means {
        status["online_discharging_means"] = m;
    }
    load(&[layer(json!({}), status)])
}

fn b(p: &str, v: bool) -> (String, RawValue, Option<f64>) {
    (p.into(), RawValue::Bool(v), None)
}

fn rawb(items: &[(&str, bool)]) -> RawSnapshot {
    let v: Vec<_> = items.iter().map(|(p, x)| b(p, *x)).collect();
    let refs: Vec<(&str, RawValue, Option<f64>)> = v
        .iter()
        .map(|(p, r, s)| (p.as_str(), r.clone(), *s))
        .collect();
    raw(&refs)
}

#[test]
fn status_missing_input_is_unknown_not_false() {
    let p = flags_pipeline(None);
    let s = eval(&p, &rawb(&[("fake:ol", true)]));
    assert!(s.status.flags.contains(Flag::OnLine));
    assert!(s.status.unknown.contains(Flag::OnBattery));
    assert!(!s.status.flags.contains(Flag::OnBattery));
    assert!(s.status.unknown.contains(Flag::Bypass)); // no spec at all
    assert_eq!(s.status.power, Power::OnLine);
    let s = eval(&p, &rawb(&[]));
    assert_eq!(s.status.power, Power::Unknown);
    let s = eval(&p, &rawb(&[("fake:ob", true)]));
    assert_eq!(s.status.power, Power::OnBattery);
}

#[test]
fn online_discharging_default_marks_calibrating() {
    let p = flags_pipeline(None);
    let s = eval(
        &p,
        &rawb(&[("fake:ol", true), ("fake:dis", true), ("fake:ob", false)]),
    );
    assert_eq!(s.status.power, Power::OnLine);
    assert!(s.status.flags.contains(Flag::Calibrating));
    assert!(!s.status.unknown.contains(Flag::Calibrating));
}

#[test]
fn online_discharging_means_on_battery() {
    let p = flags_pipeline(Some(json!(["on_battery"])));
    let s = eval(&p, &rawb(&[("fake:ol", true), ("fake:dis", true)]));
    assert_eq!(s.status.power, Power::OnBattery);
    assert!(!s.status.flags.contains(Flag::Calibrating));
}

#[test]
fn online_discharging_empty_set_is_online() {
    let p = flags_pipeline(Some(json!([])));
    let s = eval(&p, &rawb(&[("fake:ol", true), ("fake:dis", true)]));
    assert_eq!(s.status.power, Power::OnLine);
    assert!(!s.status.flags.contains(Flag::Calibrating));
}

fn status_text(p: &Pipeline, items: &[(&str, bool)]) -> Option<String> {
    match &eval(p, &rawb(items)).values.get("ups.status")?.v {
        Scalar::Text(s) => Some(s.clone()),
        _ => None,
    }
}

#[test]
fn ups_status_text() {
    let p = flags_pipeline(None);
    assert_eq!(
        status_text(&p, &[("fake:ol", true), ("fake:chg", true)]).unwrap(),
        "OL CHRG"
    );
    assert_eq!(
        status_text(
            &p,
            &[("fake:ob", true), ("fake:dis", true), ("fake:lb", true)]
        )
        .unwrap(),
        "OB DISCHRG LB"
    );
    assert_eq!(
        status_text(
            &p,
            &[
                ("fake:ol", true),
                ("fake:ovl", true),
                ("fake:rb", true),
                ("fake:buck", true)
            ]
        )
        .unwrap(),
        "OL RB OVER TRIM"
    );
    assert_eq!(
        status_text(&p, &[("fake:ob", true), ("fake:fsd", true)]).unwrap(),
        "FSD OB"
    );
    assert_eq!(
        status_text(&p, &[("fake:ol", true), ("fake:dis", true)]).unwrap(),
        "OL DISCHRG CAL"
    );
}

#[test]
fn status_merge_across_layers() {
    let a = layer(json!({}), json!({"on_line": {"from": ["fake:ol"]}}));
    let b = layer(json!({}), json!({"on_line": {"from": ["fake:other"]}}));
    let p = load(&[a, b]);
    let s = eval(&p, &rawb(&[("fake:ol", true)]));
    assert!(s.status.unknown.contains(Flag::OnLine));
}

fn means_pipeline(layer_means: Option<Value>, user: Option<&[String]>) -> Pipeline {
    let mut status = json!({
        "on_line": {"from": ["fake:ol"]},
        "discharging": {"from": ["fake:dis"]},
    });
    if let Some(m) = layer_means {
        status["online_discharging_means"] = m;
    }
    Pipeline::load(&[layer(json!({}), status)], Registry::builtin(), user).unwrap()
}

#[test]
fn float_scaled_flags_are_booleans() {
    let p = load(&[layer(
        json!({}),
        json!({"on_line": {"from": ["fake:f"]}, "overload": {"from": ["fake:z"]}}),
    )]);
    let r = raw(&[("fake:f", int(1), Some(1.0)), ("fake:z", int(0), Some(0.0))]);
    let s = eval(&p, &r);
    assert!(s.status.flags.contains(Flag::OnLine));
    assert!(!s.status.flags.contains(Flag::Overload));
    assert!(!s.status.unknown.contains(Flag::Overload));
    let r = raw(&[("fake:f", int(1), Some(f64::NAN))]);
    assert!(eval(&p, &r).status.unknown.contains(Flag::OnLine));
}

#[test]
fn bool_variable_from_scaled_float() {
    let reg = Registry::builtin();
    let name = reg
        .iter()
        .find(|e| e.ty == rupsd_model::registry::ScalarType::Bool)
        .map(|e| e.name.to_string());
    let Some(name) = name else { return };
    let p = one(json!({ name.clone(): {"from": ["fake:f"]} }));
    let s = eval(&p, &raw(&[("fake:f", int(1), Some(1.0))]));
    assert_eq!(get(&s, &name).unwrap().v, Scalar::Bool(true));
}

#[test]
fn means_user_setting_overrides_layers() {
    let r = rawb(&[("fake:ol", true), ("fake:dis", true)]);
    let user = vec!["on_battery".to_string()];
    let p = means_pipeline(Some(json!(["calibrating"])), Some(&user));
    assert_eq!(eval(&p, &r).status.power, Power::OnBattery);
    let p = means_pipeline(Some(json!(["on_battery"])), Some(&[]));
    assert_eq!(eval(&p, &r).status.power, Power::OnLine);
    let p = means_pipeline(Some(json!(["on_battery"])), None);
    assert_eq!(eval(&p, &r).status.power, Power::OnBattery);
    let bad = vec!["charging".to_string()];
    assert!(Pipeline::load(&[], Registry::builtin(), Some(&bad)).is_err());
}

#[test]
fn means_test_in_progress() {
    let user = vec!["test_in_progress".to_string()];
    let p = means_pipeline(None, Some(&user));
    let s = eval(&p, &rawb(&[("fake:ol", true), ("fake:dis", true)]));
    assert_eq!(s.status.power, Power::OnLine);
    assert!(s.status.flags.contains(Flag::TestInProgress));
    assert!(!s.status.flags.contains(Flag::Calibrating));
    assert!(!s.status.unknown.contains(Flag::TestInProgress));
    let p = means_pipeline(Some(json!(["test_in_progress"])), None);
    let s = eval(&p, &rawb(&[("fake:ol", true), ("fake:dis", true)]));
    assert!(s.status.flags.contains(Flag::TestInProgress));
}

#[test]
fn on_line_false_with_unknown_on_battery_is_on_battery() {
    let p = means_pipeline(None, None);
    let s = eval(&p, &rawb(&[("fake:ol", false)]));
    assert_eq!(s.status.power, Power::OnBattery);
    let s = eval(&p, &rawb(&[]));
    assert_eq!(s.status.power, Power::Unknown);
}

#[test]
fn reason_and_evidence_on_a_variable_are_removed_keys() {
    for (k, v) in [("reason", json!("r")), ("evidence", json!(["e"]))] {
        let e = load_err(&[layer(
            json!({"input.voltage": {"from": ["fake:a"], k: v}}),
            json!({}),
        )]);
        assert!(e.contains(&format!("{k}: removed")), "{e}");
    }
}

#[test]
fn value_and_fallback_type_checked_at_load() {
    for v in [
        json!({"input.voltage": {"value": "high"}}),
        json!({"input.voltage": {"from": ["fake:a"], "fallback": "x"}}),
    ] {
        let e = load_err(&[layer(v, json!({}))]);
        assert!(e.contains("input.voltage"), "{e}");
    }
    let e = load_err(&[layer(json!({}), json!({"on_line": {"value": "yes"}}))]);
    assert!(e.contains("on_line"), "{e}");
    one(json!({"input.voltage": {"value": 230}}));
}

#[test]
fn out_of_range_field_is_absent() {
    let p = one(json!({"battery.charge": {"from": ["fake:a", "fake:b"], "fallback": 9}}));
    let mut r = raw(&[("fake:a", int(200), None)]);
    r.fields
        .get_mut(&FieldPath("fake:a".into()))
        .unwrap()
        .out_of_range = true;
    let s = eval(&p, &r);
    let v = get(&s, "battery.charge").unwrap();
    assert_eq!(
        (v.v.clone(), v.provenance),
        (Scalar::Int(9), Provenance::Default)
    );
}

#[test]
fn derive_chain_orders() {
    let p = one(json!({
        "ups.realpower": {"derive": {"product": ["ups.load", "ups.realpower.nominal"]}},
        "ups.load": {"from": ["fake:l"]},
        "ups.realpower.nominal": {"value": 100},
    }));
    let s = eval(&p, &raw(&[("fake:l", int(50), None)]));
    assert!(get(&s, "ups.realpower").is_some());
}

// Device identity from the driver's raw identity fields.

fn ident_layer(model_name: Option<&str>, garbage: Option<bool>) -> Layer {
    Layer {
        model_name: model_name.map(Into::into),
        serial_is_garbage: garbage,
        ..Layer::default()
    }
}

fn ident_raw(mfr: &str, product: &str, serial: &str) -> RawSnapshot {
    raw(&[
        ("identity.manufacturer", RawValue::Text(mfr.into()), None),
        ("identity.product", RawValue::Text(product.into()), None),
        ("identity.serial", RawValue::Text(serial.into()), None),
    ])
}

fn text_of(s: &CanonicalSnapshot, name: &str) -> Option<String> {
    match &get(s, name)?.v {
        Scalar::Text(t) => Some(t.clone()),
        _ => None,
    }
}

#[test]
fn identity_strings_become_mfr_model_serial() {
    let p = load(&[ident_layer(None, None)]);
    let s = eval(&p, &ident_raw("CPS", "PPC-1000", "ABC123"));
    assert_eq!(text_of(&s, "ups.mfr").as_deref(), Some("CPS"));
    assert_eq!(text_of(&s, "ups.model").as_deref(), Some("PPC-1000"));
    assert_eq!(text_of(&s, "ups.serial").as_deref(), Some("ABC123"));
}

#[test]
fn model_name_overrides_the_product_string() {
    let p = load(&[ident_layer(Some("PowerWalker VI 1200"), None)]);
    let s = eval(&p, &ident_raw("CPS", "Offline UPS", "S1"));
    assert_eq!(
        text_of(&s, "ups.model").as_deref(),
        Some("PowerWalker VI 1200")
    );
}

#[test]
fn a_later_layer_overrides_the_identity_settings() {
    let p = load(&[
        ident_layer(Some("Base"), Some(true)),
        ident_layer(Some("Child"), Some(false)),
    ]);
    let s = eval(&p, &ident_raw("CPS", "x", "S1"));
    assert_eq!(text_of(&s, "ups.model").as_deref(), Some("Child"));
    assert_eq!(text_of(&s, "ups.serial").as_deref(), Some("S1"));
}

#[test]
fn a_garbage_serial_is_left_out() {
    let p = load(&[ident_layer(None, Some(true))]);
    let s = eval(&p, &ident_raw("CPS", "x", "000000000"));
    assert!(get(&s, "ups.serial").is_none());
    assert!(get(&s, "ups.mfr").is_some());
}

#[test]
fn the_serial_is_trimmed_and_an_empty_one_is_left_out() {
    let p = load(&[ident_layer(None, None)]);
    let s = eval(&p, &ident_raw("CPS", "x", "  AB1  "));
    assert_eq!(text_of(&s, "ups.serial").as_deref(), Some("AB1"));
    let s = eval(&p, &ident_raw("CPS", "x", "   "));
    assert!(get(&s, "ups.serial").is_none());
}

#[test]
fn empty_strings_and_missing_fields_give_no_values() {
    let p = load(&[ident_layer(None, None)]);
    let s = eval(&p, &ident_raw("", " ", ""));
    for n in ["ups.mfr", "ups.model", "ups.serial"] {
        assert!(get(&s, n).is_none(), "{n}");
    }
    let s = eval(&p, &raw(&[]));
    assert!(get(&s, "ups.mfr").is_none());
}

#[test]
fn a_variable_mapped_from_a_report_wins_over_identity() {
    let p = load(&[Layer {
        variables: map(json!({"ups.model": {"from": ["Rpt.Model"]}})),
        model_name: Some("Display".into()),
        ..Layer::default()
    }]);
    let r = raw(&[
        ("Rpt.Model", RawValue::Text("FromReport".into()), None),
        ("identity.product", RawValue::Text("Prod".into()), None),
    ]);
    let s = eval(&p, &r);
    assert_eq!(text_of(&s, "ups.model").as_deref(), Some("FromReport"));
}

#[test]
fn identity_fields_do_not_leak_as_raw_values() {
    let p = load(&[ident_layer(None, None)]);
    let s = eval(&p, &ident_raw("CPS", "x", "S1"));
    assert!(s.values.keys().all(|k| !k.contains("identity")));
}

fn user_layer(settings: &[(&str, Value)]) -> Layer {
    let e = DeviceEntry {
        settings: settings
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect(),
        ..DeviceEntry::default()
    };
    Layer::from_device(&e)
}

#[test]
fn a_user_serial_is_garbage_hides_the_serial() {
    let p = load(&[
        ident_layer(None, Some(false)),
        user_layer(&[("identity.serial_is_garbage", json!(true))]),
    ]);
    let s = eval(&p, &ident_raw("CPS", "x", "S1"));
    assert!(get(&s, "ups.serial").is_none());
}

#[test]
fn a_user_model_name_wins_over_the_profile() {
    let p = load(&[
        ident_layer(Some("Profile"), None),
        user_layer(&[("identity.model_name", json!("Mine"))]),
    ]);
    let s = eval(&p, &ident_raw("CPS", "x", "S1"));
    assert_eq!(text_of(&s, "ups.model").as_deref(), Some("Mine"));
}

fn text(s: &str) -> RawValue {
    RawValue::Text(s.into())
}

fn val_of(s: &CanonicalSnapshot, name: &str) -> Option<Scalar> {
    get(s, name).map(|v| v.v.clone())
}

#[test]
fn enum_text_is_normalised_to_a_token() {
    let p = one(json!({
        "battery.type": {"from": ["fake:t"]},
        "ups.type": {"from": ["fake:u"]},
    }));
    let r = raw(&[
        ("fake:t", text("PbAc "), None),
        ("fake:u", text("Line-Interactive"), None),
    ]);
    let s = eval(&p, &r);
    assert_eq!(
        val_of(&s, "battery.type"),
        Some(Scalar::Text("lead_acid".into()))
    );
    assert_eq!(
        val_of(&s, "ups.type"),
        Some(Scalar::Text("line_interactive".into()))
    );
}

#[test]
fn enum_text_outside_the_list_is_dropped_and_nothing_else_is() {
    let p = load(&[layer(
        json!({
            "battery.type": {"from": ["fake:t"]},
            "battery.charge": {"from": ["fake:c"]},
        }),
        json!({"on_line": {"from": ["fake:ac"]}}),
    )]);
    let r = raw(&[
        ("fake:t", text("plutonium"), None),
        ("fake:c", int(80), None),
        ("fake:ac", RawValue::Bool(true), None),
    ]);
    let s = eval(&p, &r);
    assert!(get(&s, "battery.type").is_none());
    assert_eq!(val_of(&s, "battery.charge"), Some(Scalar::Int(80)));
    assert!(s.status.flags.contains(Flag::OnLine));
    assert!(!s.status.unknown.contains(Flag::OnLine));
    assert!(get(&s, "ups.status").is_some());
}

#[test]
fn floats_round_to_the_registry_decimals() {
    let p = one(json!({
        "input.voltage": {"from": ["fake:v"]},
        "ups.load": {"from": ["fake:l"]},
        "ups.realpower.nominal": {"value": 720},
        "ups.realpower": {"derive": {"product": ["ups.load", "ups.realpower.nominal"], "scale": 0.01}},
        "input.frequency": {"from": ["fake:f"]},
        "battery.charge": {"from": ["fake:c"]},
    }));
    let r = raw(&[
        ("fake:v", RawValue::Float(27.200000000000003), None),
        ("fake:l", int(21), None),
        ("fake:f", RawValue::Float(50.04999), None),
        ("fake:c", int(77), None),
    ]);
    let s = eval(&p, &r);
    assert_eq!(val_of(&s, "input.voltage"), Some(Scalar::Float(27.2)));
    // 21 * 720 * 0.01 = 151.20000000000002 before rounding.
    assert_eq!(val_of(&s, "ups.realpower"), Some(Scalar::Float(151.0)));
    assert_eq!(val_of(&s, "input.frequency"), Some(Scalar::Float(50.0)));
    assert_eq!(val_of(&s, "battery.charge"), Some(Scalar::Int(77)));
}

#[test]
fn a_profile_round_may_be_coarser_than_the_default() {
    let p = one(json!({"input.voltage": {"from": ["fake:v"], "transform": [{"round": 0}]}}));
    let s = eval(&p, &raw(&[("fake:v", RawValue::Float(230.4), None)]));
    assert_eq!(val_of(&s, "input.voltage"), Some(Scalar::Float(230.0)));
}

#[test]
fn enum_variables_reject_out_of_list_literals_at_load() {
    for spec in [
        json!({"from": ["fake:b"], "transform": [{"enum": {"1": "on"}}]}),
        json!({"value": "ups"}),
        json!({"from": ["fake:b"], "fallback": "nope"}),
    ] {
        let e = load_err(&[layer(json!({"ups.type": spec}), json!({}))]);
        assert!(e.contains("ups.type"), "{e}");
    }
}

#[test]
fn derives_read_unrounded_inputs_and_round_once_at_the_end() {
    // 0.46 V rounds to 0.5 at one decimal; 0.46 * 100 = 46, but 0.5 * 100 = 50.
    let p = one(json!({
        "input.voltage": {"from": ["fake:a"]},
        "output.voltage": {"from": ["fake:b"]},
        "ups.realpower": {"derive": {"product": ["input.voltage", "output.voltage"], "scale": 1.0}},
    }));
    let s = eval(
        &p,
        &raw(&[
            ("fake:a", RawValue::Float(1.44), None),
            ("fake:b", RawValue::Float(1.44), None),
        ]),
    );
    // Exact inputs: 2.0736 -> 2.0; pre-rounded inputs would give 1.4 * 1.4 = 1.96 -> 2.0,
    // so use a pair that differs: see below.
    assert_eq!(val_of(&s, "input.voltage"), Some(Scalar::Float(1.4)));
    let s = eval(
        &p,
        &raw(&[
            ("fake:a", RawValue::Float(14.44), None),
            ("fake:b", RawValue::Float(14.44), None),
        ]),
    );
    // 14.44^2 = 208.5136 -> 209; pre-rounded 14.4^2 = 207.36 -> 207.
    assert_eq!(val_of(&s, "ups.realpower"), Some(Scalar::Float(209.0)));
}

#[test]
fn rounding_a_huge_float_keeps_the_value() {
    let p = one(json!({"input.voltage": {"from": ["fake:v"]}}));
    let s = eval(&p, &raw(&[("fake:v", RawValue::Float(1.0e308), None)]));
    assert_eq!(val_of(&s, "input.voltage"), Some(Scalar::Float(1.0e308)));
}

// ---- refresh classes: threshold and status inputs are read every poll -----

fn paths(p: &Pipeline) -> Vec<String> {
    p.quick_paths().all().map(|f| f.0.clone()).collect()
}

#[test]
fn threshold_and_status_inputs_are_quick_by_default() {
    let p = load(&[layer(
        json!({"battery.charge": {"from": ["fake:c"]},
               "battery.runtime": {"from": ["fake:r1", "fake:r2"]},
               "battery.voltage.nominal": {"from": ["fake:vn"], "refresh": "once"},
               "ups.load": {"from": ["fake:load"]}}),
        json!({"on_line": {"from": ["fake:ac"]}}),
    )]);
    assert_eq!(
        paths(&p),
        ["fake:ac", "fake:c", "fake:r1", "fake:r2"],
        "charge, runtime and the flags; not the nominal voltage or the load"
    );
}

#[test]
fn a_variable_marked_fast_joins_the_quick_set() {
    let p = one(json!({"battery.charge": {"from": ["fake:c"]},
                       "ups.load": {"from": ["fake:load"], "refresh": "fast"}}));
    assert_eq!(paths(&p), ["fake:c", "fake:load"]);
}

#[test]
fn a_threshold_input_cannot_be_slow_or_once() {
    for class in ["slow", "once"] {
        let e = load_err(&[layer(
            json!({"battery.charge": {"from": ["fake:c"], "refresh": class}}),
            json!({}),
        )]);
        assert!(e.contains("battery.charge") && e.contains("refresh"), "{e}");
        let e = load_err(&[layer(
            json!({"battery.runtime": {"from": ["fake:r"], "refresh": class}}),
            json!({}),
        )]);
        assert!(e.contains("battery.runtime"), "{e}");
    }
}

#[test]
fn a_status_flag_cannot_be_slow() {
    let e = load_err(&[layer(
        json!({}),
        json!({"on_line": {"from": ["fake:ac"], "refresh": "slow"}}),
    )]);
    assert!(e.contains("on_line") && e.contains("refresh"), "{e}");
}

#[test]
fn an_input_of_a_derived_threshold_value_cannot_be_slow() {
    let ok = json!({"ups.load": {"from": ["fake:l"]},
        "ups.realpower.nominal": {"from": ["fake:n"]},
        "battery.runtime": {"derive": {"product": ["ups.load", "ups.realpower.nominal"]}}});
    let p = one(ok.clone());
    assert_eq!(paths(&p), ["fake:l", "fake:n"]);
    let mut bad = ok;
    bad["ups.load"]["refresh"] = json!("slow");
    let e = load_err(&[layer(bad, json!({}))]);
    assert!(
        e.contains("ups.load") && e.contains("battery.runtime"),
        "{e}"
    );
}

#[test]
fn only_the_flags_the_policy_reads_are_forced_quick() {
    let flags = json!({
        "on_line": {"from": ["fake:ac"]},
        "on_battery": {"from": ["fake:ob"]},
        "low_battery": {"from": ["fake:lb"]},
        "shutdown_imminent": {"from": ["fake:si"]},
        "discharging": {"from": ["fake:dis"]},
        "boost": {"from": ["fake:boost"]},
        "overload": {"from": ["fake:over"], "refresh": "fast"},
        "buck": {"from": ["fake:buck"], "refresh": "slow"}});
    let p = load(&[layer(json!({}), flags)]);
    assert_eq!(
        paths(&p),
        [
            "fake:ac",
            "fake:dis",
            "fake:lb",
            "fake:ob",
            "fake:over",
            "fake:si"
        ],
        "boost and buck are slow unless marked fast, overload was marked"
    );
}

#[test]
fn the_flags_the_policy_reads_cannot_be_slow() {
    for flag in [
        "on_line",
        "on_battery",
        "low_battery",
        "shutdown_imminent",
        "discharging",
    ] {
        let e = load_err(&[layer(
            json!({}),
            json!({flag: {"from": ["fake:x"], "refresh": "once"}}),
        )]);
        assert!(e.contains(flag) && e.contains("refresh"), "{e}");
    }
}

/// Kelvin to degrees Celsius with `offset`, ampere-seconds to Ah with
/// `scale`, each with a `valid` bound on the read: the unit comes from the
/// registry and the value is rounded to its decimals. A read outside the
/// bound is no value. None of them is read every poll.
#[test]
fn temperature_capacity_current_and_apparent_power_map_with_their_units() {
    use rupsd_types::Unit;
    let p = one(json!({
        "ups.temperature": {"from": ["fake:t"], "valid": {"min": 273.15, "max": 333.15},
                            "transform": [{"offset": -273.15}]},
        "battery.capacity": {"from": ["fake:c"], "valid": {"min": 3600, "max": 3600000},
                             "transform": [{"scale": 0.000_277_777_777_777_777_8}]},
        "output.current": {"from": ["fake:i"], "valid": {"min": 0, "max": 100}},
        "ups.power": {"from": ["fake:p"]}}));
    assert!(paths(&p).is_empty());
    let s = eval(
        &p,
        &raw(&[
            ("fake:t", int(298), Some(298.0)),
            ("fake:c", int(25200), Some(25200.0)),
            ("fake:i", int(17), Some(1.700_000_000_000_000_2)),
            ("fake:p", int(430), Some(430.0)),
        ]),
    );
    let got = |n: &str| {
        let v = get(&s, n).unwrap_or_else(|| panic!("{n}"));
        (v.v.clone(), v.unit)
    };
    assert_eq!(
        got("ups.temperature"),
        (Scalar::Float(24.9), Some(Unit::Celsius))
    );
    assert_eq!(
        got("battery.capacity"),
        (Scalar::Float(7.0), Some(Unit::Ah))
    );
    assert_eq!(got("output.current"), (Scalar::Float(1.7), Some(Unit::A)));
    assert_eq!(got("ups.power"), (Scalar::Float(430.0), Some(Unit::VA)));
    let s = eval(
        &p,
        &raw(&[
            ("fake:t", int(0), Some(0.0)),
            ("fake:c", int(100), Some(100.0)),
            ("fake:i", int(6553), Some(655.3)),
        ]),
    );
    for n in ["ups.temperature", "battery.capacity", "output.current"] {
        assert!(get(&s, n).is_none(), "{n}");
    }
}
