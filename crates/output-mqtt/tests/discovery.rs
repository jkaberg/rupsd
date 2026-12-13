//! Discovery goldens and planner integration. Set UPDATE_GOLDEN=1 to
//! rewrite the golden files.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use rupsd_output_mqtt::discovery::*;
use rupsd_output_mqtt::publisher::{Plan, PlanConfig, Publish};
use rupsd_output_mqtt::topics::Topics;
use rupsd_types::*;
use serde_json::Value as Json;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

const TS: &str = "2026-12-09T10:15:00Z";

fn t(ms: u64) -> BootTime {
    BootTime(Duration::from_millis(ms))
}

fn wall(b: BootTime) -> String {
    format!("wall-{}", b.0.as_secs())
}

fn cfg(prefix: Option<&str>) -> DiscoveryConfig {
    DiscoveryConfig {
        topics: Topics::new("rack1").unwrap(),
        entity_prefix: prefix.map(Into::into),
        heartbeat: Duration::from_secs(30),
    }
}

fn dc(c: &DiscoveryConfig, v: &DeviceView) -> Option<Publish> {
    device_config(c, v, &BTreeSet::new())
}

fn val(v: Scalar, unit: Option<Unit>) -> Value {
    Value {
        v,
        unit,
        provenance: Provenance::Measured,
        source: "x".into(),
        inputs: BTreeMap::new(),
        ts: t(1),
    }
}

fn view(name: &str, vals: Vec<(&str, Scalar, Option<Unit>)>, unknown: &[Flag]) -> DeviceView {
    let values: BTreeMap<Arc<str>, Value> = vals
        .into_iter()
        .map(|(n, s, u)| (Arc::from(n), val(s, u)))
        .collect();
    let mut un = StatusFlags::default();
    for f in unknown {
        un.insert(*f);
    }
    DeviceView {
        name: name.into(),
        key: DeviceKey("hid:1".into()),
        lifecycle: LifecycleState::Online,
        snapshot: Some(Arc::new(CanonicalSnapshot {
            values,
            status: Status {
                power: Power::OnLine,
                flags: StatusFlags::default(),
                unknown: un,
            },
            read_at: t(1),
        })),
        last_ok: Some(t(1)),
        profile: None,
    }
}

fn s(x: &str) -> Scalar {
    Scalar::Text(x.into())
}

/// Variables the PPC fixture's profile yields.
fn ppc() -> DeviceView {
    view(
        "server",
        vec![
            ("battery.charge", Scalar::Int(100), Some(Unit::Percent)),
            ("battery.runtime", Scalar::Int(1800), Some(Unit::Seconds)),
            ("input.voltage", Scalar::Float(230.0), Some(Unit::V)),
            ("output.voltage", Scalar::Float(230.0), Some(Unit::V)),
            ("ups.load", Scalar::Int(23), Some(Unit::Percent)),
            ("ups.mfr", s("CPS"), None),
            ("ups.model", s("PPC-1000"), None),
        ],
        &[Flag::Bypass, Flag::Boost, Flag::Buck],
    )
}

/// Variables the APC fixture's profile yields.
fn apc() -> DeviceView {
    view(
        "apc-1",
        vec![
            ("battery.charge", Scalar::Int(100), Some(Unit::Percent)),
            ("battery.runtime", Scalar::Int(2400), Some(Unit::Seconds)),
            ("battery.voltage", Scalar::Float(24.1), Some(Unit::V)),
            (
                "battery.voltage.nominal",
                Scalar::Float(24.0),
                Some(Unit::V),
            ),
            ("battery.type", s("lead_acid"), None),
            ("input.voltage", Scalar::Float(231.0), Some(Unit::V)),
            ("input.voltage.nominal", Scalar::Float(230.0), Some(Unit::V)),
            ("ups.load", Scalar::Int(31), Some(Unit::Percent)),
            ("ups.delay.shutdown", Scalar::Int(20), Some(Unit::Seconds)),
            ("ups.mfr", s("American Power Conversion"), None),
            ("ups.model", s("Back-UPS RS 1200S"), None),
            ("ups.serial", s("4B1234P56789"), None),
        ],
        &[],
    )
}

fn action(name: &str, ok: bool) -> ActionState {
    ActionState {
        name: name.into(),
        stage: Stage::PowerOff,
        enabled: true,
        check: CheckResult {
            ok,
            detail: String::new(),
            checked_at: Rfc3339(TS.into()),
        },
    }
}

fn policy() -> PolicyState {
    PolicyState {
        sources: vec![],
        min_supplies: 1,
        countdown: None,
        commit: None,
        actions: vec![action("poweroff", true), action("wake-alarm", true)],
        health: BTreeMap::new(),
        hooks: Vec::new(),
        armed: false,
    }
}

fn body(p: &Publish) -> Json {
    serde_json::from_str(&p.payload).unwrap()
}

fn golden(file: &str, p: &Publish) {
    let path = format!("{}/tests/golden/{file}", env!("CARGO_MANIFEST_DIR"));
    let got = serde_json::to_string_pretty(&body(p)).unwrap() + "\n";
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, &got).unwrap();
    }
    let want = std::fs::read_to_string(&path).unwrap_or_else(|_| panic!("missing {path}"));
    assert_eq!(got, want, "golden {file}");
}

fn cmps(p: &Publish) -> serde_json::Map<String, Json> {
    body(p)["cmps"].as_object().unwrap().clone()
}

#[test]
fn golden_node_device() {
    let p = node_config(&cfg(None), &policy());
    assert_eq!(p.topic, "homeassistant/device/rupsd_rack1/config");
    golden("node.json", &p);
}

#[test]
fn golden_node_device_with_a_staged_hook_entry() {
    let mut pol = policy();
    let mut hook = action("hook:stop-vms", true);
    hook.stage = Stage::PreShutdown;
    pol.actions.push(hook);
    let p = node_config(&cfg(None), &pol);
    let c = cmps(&p);
    let e = &c["action_hook_stop_vms_check"];
    assert_eq!(e["name"], "Hook stop-vms check");
    assert_eq!(e["unique_id"], "rupsd_rack1_action_hook_stop_vms_check");
    assert!(
        e["value_template"]
            .as_str()
            .unwrap()
            .contains("'eq', 'hook:stop-vms'"),
        "{e}"
    );
    // The hook never takes an action's key.
    assert_eq!(c["action_poweroff_check"]["name"], "Poweroff check");
    golden("node_hook.json", &p);
}

#[test]
fn the_shutdown_state_sensor_carries_the_hooks_as_attributes() {
    let c = cmps(&node_config(&cfg(None), &policy()));
    let e = &c["policy"];
    assert_eq!(e["json_attributes_topic"], "rupsd/rack1/policy");
    // No Jinja engine here: pin the template. Only the hook list.
    assert_eq!(
        e["json_attributes_template"],
        "{{ {'hooks': value_json.hooks | default([]), 'hooks_truncated': value_json.hooks_truncated | default(false)} | tojson }}"
    );
}

#[test]
fn node_device_has_a_config_invalid_problem_sensor() {
    let c = cmps(&node_config(&cfg(None), &policy()));
    let e = &c["config_invalid"];
    assert_eq!(e["device_class"], "problem");
    assert_eq!(e["entity_category"], "diagnostic");
    assert_eq!(e["state_topic"], "rupsd/rack1/policy");
    // No Jinja engine here: pin the template. A missing `health.config`
    // defaults to `ok` (OFF); anything but `ok` is ON.
    assert_eq!(
        e["value_template"],
        "{% set ns = namespace(bad=false) %}{% for k, h in (value_json.health | default({})).items() %}{% if (k == 'config' or k.startswith('device.')) and h.get('state', 'ok') != 'ok' %}{% set ns.bad = true %}{% endif %}{% endfor %}{{ 'ON' if ns.bad else 'OFF' }}"
    );
}

#[test]
fn dev_and_o_are_mandatory() {
    let b = body(&dc(&cfg(None), &ppc()).unwrap());
    assert_eq!(b["dev"]["identifiers"][0], "rupsd_rack1_server");
    assert_eq!(b["dev"]["manufacturer"], "CPS");
    assert_eq!(b["dev"]["model"], "PPC-1000");
    assert!(b["o"]["name"].is_string());
}

#[test]
fn unique_ids_and_entity_ids() {
    let c = cmps(&dc(&cfg(None), &ppc()).unwrap());
    let ch = &c["battery_charge"];
    assert_eq!(ch["unique_id"], "rupsd_rack1_server_battery_charge");
    assert_eq!(
        ch["default_entity_id"],
        "sensor.rupsd_rack1_server_battery_charge"
    );
    let c = cmps(&dc(&cfg(Some("ups")), &apc()).unwrap());
    assert_eq!(
        c["battery_voltage_nominal"]["unique_id"],
        "rupsd_rack1_apc-1_battery_voltage_nominal"
    );
    assert_eq!(
        c["battery_voltage_nominal"]["default_entity_id"],
        "sensor.ups_apc_1_nominal_battery_voltage"
    );
    assert_eq!(
        c["status_low_battery"]["default_entity_id"],
        "binary_sensor.ups_apc_1_low_battery"
    );
}

#[test]
fn only_variables_the_device_has_get_entities() {
    let c = cmps(&dc(&cfg(None), &ppc()).unwrap());
    assert!(c.contains_key("battery_charge"));
    assert!(!c.contains_key("battery_voltage"));
    assert!(!c.contains_key("ups_serial"));
    assert!(c.contains_key("ups_status"));
    assert!(c.contains_key("status_low_battery"));
    assert!(
        !c.contains_key("status_bypass"),
        "unknown flags are skipped"
    );
}

#[test]
fn sensor_metadata_comes_from_the_ha_table() {
    let c = cmps(&dc(&cfg(None), &apc()).unwrap());
    assert_eq!(c["battery_charge"]["device_class"], "battery");
    assert_eq!(c["battery_charge"]["unit_of_measurement"], "%");
    assert_eq!(c["battery_charge"]["state_class"], "measurement");
    assert_eq!(c["input_voltage"]["device_class"], "voltage");
    assert_eq!(c["battery_runtime"]["device_class"], "duration");
    assert_eq!(c["ups_status"]["device_class"], "enum");
}

#[test]
fn availability_per_entity_kind() {
    let d = dc(&cfg(None), &ppc()).unwrap();
    let c = cmps(&d);
    let both = serde_json::json!([
        {"topic": "rupsd/rack1/availability"},
        {"topic": "rupsd/rack1/server/availability"}
    ]);
    for k in ["battery_charge", "ups_status", "status_low_battery"] {
        assert_eq!(c[k]["availability"], both, "{k}");
        assert_eq!(c[k]["availability_mode"], "all", "{k}");
    }
    let node_only = serde_json::json!([{"topic": "rupsd/rack1/availability"}]);
    for k in ["comms_lost", "needs_intervention"] {
        assert_eq!(c[k]["availability"], node_only, "{k}");
    }
    let n = cmps(&node_config(&cfg(None), &policy()));
    for (k, e) in &n {
        assert_eq!(e["availability"], node_only, "{k}");
    }
    assert!(n.contains_key("policy"));
    assert!(n.contains_key("action_poweroff_check"));
    assert!(n.contains_key("action_wake_alarm_check"));
}

#[test]
fn expire_after_is_three_heartbeats_on_sensors_and_binary_sensors() {
    let c = cmps(&dc(&cfg(None), &ppc()).unwrap());
    assert_eq!(c["battery_charge"]["expire_after"], 90);
    assert_eq!(c["ups_status"]["expire_after"], 90);
    assert!(c["comms_lost"].get("expire_after").is_none());
    for k in ["status_low_battery", "status_on_battery"] {
        if let Some(e) = c.get(k) {
            assert_eq!(e["p"], "binary_sensor", "{k}");
            assert_eq!(e["expire_after"], 90, "{k}");
        }
    }
    let n = cmps(&node_config(&cfg(None), &policy()));
    assert!(n["policy"].get("expire_after").is_none());
}

#[test]
fn nothing_is_retained() {
    assert!(!dc(&cfg(None), &ppc()).unwrap().retained);
    assert!(!node_config(&cfg(None), &policy()).retained);
    assert!(!removal(&cfg(None), "server").unwrap().retained);
}

#[test]
fn no_snapshot_no_config() {
    let mut v = ppc();
    v.snapshot = None;
    assert!(dc(&cfg(None), &v).is_none());
}

#[test]
fn removal_is_an_empty_config() {
    let p = removal(&cfg(None), "server").unwrap();
    assert_eq!(p.topic, "homeassistant/device/rupsd_rack1_server/config");
    assert_eq!(p.payload, "");
    assert!(removal(&cfg(None), "Bad Name").is_err());
}

#[test]
fn birth_detection_and_delay() {
    assert!(is_birth("homeassistant/status", b"online"));
    assert!(!is_birth("homeassistant/status", b"offline"));
    assert!(!is_birth("other", b"online"));
    for sample in [0, 1, u64::MAX, 123_456_789] {
        assert!(birth_delay(sample) <= BIRTH_MAX_DELAY);
    }
    assert_eq!(birth_delay(0), Duration::ZERO);
}

// Planner integration.

fn plan() -> Plan {
    let mut p = Plan::new(PlanConfig {
        topics: Topics::new("rack1").unwrap(),
        debounce: Duration::from_millis(500),
        heartbeat: Duration::from_secs(30),
        cleanup_window: Duration::from_secs(2),
    });
    p.enable_discovery(cfg(None));
    p
}

fn disc(v: &[Publish]) -> Vec<&Publish> {
    v.iter()
        .filter(|p| p.topic.starts_with("homeassistant/"))
        .collect()
}

#[test]
fn node_device_goes_out_before_any_ups_that_references_it() {
    let mut p = plan();
    let out = p.on_connect(t(0), TS, &wall);
    assert!(disc(&out).is_empty(), "no device known yet");
    let out = p.input(t(0), OutputInput::View(ppc()), TS, &wall);
    assert!(disc(&out).is_empty(), "held until the node device is out");
    let out = p.tick(t(5_000), TS, &wall);
    assert!(disc(&out).is_empty(), "past the hold, the node gate stays");
    let out = p.input(t(5_000), OutputInput::Policy(policy()), TS, &wall);
    let topics: Vec<_> = disc(&out).iter().map(|p| p.topic.as_str()).collect();
    assert_eq!(
        topics,
        [
            "homeassistant/device/rupsd_rack1/config",
            "homeassistant/device/rupsd_rack1_server/config"
        ]
    );
    assert!(disc(&out).iter().all(|d| !d.retained));
}

#[test]
fn unchanged_input_does_not_republish_discovery() {
    let mut p = plan();
    p.on_connect(t(0), TS, &wall);
    p.input(t(0), OutputInput::Policy(policy()), TS, &wall);
    p.input(t(0), OutputInput::View(ppc()), TS, &wall);
    let out = p.input(t(1000), OutputInput::View(ppc()), TS, &wall);
    assert!(disc(&out).is_empty());
}

#[test]
fn birth_republishes_after_the_delay() {
    let mut p = plan();
    p.on_connect(t(0), TS, &wall);
    p.input(t(0), OutputInput::View(ppc()), TS, &wall);
    p.input(t(0), OutputInput::Policy(policy()), TS, &wall);
    p.tick(t(3_000), TS, &wall);
    p.on_ha_birth(t(10_000), Duration::from_secs(3));
    assert!(disc(&p.tick(t(12_999), TS, &wall)).is_empty());
    assert_eq!(p.next_wake(), Some(t(13_000)));
    let out = p.tick(t(13_000), TS, &wall);
    let topics: Vec<_> = disc(&out).iter().map(|p| p.topic.as_str()).collect();
    assert_eq!(
        topics,
        [
            "homeassistant/device/rupsd_rack1/config",
            "homeassistant/device/rupsd_rack1_server/config"
        ]
    );
    assert!(disc(&p.tick(t(14_000), TS, &wall)).is_empty(), "only once");
}

#[test]
fn new_variable_republishes_that_device() {
    let mut p = plan();
    p.on_connect(t(0), TS, &wall);
    p.input(t(0), OutputInput::Policy(policy()), TS, &wall);
    p.input(t(0), OutputInput::View(ppc()), TS, &wall);
    p.tick(t(3_000), TS, &wall);
    let mut v = ppc();
    let mut snap = (**v.snapshot.as_ref().unwrap()).clone();
    snap.values.insert("ups.serial".into(), val(s("X1"), None));
    v.snapshot = Some(Arc::new(snap));
    let out = p.input(t(4_000), OutputInput::View(v), TS, &wall);
    assert_eq!(disc(&out).len(), 1);
}

fn removed_names(out: &[Publish]) -> Vec<(&str, &str, bool)> {
    out.iter()
        .map(|p| (p.topic.as_str(), p.payload.as_str(), p.retained))
        .collect()
}

#[test]
fn removed_device_publishes_an_empty_config_and_clears_retained() {
    let mut p = plan();
    p.on_connect(t(0), TS, &wall);
    p.input(t(0), OutputInput::Policy(policy()), TS, &wall);
    p.input(t(0), OutputInput::View(ppc()), TS, &wall);
    let out = p.remove_device("server");
    assert_eq!(
        removed_names(&out),
        [
            ("homeassistant/device/rupsd_rack1_server/config", "", false),
            ("rupsd/rack1/server/availability", "", true),
            ("rupsd/rack1/server/state", "", true),
            ("rupsd/rack1/server/meta", "", true),
        ]
    );
    p.on_ha_birth(t(1000), Duration::ZERO);
    assert!(
        !disc(&p.tick(t(1000), TS, &wall))
            .iter()
            .any(|d| d.topic.contains("_server")),
        "gone for good"
    );
}

#[test]
fn removals_are_queued_while_disconnected() {
    let mut p = plan();
    assert!(p.remove_device("old").is_empty());
    let out = p.on_connect(t(0), TS, &wall);
    assert!(
        out.iter()
            .any(|m| m.topic == "homeassistant/device/rupsd_rack1_old/config"
                && m.payload.is_empty())
    );
    let out = p.on_connect(t(1), TS, &wall);
    assert!(!out.iter().any(|m| m.topic.contains("_old/")), "sent once");
}

#[test]
fn retained_cleanup_names_feed_removals() {
    let mut p = plan();
    p.on_connect(t(0), TS, &wall);
    let out = p.remove_devices(["ghost1", "ghost2", "Bad Name"]);
    let t: Vec<_> = out.iter().map(|m| m.topic.as_str()).collect();
    assert!(t.contains(&"rupsd/rack1/ghost1/state"));
    assert!(t.contains(&"homeassistant/device/rupsd_rack1_ghost2/config"));
    assert!(!t.iter().any(|x| x.contains("Bad")));
}

#[test]
fn entity_set_is_sticky_within_a_profile() {
    let mut p = plan();
    p.on_connect(t(0), TS, &wall);
    p.input(t(0), OutputInput::Policy(policy()), TS, &wall);
    p.input(t(0), OutputInput::View(ppc()), TS, &wall);
    p.tick(t(3_000), TS, &wall);
    let mut v = ppc();
    let mut snap = (**v.snapshot.as_ref().unwrap()).clone();
    snap.values.remove("ups.load");
    v.snapshot = Some(Arc::new(snap));
    let out = p.input(t(4_000), OutputInput::View(v), TS, &wall);
    assert!(disc(&out).is_empty(), "a missing value changes nothing");
    p.on_ha_birth(t(5_000), Duration::ZERO);
    let out = p.tick(t(5_000), TS, &wall);
    let d = disc(&out)
        .into_iter()
        .find(|m| m.topic.ends_with("server/config"))
        .unwrap();
    assert!(cmps(d).contains_key("ups_load"));
}

#[test]
fn profile_change_resets_the_entity_set() {
    let mut p = plan();
    p.on_connect(t(0), TS, &wall);
    p.input(t(0), OutputInput::Policy(policy()), TS, &wall);
    p.input(t(0), OutputInput::View(ppc()), TS, &wall);
    p.tick(t(3_000), TS, &wall);
    let mut v = ppc();
    v.profile = Some(ProfileId("other".into()));
    let mut snap = (**v.snapshot.as_ref().unwrap()).clone();
    snap.values.remove("ups.load");
    v.snapshot = Some(Arc::new(snap));
    let out = p.input(t(4_000), OutputInput::View(v), TS, &wall);
    let d = disc(&out);
    assert_eq!(d.len(), 1);
    assert!(!cmps(d[0]).contains_key("ups_load"));
}

#[test]
fn known_names_keep_entities_the_view_lacks() {
    let known: BTreeSet<String> = ["ups.load".to_owned()].into();
    let mut v = ppc();
    let mut snap = (**v.snapshot.as_ref().unwrap()).clone();
    snap.values.remove("ups.load");
    v.snapshot = Some(Arc::new(snap));
    let c = cmps(&device_config(&cfg(None), &v, &known).unwrap());
    assert_eq!(c["ups_load"]["unit_of_measurement"], "%");
}

#[test]
fn templates_use_get() {
    let c = cmps(&dc(&cfg(None), &ppc()).unwrap());
    assert_eq!(
        c["battery_charge"]["value_template"],
        "{{ value_json.get('battery.charge') }}"
    );
    assert_eq!(
        c["status_low_battery"]["value_template"],
        "{{ 'ON' if value_json.get('status', {}).get('low_battery') else 'OFF' }}"
    );
}

#[test]
fn unknown_power_maps_to_none_and_is_not_an_option() {
    let c = cmps(&dc(&cfg(None), &ppc()).unwrap());
    let st = &c["ups_status"];
    assert_eq!(st["device_class"], "enum");
    assert_eq!(st["options"], serde_json::json!(["Mains", "Battery"]));
    assert_eq!(
        st["value_template"],
        "{% set p = value_json.get('status', {}).get('power') %}{{ {'on_line': 'Mains', 'on_battery': 'Battery'}.get(p) }}"
    );
}

#[test]
fn shutdown_state_shows_readable_labels() {
    let n = cmps(&node_config(&cfg(None), &policy()));
    let st = &n["policy"];
    assert_eq!(
        st["options"],
        serde_json::json!(["Idle", "Countdown", "Committed"])
    );
    assert_eq!(
        st["value_template"],
        "{% set s = 'committed' if value_json.commit else ('countdown' if value_json.countdown else 'idle') %}{{ {'idle': 'Idle', 'countdown': 'Countdown', 'committed': 'Committed'}.get(s) }}"
    );
}

#[test]
fn enum_variables_are_enum_sensors_with_labels() {
    let c = cmps(&dc(&cfg(None), &everything()).unwrap());
    let r = rupsd_model::registry::Registry::builtin();
    for e in r
        .iter()
        .filter(|e| e.kind == rupsd_model::registry::Kind::Enum)
    {
        let key = e.name.replace('.', "_");
        let labels: Vec<String> = e
            .tokens
            .iter()
            .map(|t| {
                let t = t.replace('_', " ");
                t[..1].to_uppercase() + &t[1..]
            })
            .collect();
        let m = &c[key.as_str()];
        assert_eq!(m["device_class"], "enum", "{key}");
        assert_eq!(m["options"], serde_json::json!(labels), "{key}");
        let pairs: Vec<String> = e
            .tokens
            .iter()
            .zip(&labels)
            .map(|(t, l)| format!("'{t}': '{l}'"))
            .collect();
        assert_eq!(
            m["value_template"],
            format!(
                "{{{{ {{{}}}.get(value_json.get('{}')) }}}}",
                pairs.join(", "),
                e.name
            ),
            "{key}"
        );
        assert!(m.get("unit_of_measurement").is_none());
    }
    let t = &c["ups_test_result"];
    assert!(
        t["options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o == "Not run")
    );
    assert!(
        t["options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o == "In progress")
    );
    assert!(
        c["battery_type"]["options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o == "Lead acid")
    );
    // Text variables stay plain sensors.
    assert!(c["ups_firmware"].get("options").is_none());
}

/// Apparent power, temperatures, currents and capacity: device class and
/// unit as Home Assistant knows them; Ah has no class, a plain sensor.
#[test]
fn power_temperature_current_and_capacity_sensors() {
    let v = view(
        "server",
        vec![
            ("ups.power", Scalar::Float(430.0), Some(Unit::VA)),
            ("ups.temperature", Scalar::Float(24.9), Some(Unit::Celsius)),
            (
                "battery.temperature",
                Scalar::Float(21.0),
                Some(Unit::Celsius),
            ),
            ("input.current", Scalar::Float(0.1), Some(Unit::A)),
            ("output.current", Scalar::Float(1.7), Some(Unit::A)),
            ("battery.capacity", Scalar::Float(7.0), Some(Unit::Ah)),
        ],
        &[],
    );
    let c = cmps(&dc(&cfg(None), &v).unwrap());
    for (key, class, unit, label) in [
        ("ups_power", Some("apparent_power"), "VA", "Apparent power"),
        (
            "ups_temperature",
            Some("temperature"),
            "°C",
            "UPS temperature",
        ),
        (
            "battery_temperature",
            Some("temperature"),
            "°C",
            "Battery temperature",
        ),
        ("input_current", Some("current"), "A", "Input current"),
        ("output_current", Some("current"), "A", "Output current"),
        ("battery_capacity", None, "Ah", "Battery capacity"),
    ] {
        let m = &c[key];
        assert_eq!(m["unit_of_measurement"], unit, "{key}");
        assert_eq!(m["device_class"].as_str(), class, "{key}");
        assert_eq!(label_of(&c, key), label, "{key}");
    }
    for key in ["ups_power", "ups_temperature", "input_current"] {
        assert_eq!(c[key]["state_class"], "measurement", "{key}");
        assert!(c[key].get("entity_category").is_none(), "{key}");
    }
    assert_eq!(c["battery_capacity"]["entity_category"], "diagnostic");
    assert_eq!(c["ups_temperature"]["suggested_display_precision"], 1);
    assert_eq!(c["output_current"]["suggested_display_precision"], 2);
    assert_eq!(c["ups_power"]["suggested_display_precision"], 0);
}

#[test]
fn float_sensors_suggest_the_registry_precision() {
    let c = cmps(&dc(&cfg(None), &everything()).unwrap());
    let r = rupsd_model::registry::Registry::builtin();
    let mut floats = 0;
    for e in r.iter() {
        let key = e.name.replace('.', "_");
        let Some(m) = c.get(&key) else { continue };
        match e.decimals {
            Some(d) => {
                floats += 1;
                assert_eq!(m["suggested_display_precision"], d, "{key}");
            }
            // An Int with a unit shows no decimals.
            None if e.ty == rupsd_model::registry::ScalarType::Int && e.unit.is_some() => {
                assert_eq!(m["suggested_display_precision"], 0, "{key}")
            }
            None => assert!(m.get("suggested_display_precision").is_none(), "{key}"),
        }
    }
    assert!(floats >= 10);
    assert_eq!(c["input_voltage"]["suggested_display_precision"], 1);
    assert_eq!(c["ups_realpower"]["suggested_display_precision"], 0);
}

fn dev_name(v: &DeviceView) -> String {
    body(&dc(&cfg(None), v).unwrap())["dev"]["name"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn device_name_is_the_model_and_the_name_when_not_the_default() {
    assert_eq!(dev_name(&named(ppc(), "ups")), "PPC-1000");
    assert_eq!(dev_name(&ppc()), "PPC-1000 (server)");
    let no_model = view("rack2", vec![("battery.charge", Scalar::Int(1), None)], &[]);
    assert_eq!(dev_name(&no_model), "rack2");
    let no_model = view("ups", vec![("battery.charge", Scalar::Int(1), None)], &[]);
    assert_eq!(dev_name(&no_model), "ups");
    // Ids and topics follow the configured name, not the display name.
    let c = cmps(&dc(&cfg(None), &ppc()).unwrap());
    assert_eq!(
        c["battery_charge"]["unique_id"],
        "rupsd_rack1_server_battery_charge"
    );
}

#[test]
fn prefix_replaces_the_whole_stem() {
    let c = cmps(&dc(&cfg(Some("ups")), &named(ppc(), "ups")).unwrap());
    assert_eq!(
        c["battery_charge"]["default_entity_id"],
        "sensor.ups_battery_charge"
    );
    assert_eq!(
        c["battery_charge"]["unique_id"],
        "rupsd_rack1_ups_battery_charge"
    );
    let n = cmps(&node_config(&cfg(Some("ups")), &policy()));
    assert_eq!(
        n["policy"]["default_entity_id"],
        "sensor.ups_shutdown_state"
    );
}

#[test]
fn prefix_uses_the_nut_integration_suffixes() {
    let c = cmps(
        &dc(
            &cfg(Some("ups")),
            &fixture_view("powerwalker/06da-ffff-vi-1200-shl", "ups"),
        )
        .unwrap(),
    );
    let id = |k: &str| c[k]["default_entity_id"].as_str().unwrap().to_owned();
    assert_eq!(id("ups_load"), "sensor.ups_load");
    assert_eq!(id("ups_power_nominal"), "sensor.ups_nominal_power");
    assert_eq!(id("ups_realpower_nominal"), "sensor.ups_nominal_real_power");
    assert_eq!(id("ups_test_result"), "sensor.ups_self_test_result");
    assert_eq!(id("battery_runtime"), "sensor.ups_battery_runtime");
    // No NUT counterpart: the slug of the label.
    assert_eq!(id("ups_status"), "sensor.ups_power_source");
}

fn named(mut v: DeviceView, name: &str) -> DeviceView {
    v.name = name.into();
    v
}

#[test]
fn prefix_keeps_two_devices_apart() {
    let id = |v: &DeviceView| {
        let c = cmps(&dc(&cfg(Some("ups")), v).unwrap());
        c["battery_charge"]["default_entity_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(id(&named(ppc(), "ups")), "sensor.ups_battery_charge");
    assert_eq!(id(&ppc()), "sensor.ups_server_battery_charge");
    assert_eq!(id(&apc()), "sensor.ups_apc_1_battery_charge");
}

#[test]
fn no_prefix_keeps_the_rupsd_names() {
    let c = cmps(&dc(&cfg(None), &ppc()).unwrap());
    assert_eq!(
        c["ups_load"]["default_entity_id"],
        "sensor.rupsd_rack1_server_load"
    );
}

// Goldens from the real fixtures: replay readout, embedded profile, pipeline.

fn fixture_view(dir: &str, name: &str) -> DeviceView {
    use rupsd_driver_hid::descriptor::parse;
    use rupsd_driver_hid::fixture::HidFixture;
    use rupsd_driver_hid::profiles::{EMBEDDED, HidIdentity, HidMatcher, driver_spec};
    use rupsd_driver_hid::readout::read_all;
    use rupsd_driver_hid::replay::ReplayTransport;
    use rupsd_model::profile_db::{Origin, ProfileDb, select};
    use rupsd_model::registry::Registry;
    use rupsd_model::variables::{Layer, Pipeline};

    let base = format!("{}/../../fixtures/{dir}", env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(format!("{base}/replay.dump")).unwrap();
    let fx = HidFixture::parse(&text).unwrap();
    let src: Vec<_> = EMBEDDED
        .iter()
        .map(|(n, t)| (Origin::Embedded, *n, *t))
        .collect();
    let db = ProfileDb::new(&[driver_spec()], &src);
    let ident = HidIdentity::from_fixture(&fx).unwrap();
    // The PowerWalker's model profile has no match block (its fingerprint
    // is shared): it runs pinned, as in a real setup.
    let pin = (dir == "powerwalker/06da-ffff-vi-1200-shl").then_some("powerwalker-vi-1200-shl");
    let sel = select(&db, &HidMatcher::new(ident), pin);
    assert!(sel.error.is_none(), "{:?}", sel.error);
    let id = sel.profile.unwrap().id.clone();
    let layers: Vec<Layer> = db
        .chain(&id)
        .unwrap()
        .into_iter()
        .map(Layer::from_profile)
        .collect();
    let pipe = Pipeline::load(&layers, Registry::builtin(), None).unwrap();
    let desc = parse(&fx.descriptor).unwrap();
    let r = read_all(&desc, &ReplayTransport::new(fx.clone()), &[], t(1000));
    let mut raw = r.snapshot.clone();
    raw.fields
        .extend(rupsd_driver_hid::readout::identity_fields(
            &fx.strings,
            t(1000),
        ));
    let snap = pipe.evaluate(&raw, "hid", t(1000));
    DeviceView {
        name: name.into(),
        key: DeviceKey("hid:1".into()),
        lifecycle: LifecycleState::Online,
        snapshot: Some(Arc::new(snap)),
        last_ok: Some(t(1000)),
        profile: Some(ProfileId(id.as_str().into())),
    }
}

#[test]
fn golden_ppc_fixture() {
    let v = fixture_view("powerwalker/06da-ffff-vi-1200-shl", "server");
    let p = dc(&cfg(None), &v).unwrap();
    golden("ppc.json", &p);
}

#[test]
fn golden_apc_fixture_with_prefix() {
    let v = fixture_view("apc/051d-0002-xs1500m", "apc-1");
    let p = dc(&cfg(Some("ups")), &v).unwrap();
    golden("apc.json", &p);
}

fn label_of(c: &serde_json::Map<String, Json>, key: &str) -> String {
    c[key]["name"].as_str().unwrap().to_owned()
}

/// A view with every registry variable and all 14 flags known.
fn everything() -> DeviceView {
    let vals: Vec<(&str, Scalar, Option<Unit>)> = rupsd_model::registry::Registry::builtin()
        .iter()
        .map(|e| (e.name, s("x"), None))
        .collect();
    view("server", vals, &[])
}

#[test]
fn variable_labels() {
    let c = cmps(&dc(&cfg(None), &everything()).unwrap());
    let table = [
        ("ups_load", "Load"),
        ("ups_realpower", "Real power"),
        ("ups_realpower_nominal", "Nominal real power"),
        ("ups_power_nominal", "Nominal power"),
        ("ups_power", "Apparent power"),
        ("ups_beeper_status", "Beeper"),
        ("ups_delay_shutdown", "Shutdown delay"),
        ("ups_delay_start", "Start delay"),
        ("ups_test_result", "Self-test result"),
        ("ups_status", "Power source"),
        ("ups_type", "UPS type"),
        ("battery_charge", "Battery charge"),
        ("battery_voltage_nominal", "Nominal battery voltage"),
        ("input_transfer_high", "High voltage transfer"),
        ("ups_timer_shutdown", "Load shutdown timer"),
    ];
    for (key, label) in table {
        assert_eq!(label_of(&c, key), label, "{key}");
    }
}

#[test]
fn unaliased_variable_labels_follow_the_fallback_rule() {
    for (name, label) in [
        ("ups.firmware", "Firmware"),
        ("battery.protection", "Battery protection"),
        ("ups.something.nominal", "Nominal something"),
        ("ups.delay.reboot", "Reboot delay"),
        ("ups.temperature", "UPS temperature"),
    ] {
        assert_eq!(variable_label(name), label, "{name}");
    }
}

#[test]
fn flag_and_other_labels() {
    let c = cmps(&dc(&cfg(None), &everything()).unwrap());
    let table = [
        ("on_line", "Mains power"),
        ("on_battery", "On battery"),
        ("low_battery", "Low battery"),
        ("charging", "Charging"),
        ("discharging", "Discharging"),
        ("overload", "Overload"),
        ("replace_battery", "Replace battery"),
        ("bypass", "Bypass"),
        ("boost", "Voltage boost"),
        ("buck", "Voltage trim"),
        ("test_in_progress", "Self-test running"),
        ("calibrating", "Calibrating"),
        ("shutdown_imminent", "Shutdown imminent"),
        ("internal_failure", "Internal failure"),
    ];
    for (flag, label) in table {
        assert_eq!(label_of(&c, &format!("status_{flag}")), label, "{flag}");
    }
    assert_eq!(label_of(&c, "comms_lost"), "Communication lost");
    assert_eq!(label_of(&c, "needs_intervention"), "Needs intervention");
    let n = cmps(&node_config(&cfg(None), &policy()));
    assert_eq!(label_of(&n, "policy"), "Shutdown state");
    assert_eq!(label_of(&n, "config_invalid"), "Configuration");
    assert_eq!(label_of(&n, "action_poweroff_check"), "Poweroff check");
    assert_eq!(label_of(&n, "action_wake_alarm_check"), "Wake alarm check");
}

#[test]
fn entity_ids_follow_the_label() {
    let c = cmps(&dc(&cfg(None), &everything()).unwrap());
    let id = |k: &str| c[k]["default_entity_id"].as_str().unwrap().to_owned();
    assert_eq!(
        id("status_on_battery"),
        "binary_sensor.rupsd_rack1_server_on_battery"
    );
    assert_eq!(
        id("ups_test_result"),
        "sensor.rupsd_rack1_server_self_test_result"
    );
    assert_eq!(id("ups_status"), "sensor.rupsd_rack1_server_power_source");
    let n = cmps(&node_config(&cfg(None), &policy()));
    assert_eq!(
        n["policy"]["default_entity_id"],
        "sensor.rupsd_rack1_shutdown_state"
    );
    assert_eq!(
        n["action_wake_alarm_check"]["default_entity_id"],
        "binary_sensor.rupsd_rack1_wake_alarm_check"
    );
    // Prefix: NUT alias, else the slug of the label.
    let c = cmps(&dc(&cfg(Some("ups")), &named(everything(), "ups")).unwrap());
    let id = |k: &str| c[k]["default_entity_id"].as_str().unwrap().to_owned();
    assert_eq!(id("status_on_battery"), "binary_sensor.ups_on_battery");
    assert_eq!(id("ups_load"), "sensor.ups_load");
    assert_eq!(id("ups_delay_shutdown"), "sensor.ups_ups_shutdown_delay");
}

/// Every label and every entity id is unique per device and platform.
fn assert_unique(c: &serde_json::Map<String, Json>, what: &str) {
    let mut labels = BTreeSet::new();
    let mut ids = BTreeSet::new();
    let mut uids = BTreeSet::new();
    for (k, e) in c {
        // A removal marker holds only its platform and has no identity.
        if e.as_object().is_some_and(|o| o.len() == 1) {
            continue;
        }
        let p = e["p"].as_str().unwrap();
        let l = (p.to_owned(), e["name"].as_str().unwrap().to_owned());
        assert!(
            labels.insert(l.clone()),
            "{what}: duplicate label {l:?} ({k})"
        );
        let i = e["default_entity_id"].as_str().unwrap().to_owned();
        assert!(ids.insert(i.clone()), "{what}: duplicate id {i} ({k})");
        let u = e["unique_id"].as_str().unwrap().to_owned();
        assert!(
            uids.insert(u.clone()),
            "{what}: duplicate unique_id {u} ({k})"
        );
    }
}

#[test]
fn labels_and_entity_ids_are_unique() {
    let goldens = [
        dc(
            &cfg(None),
            &fixture_view("powerwalker/06da-ffff-vi-1200-shl", "server"),
        )
        .unwrap(),
        dc(
            &cfg(Some("ups")),
            &fixture_view("apc/051d-0002-xs1500m", "apc-1"),
        )
        .unwrap(),
        dc(&cfg(None), &everything()).unwrap(),
        dc(&cfg(Some("ups")), &named(everything(), "ups")).unwrap(),
        dc(&cfg(Some("ups")), &everything()).unwrap(),
    ];
    for g in &goldens {
        assert_unique(&cmps(g), &g.topic);
    }
    assert_unique(&cmps(&node_config(&cfg(None), &policy())), "node");
    assert_unique(
        &cmps(&node_config(&cfg(Some("ups")), &policy())),
        "node+prefix",
    );
    let all = cmps(&dc(&cfg(None), &everything()).unwrap());
    for f in Flag::ALL {
        assert!(all.contains_key(&format!("status_{}", f.as_str())));
    }
}

#[test]
fn node_device_block() {
    let b = body(&node_config(&cfg(None), &policy()));
    assert_eq!(b["dev"]["identifiers"][0], "rupsd_rack1");
    assert_eq!(b["dev"]["manufacturer"], "rupsd");
    assert_eq!(b["dev"]["model"], "rupsd daemon");
    assert_eq!(b["dev"]["sw_version"], env!("CARGO_PKG_VERSION"));
}

#[test]
fn ups_device_block_from_identity() {
    let mut v = apc();
    v.profile = Some(ProfileId("apc-rs-1200s".into()));
    let b = body(&dc(&cfg(None), &v).unwrap());
    let d = &b["dev"];
    assert_eq!(d["manufacturer"], "American Power Conversion");
    assert_eq!(d["model"], "Back-UPS RS 1200S");
    assert_eq!(d["serial_number"], "4B1234P56789");
    assert_eq!(d["model_id"], "apc-rs-1200s");
    assert_eq!(d["via_device"], "rupsd_rack1");
    let b = body(&dc(&cfg(None), &ppc()).unwrap());
    assert!(
        b["dev"].get("model_id").is_none(),
        "no profile, no model_id"
    );
    assert!(b["dev"].get("serial_number").is_none());
}

#[test]
fn identity_strings_live_in_dev_not_in_entities() {
    let c = cmps(&dc(&cfg(None), &apc()).unwrap());
    for k in ["ups_mfr", "ups_model", "ups_serial"] {
        assert!(!c.contains_key(k), "{k}");
    }
}

#[test]
fn fixture_devices_get_identity_from_the_driver() {
    let b = body(
        &dc(
            &cfg(None),
            &fixture_view("powerwalker/06da-ffff-vi-1200-shl", "server"),
        )
        .unwrap(),
    );
    assert_eq!(b["dev"]["manufacturer"], "PPC");
    // The profile's `identity.model_name` beats the product string.
    assert_eq!(b["dev"]["model"], "PowerWalker VI 1200 SHL");
    assert!(b["dev"].get("serial_number").is_none(), "garbage serial");
}

#[test]
fn everything_discovery_publishes_is_not_retained() {
    let mut p = plan();
    let mut all = p.on_connect(t(0), TS, &wall);
    all.extend(p.input(t(0), OutputInput::View(ppc()), TS, &wall));
    all.extend(p.input(t(0), OutputInput::Policy(policy()), TS, &wall));
    assert!(disc(&all).iter().all(|d| !d.retained));
}

// The first config waits for the rest of the variables.

fn partial() -> DeviceView {
    let mut v = ppc();
    let mut snap = (**v.snapshot.as_ref().unwrap()).clone();
    snap.values.remove("ups.load");
    snap.values.remove("input.voltage");
    v.snapshot = Some(Arc::new(snap));
    v
}

fn server_configs(out: &[Publish]) -> Vec<&Publish> {
    disc(out)
        .into_iter()
        .filter(|m| m.topic.ends_with("server/config"))
        .collect()
}

#[test]
fn partial_then_full_snapshot_gives_one_config() {
    let mut p = plan();
    p.on_connect(t(0), TS, &wall);
    p.input(t(0), OutputInput::Policy(policy()), TS, &wall);
    let mut all = Vec::new();
    all.extend(p.input(t(0), OutputInput::View(partial()), TS, &wall));
    all.extend(p.input(t(800), OutputInput::View(ppc()), TS, &wall));
    all.extend(p.tick(t(2_999), TS, &wall));
    assert!(server_configs(&all).is_empty(), "held inside the window");
    all.extend(p.tick(t(3_000), TS, &wall));
    let sent = server_configs(&all);
    assert_eq!(sent.len(), 1);
    assert!(cmps(sent[0]).contains_key("ups_load"));
    assert!(cmps(sent[0]).contains_key("input_voltage"));
}

#[test]
fn partial_snapshot_alone_is_published_after_the_bound() {
    let mut p = plan();
    p.on_connect(t(0), TS, &wall);
    p.input(t(0), OutputInput::Policy(policy()), TS, &wall);
    let out = p.input(t(0), OutputInput::View(partial()), TS, &wall);
    assert!(server_configs(&out).is_empty());
    assert!(p.next_wake().is_some_and(|w| w <= t(3_000)));
    let out = p.tick(t(3_000), TS, &wall);
    let sent = server_configs(&out);
    assert_eq!(sent.len(), 1);
    assert!(!cmps(sent[0]).contains_key("ups_load"));
    assert!(server_configs(&p.tick(t(4_000), TS, &wall)).is_empty());
}

#[test]
fn later_new_variable_gives_a_second_config_at_once() {
    let mut p = plan();
    p.on_connect(t(0), TS, &wall);
    p.input(t(0), OutputInput::Policy(policy()), TS, &wall);
    p.input(t(0), OutputInput::View(partial()), TS, &wall);
    let out = p.tick(t(3_000), TS, &wall);
    assert_eq!(server_configs(&out).len(), 1);
    let out = p.input(t(9_000), OutputInput::View(ppc()), TS, &wall);
    let sent = server_configs(&out);
    assert_eq!(sent.len(), 1, "no new hold once announced");
    assert!(cmps(sent[0]).contains_key("ups_load"));
}

#[test]
fn birth_and_reconnect_resend_without_a_hold() {
    let mut p = plan();
    p.on_connect(t(0), TS, &wall);
    p.input(t(0), OutputInput::Policy(policy()), TS, &wall);
    p.input(t(0), OutputInput::View(ppc()), TS, &wall);
    assert_eq!(server_configs(&p.tick(t(3_000), TS, &wall)).len(), 1);
    p.on_ha_birth(t(10_000), Duration::ZERO);
    assert_eq!(server_configs(&p.tick(t(10_000), TS, &wall)).len(), 1);
    p.on_disconnect();
    let out = p.on_connect(t(20_000), TS, &wall);
    assert_eq!(server_configs(&out).len(), 1);
}

#[test]
fn next_wake_is_never_in_the_past_while_the_node_config_is_unsent() {
    let mut p = plan();
    p.on_connect(t(0), TS, &wall);
    p.input(t(0), OutputInput::View(ppc()), TS, &wall);
    p.tick(t(5_000), TS, &wall);
    assert!(p.next_wake().is_none_or(|w| w > t(5_000)));
}

// Home Assistant entity conventions.

/// A view holding every non-raw registry variable.
fn full_view() -> DeviceView {
    use rupsd_model::registry::{Registry, ScalarType};
    let mut vals = Vec::new();
    for e in Registry::builtin().iter() {
        if e.name.starts_with("raw.") {
            continue;
        }
        let sc = match e.ty {
            ScalarType::Bool => Scalar::Bool(true),
            ScalarType::Int => Scalar::Int(5),
            ScalarType::Float => Scalar::Float(5.0),
            ScalarType::Text => s(e.tokens.first().copied().unwrap_or("x")),
        };
        vals.push((e.name, sc, e.unit));
    }
    view("ups", vals, &[])
}

fn node_with(enabled: bool) -> serde_json::Map<String, Json> {
    let mut p = policy();
    for a in &mut p.actions {
        a.enabled = enabled;
    }
    cmps(&node_config(&cfg(None), &p))
}

#[test]
fn disabled_action_is_not_a_problem() {
    let c = node_with(true);
    let t = c["action_poweroff_check"]["value_template"]
        .as_str()
        .unwrap();
    assert!(t.starts_with("{% set a = "), "{t}");
    assert!(t.contains("selectattr('name', 'eq', 'poweroff')"), "{t}");
    assert!(
        t.contains("'ON' if (a.enabled and not a.check.ok) else 'OFF'"),
        "{t}"
    );
}

#[test]
fn shutdown_armed_sensor() {
    let c = node_with(true);
    let e = &c["armed"];
    assert_eq!(e["p"], "binary_sensor");
    assert_eq!(e["name"], "Shutdown armed");
    assert_eq!(e["entity_category"], "diagnostic");
    assert_eq!(e["icon"], "mdi:shield-check");
    assert!(e.get("device_class").is_none());
    assert_eq!(e["state_topic"], "rupsd/rack1/policy");
    assert_eq!(e["unique_id"], "rupsd_rack1_armed");
    // The runner's gate decides, not a guess from enabled and check.ok.
    assert_eq!(
        e["value_template"],
        "{{ 'ON' if value_json.get('armed', false) else 'OFF' }}"
    );
}

#[test]
fn noisy_entities_are_off_by_default() {
    use rupsd_model::registry::Registry;
    let c = cmps(&dc(&cfg(None), &full_view()).unwrap());
    let off = ["ups.delay.shutdown", "ups.delay.start", "ups.delay.reboot"];
    let mut nominals = 0;
    for e in Registry::builtin().iter() {
        let Some(ent) = c.get(&e.name.replace('.', "_")) else {
            continue;
        };
        let want_off = e.name.ends_with(".nominal") || off.contains(&e.name);
        nominals += usize::from(e.name.ends_with(".nominal"));
        assert_eq!(
            ent.get("enabled_by_default") == Some(&Json::Bool(false)),
            want_off,
            "{}",
            e.name
        );
    }
    assert!(nominals > 3);
    let off_flags = ["boost", "buck", "discharging", "on_line"];
    for (k, e) in &c {
        if let Some(f) = k.strip_prefix("status_") {
            assert_eq!(
                e.get("enabled_by_default") == Some(&Json::Bool(false)),
                off_flags.contains(&f),
                "{k}"
            );
        }
    }
    for k in ["ups_status", "comms_lost", "battery_charge", "ups_load"] {
        assert!(c[k].get("enabled_by_default").is_none(), "{k}");
    }
    assert_eq!(c["status_boost"]["enabled_by_default"], false);
}

#[test]
fn runtime_is_suggested_in_minutes() {
    let c = cmps(&dc(&cfg(None), &full_view()).unwrap());
    for k in ["battery_runtime", "battery_runtime_low"] {
        assert_eq!(c[k]["suggested_unit_of_measurement"], "min", "{k}");
        assert_eq!(c[k]["unit_of_measurement"], "s", "{k}");
    }
    let n = c
        .values()
        .filter(|e| e.get("suggested_unit_of_measurement").is_some())
        .count();
    assert_eq!(n, 2);
}

#[test]
fn int_sensors_with_a_unit_show_no_decimals() {
    use rupsd_model::registry::{Registry, ScalarType};
    let c = cmps(&dc(&cfg(None), &full_view()).unwrap());
    let mut seen = 0;
    for e in Registry::builtin().iter() {
        let Some(ent) = c.get(&e.name.replace('.', "_")) else {
            continue;
        };
        if e.ty == ScalarType::Int && e.unit.is_some() {
            assert_eq!(ent["suggested_display_precision"], 0, "{}", e.name);
            seen += 1;
        }
    }
    assert!(seen > 3);
}

#[test]
fn icons_only_where_no_device_class_supplies_one() {
    let c = cmps(&dc(&cfg(None), &full_view()).unwrap());
    let want = [
        ("ups_load", "mdi:gauge"),
        ("ups_status", "mdi:power-plug"),
        ("status_on_battery", "mdi:battery-alert"),
        ("status_discharging", "mdi:battery-arrow-down"),
        ("status_boost", "mdi:arrow-up-bold"),
        ("status_buck", "mdi:arrow-down-bold"),
    ];
    for (k, i) in want {
        assert_eq!(c[k]["icon"], i, "{k}");
    }
    let withicon: Vec<_> = c
        .iter()
        .filter(|(_, e)| e.get("icon").is_some())
        .map(|(k, _)| k.as_str())
        .collect();
    assert_eq!(withicon.len(), want.len(), "{withicon:?}");
    let n = node_with(true);
    assert_eq!(n["policy"]["icon"], "mdi:power");
}

#[test]
fn event_entities() {
    let c = cmps(&dc(&cfg(None), &ppc()).unwrap());
    let e = &c["power_event"];
    assert_eq!(e["p"], "event");
    assert_eq!(e["name"], "Power event");
    assert_eq!(e["unique_id"], "rupsd_rack1_server_power_event");
    assert_eq!(e["state_topic"], "rupsd/rack1/server/event");
    let types = [
        "on_battery",
        "on_line",
        "low_battery",
        "comms_lost",
        "comms_restored",
    ];
    assert_eq!(e["event_types"], serde_json::json!(types));
    let t = e["value_template"].as_str().unwrap();
    for n in types {
        assert!(t.contains(&format!("'{n}'")), "{t}");
    }
    // The whole event object goes through, so HA exposes the payload keys
    // (`mode`, `charge`, ...) as attributes; unlisted kinds render empty.
    assert_eq!(
        t,
        "{% if value_json.event in ['on_battery', 'on_line', 'low_battery', 'comms_lost', 'comms_restored'] %}{{ dict(value_json, event_type=value_json.event) | tojson }}{% endif %}"
    );
    assert!(!t.contains("device_added"), "{t}");
    let n = node_with(true);
    let e = &n["shutdown_event"];
    assert_eq!(e["p"], "event");
    assert_eq!(e["name"], "Shutdown event");
    assert_eq!(e["state_topic"], "rupsd/rack1/event");
    assert_eq!(
        e["event_types"],
        serde_json::json!([
            "shutdown_pending",
            "shutdown_cancelled",
            "shutdown_committed"
        ])
    );
    assert!(
        e["value_template"]
            .as_str()
            .unwrap()
            .contains("'shutdown_committed'")
    );
}

#[test]
fn origin_carries_the_repository_url() {
    let b = body(&dc(&cfg(None), &ppc()).unwrap());
    assert_eq!(b["o"]["url"], "https://github.com/jkaberg/rupsd");
    let b = body(&node_config(&cfg(None), &policy()));
    assert_eq!(b["o"]["url"], "https://github.com/jkaberg/rupsd");
}

// Command buttons.

/// Keys of the buttons that exist (not the removal markers).
fn live_buttons(c: &serde_json::Map<String, Json>) -> Vec<String> {
    c.iter()
        .filter(|(k, e)| k.starts_with("press_") && e.get("command_topic").is_some())
        .map(|(k, _)| k.clone())
        .collect()
}

#[test]
fn a_button_that_is_not_offered_is_removed_in_ha_with_a_platform_only_entry() {
    // HA removes a component of a device config that holds only `p`.
    let all = [
        "press_beeper_enable",
        "press_beeper_disable",
        "press_beeper_mute",
        "press_test_battery_start_quick",
        "press_test_battery_stop",
    ];
    let none = cmps(&dc(&cfg(None), &ppc()).unwrap());
    for k in all {
        assert_eq!(none[k], serde_json::json!({"p": "button"}), "{k}");
    }
    let c = with_buttons(&["beeper.mute"]);
    assert_eq!(
        c["press_beeper_mute"]["command_topic"],
        "rupsd/rack1/server/press/beeper.mute"
    );
    for k in all.iter().filter(|k| **k != "press_beeper_mute") {
        assert_eq!(c[*k], serde_json::json!({"p": "button"}), "{k}");
    }
}

fn with_buttons(names: &[&str]) -> serde_json::Map<String, Json> {
    cmps(&device_config_with(&cfg(None), &ppc(), &BTreeSet::new(), names).unwrap())
}

#[test]
fn buttons_follow_the_ha_conventions() {
    // (command, key, label, category, icon)
    let table = [
        (
            "beeper.mute",
            "press_beeper_mute",
            "Mute beeper",
            Some("config"),
            "mdi:volume-off",
        ),
        (
            "beeper.enable",
            "press_beeper_enable",
            "Enable beeper",
            Some("config"),
            "mdi:volume-high",
        ),
        (
            "beeper.disable",
            "press_beeper_disable",
            "Disable beeper",
            Some("config"),
            "mdi:volume-mute",
        ),
        (
            "test.battery.start.quick",
            "press_test_battery_start_quick",
            "Start battery test",
            None,
            "mdi:battery-sync",
        ),
        (
            "test.battery.stop",
            "press_test_battery_stop",
            "Stop battery test",
            None,
            "mdi:stop-circle-outline",
        ),
    ];
    for (cmd, key, label, cat, icon) in table {
        let c = with_buttons(&[cmd]);
        let e = &c[key];
        assert_eq!(e["p"], "button", "{cmd}");
        assert_eq!(e["name"], label, "{cmd}");
        assert_eq!(e["icon"], icon, "{cmd}");
        assert_eq!(
            e["command_topic"],
            format!("rupsd/rack1/server/press/{cmd}"),
            "{cmd}"
        );
        assert_eq!(e["payload_press"], "PRESS", "{cmd}");
        assert_eq!(e["qos"], 1, "{cmd}");
        assert_eq!(e["retain"], false, "{cmd}");
        assert_eq!(e["unique_id"], format!("rupsd_rack1_server_{key}"), "{cmd}");
        assert_eq!(
            e.get("entity_category").and_then(Json::as_str),
            cat,
            "{cmd}"
        );
        assert!(e.get("device_class").is_none(), "{cmd}");
        // Needs the node and the UPS to be up.
        assert_eq!(e["availability_mode"], "all", "{cmd}");
        assert_eq!(e["availability"].as_array().unwrap().len(), 2, "{cmd}");
        assert!(e.get("expire_after").is_none(), "{cmd}");
    }
}

#[test]
fn no_buttons_unless_named_and_unknown_names_get_none() {
    let none = cmps(&dc(&cfg(None), &ppc()).unwrap());
    assert!(live_buttons(&none).is_empty());
    let c = with_buttons(&["beeper.mute", "poweroff", "shutdown.force"]);
    assert_eq!(live_buttons(&c), ["press_beeper_mute"]);
    assert!(
        c.keys()
            .all(|k| !k.contains("poweroff") && !k.contains("force"))
    );
}

#[test]
fn golden_ppc_with_buttons() {
    let p = device_config_with(
        &cfg(None),
        &fixture_view("powerwalker/06da-ffff-vi-1200-shl", "server"),
        &BTreeSet::new(),
        &["beeper.mute", "test.battery.start.quick"],
    )
    .unwrap();
    golden("ppc_buttons.json", &p);
}

fn button_keys(out: &[Publish]) -> Vec<String> {
    disc(out)
        .iter()
        .filter(|p| p.topic.ends_with("rupsd_rack1_server/config"))
        .flat_map(|p| live_buttons(&cmps(p)))
        .collect()
}

fn accepted(names: &[&str]) -> BTreeMap<String, BTreeSet<String>> {
    BTreeMap::from([(
        "server".to_owned(),
        names.iter().map(|n| (*n).to_owned()).collect(),
    )])
}

#[test]
fn the_plan_offers_buttons_only_for_opted_in_and_accepted_commands() {
    let mut p = plan();
    p.set_commands(vec!["beeper.mute".into(), "test.battery.stop".into()]);
    p.on_connect(t(0), TS, &wall);
    p.input(t(0), OutputInput::Policy(policy()), TS, &wall);
    // Accepted by the gate: one opted in, one not opted in.
    p.set_accepted(accepted(&["beeper.mute", "beeper.enable"]));
    p.input(t(0), OutputInput::View(ppc()), TS, &wall);
    let out = p.tick(t(5_000), TS, &wall);
    assert_eq!(button_keys(&out), ["press_beeper_mute"]);
}

#[test]
fn buttons_drop_out_of_discovery_when_the_gate_stops_accepting() {
    let mut p = plan();
    p.set_commands(vec!["beeper.mute".into(), "test.battery.stop".into()]);
    p.on_connect(t(0), TS, &wall);
    p.input(t(0), OutputInput::Policy(policy()), TS, &wall);
    p.set_accepted(accepted(&["beeper.mute", "test.battery.stop"]));
    p.input(t(0), OutputInput::View(ppc()), TS, &wall);
    let out = p.tick(t(5_000), TS, &wall);
    assert_eq!(
        button_keys(&out),
        ["press_beeper_mute", "press_test_battery_stop"]
    );
    p.set_accepted(accepted(&["beeper.mute"]));
    let out = p.tick(t(6_000), TS, &wall);
    assert_eq!(button_keys(&out), ["press_beeper_mute"]);
    p.set_accepted(BTreeMap::new());
    let out = p.tick(t(7_000), TS, &wall);
    assert_eq!(disc(&out).len(), 1, "the device config is republished");
    assert!(button_keys(&out).is_empty());
    let c = cmps(disc(&out)[0]);
    assert_eq!(c["press_beeper_mute"], serde_json::json!({"p": "button"}));
}

#[test]
fn shrinking_the_opt_in_list_removes_buttons() {
    let mut p = plan();
    p.set_commands(vec!["beeper.mute".into(), "test.battery.stop".into()]);
    p.on_connect(t(0), TS, &wall);
    p.input(t(0), OutputInput::Policy(policy()), TS, &wall);
    p.set_accepted(accepted(&["beeper.mute", "test.battery.stop"]));
    p.input(t(0), OutputInput::View(ppc()), TS, &wall);
    p.tick(t(5_000), TS, &wall);
    p.set_commands(vec!["beeper.mute".into()]);
    let out = p.tick(t(6_000), TS, &wall);
    assert_eq!(button_keys(&out), ["press_beeper_mute"]);
}

#[test]
fn unchanged_accepted_sets_republish_nothing() {
    let mut p = plan();
    p.set_commands(vec!["beeper.mute".into()]);
    p.on_connect(t(0), TS, &wall);
    p.input(t(0), OutputInput::Policy(policy()), TS, &wall);
    p.set_accepted(accepted(&["beeper.mute"]));
    p.input(t(0), OutputInput::View(ppc()), TS, &wall);
    p.tick(t(5_000), TS, &wall);
    p.set_accepted(accepted(&["beeper.mute"]));
    assert!(disc(&p.tick(t(6_000), TS, &wall)).is_empty());
}

// Removed hooks are retracted from the node discovery.

const NODE_TOPIC: &str = "homeassistant/device/rupsd_rack1/config";

fn policy_of(names: &[&str]) -> PolicyState {
    PolicyState {
        actions: names.iter().map(|n| action(n, true)).collect(),
        ..policy()
    }
}

/// Components of the last node config in `out`, if any.
fn node_in(out: &[Publish]) -> Option<serde_json::Map<String, Json>> {
    out.iter().rev().find(|m| m.topic == NODE_TOPIC).map(cmps)
}

fn marker() -> Json {
    serde_json::json!({"p": "binary_sensor"})
}

fn feed_policy(p: &mut Plan, ms: u64, names: &[&str]) -> Vec<Publish> {
    p.input(t(ms), OutputInput::Policy(policy_of(names)), TS, &wall)
}

#[test]
fn node_config_with_retired_keys_sends_platform_only_markers() {
    let retired: BTreeSet<String> = ["action_old_check", "action_gone_check"]
        .map(String::from)
        .into();
    let with = cmps(&node_config_with(&cfg(None), &policy(), &retired));
    let without = cmps(&node_config(&cfg(None), &policy()));
    assert_eq!(with["action_old_check"], marker());
    assert_eq!(with["action_gone_check"], marker());
    for (k, v) in &without {
        assert_eq!(&with[k], v, "{k} untouched");
    }
    assert_eq!(with.len(), without.len() + 2);
}

#[test]
fn node_config_never_retires_a_current_key() {
    let retired: BTreeSet<String> = ["action_poweroff_check".to_owned()].into();
    let with = cmps(&node_config_with(&cfg(None), &policy(), &retired));
    assert_eq!(with, cmps(&node_config(&cfg(None), &policy())));
}

#[test]
fn reload_dropping_a_hook_retires_it_and_readding_restores_it() {
    let mut p = plan();
    p.on_connect(t(0), TS, &wall);
    let out = feed_policy(&mut p, 0, &["poweroff", "hook"]);
    assert_ne!(node_in(&out).unwrap()["action_hook_check"], marker());
    let out = feed_policy(&mut p, 100, &["poweroff"]);
    let n = node_in(&out).expect("node config resent");
    assert_eq!(n["action_hook_check"], marker());
    assert_ne!(n["action_poweroff_check"], marker());
    // Stays retired in every later node config of the run.
    p.on_ha_birth(t(1_000), Duration::ZERO);
    let n = node_in(&p.tick(t(1_000), TS, &wall)).unwrap();
    assert_eq!(n["action_hook_check"], marker());
    let n = node_in(&feed_policy(&mut p, 2_000, &["poweroff", "hook"])).unwrap();
    assert!(
        n["action_hook_check"].get("state_topic").is_some(),
        "full component back"
    );
}

#[test]
fn ident_collision_never_retires_a_live_component() {
    let mut p = plan();
    p.on_connect(t(0), TS, &wall);
    feed_policy(&mut p, 0, &["a-b", "a_b"]);
    feed_policy(&mut p, 100, &["a_b"]);
    p.on_ha_birth(t(1_000), Duration::ZERO);
    let n = node_in(&p.tick(t(1_000), TS, &wall)).unwrap();
    assert!(n["action_a_b_check"].get("state_topic").is_some());
    // Same at startup: the retained policy names `a-b`, the config `a_b`.
    let mut p = plan();
    p.on_connect(t(0), TS, &wall);
    p.on_incoming(
        t(10),
        "rupsd/rack1/policy",
        br#"{"actions":[{"name":"a-b"}]}"#,
        true,
    );
    feed_policy(&mut p, 20, &["a_b"]);
    assert!(node_in(&p.tick(t(2_000), TS, &wall)).is_none());
}

/// A retained policy seen in the window, the config's policy, then the
/// window close.
fn startup_with(payload: &[u8]) -> (Plan, Vec<Publish>) {
    let mut p = plan();
    p.on_connect(t(0), TS, &wall);
    p.on_incoming(t(10), "rupsd/rack1/policy", payload, true);
    let first = feed_policy(&mut p, 20, &["new"]);
    let n = node_in(&first).expect("node config does not wait on the window");
    assert!(n.get("action_old_check").is_none());
    let out = p.tick(t(2_000), TS, &wall);
    (p, out)
}

#[test]
fn retained_policy_of_the_previous_run_retires_its_old_hooks() {
    let (mut p, out) = startup_with(br#"{"actions":[{"name":"old"},{"name":"new"}]}"#);
    let n = node_in(&out).expect("one more node config after the window");
    assert_eq!(n["action_old_check"], marker());
    assert!(n["action_new_check"].get("state_topic").is_some());
    assert!(node_in(&p.tick(t(3_000), TS, &wall)).is_none());
}

#[test]
fn retained_policy_that_is_not_json_or_has_no_actions_retires_nothing() {
    for payload in [&b"not json"[..], b"{}", b"{\"actions\":7}", b"", b"[1]"] {
        let (_, out) = startup_with(payload);
        assert!(node_in(&out).is_none(), "{payload:?}");
    }
}
