//! Pure payload serializers. The `body` functions return
//! the JSON without the `{"v","ts"}` envelope so the planner can compare
//! bodies for change; [`with_envelope`] adds it at publish time.
use rupsd_types::{BootTime, DeviceView, Event, PolicyState};
use serde_json::{Map, Value as Json, json};

/// Meta fields the `DeviceView` does not carry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetaExtra {
    pub profile_version: Option<u32>,
    pub inactive_thresholds: Vec<String>,
}

/// Add `{"v":1,"ts":..}` to a body and render it.
pub fn with_envelope(body: &Map<String, Json>, ts: &str) -> String {
    let mut m = body.clone();
    m.insert("v".into(), json!(1));
    m.insert("ts".into(), json!(ts));
    Json::Object(m).to_string()
}

/// State body: flat canonical values plus `status`. `None` before the first
/// snapshot. Values that cannot serialize (non-finite) are omitted.
pub fn state_body(view: &DeviceView) -> Option<Map<String, Json>> {
    let snap = view.snapshot.as_ref()?;
    let mut m = Map::new();
    for (name, value) in &snap.values {
        if let Ok(v) = serde_json::to_value(&value.v) {
            m.insert(name.to_string(), v);
        }
    }
    m.insert(
        "status".into(),
        serde_json::to_value(&snap.status).unwrap_or(Json::Null),
    );
    Some(m)
}

/// Meta body. `wall` maps a value's boot time to RFC 3339.
pub fn meta_body(
    view: &DeviceView,
    extra: &MetaExtra,
    wall: &dyn Fn(BootTime) -> String,
) -> Map<String, Json> {
    let mut values = Map::new();
    if let Some(snap) = &view.snapshot {
        for (name, v) in &snap.values {
            let mut o = Map::new();
            if let Some(u) = &v.unit {
                o.insert("unit".into(), serde_json::to_value(u).unwrap_or(Json::Null));
            }
            o.insert(
                "provenance".into(),
                serde_json::to_value(v.provenance).unwrap_or(Json::Null),
            );
            o.insert("source".into(), json!(v.source));
            if !v.inputs.is_empty() {
                o.insert(
                    "inputs".into(),
                    serde_json::to_value(&v.inputs).unwrap_or(Json::Null),
                );
            }
            o.insert("ts".into(), json!(wall(v.ts)));
            values.insert(name.to_string(), Json::Object(o));
        }
    }
    let mut m = Map::new();
    m.insert(
        "profile".into(),
        json!(view.profile.as_ref().map(|p| &*p.0)),
    );
    m.insert("profile_version".into(), json!(extra.profile_version));
    m.insert("key".into(), json!(view.key.0));
    m.insert("lifecycle".into(), json!(view.lifecycle.as_str()));
    m.insert("values".into(), Json::Object(values));
    m.insert(
        "explain".into(),
        json!({"inactive_thresholds": extra.inactive_thresholds}),
    );
    m
}

/// The most hooks the policy payload carries:
/// HA keeps attributes small, and the full list is in `rupsd status`.
pub const MAX_HOOKS: usize = 32;

/// Policy body: the serde form of `PolicyState`, with at most
/// [`MAX_HOOKS`] hooks by name and `hooks_truncated: true` when cut.
pub fn policy_body(p: &PolicyState) -> Map<String, Json> {
    let mut m = match serde_json::to_value(p) {
        Ok(Json::Object(m)) => m,
        _ => return Map::new(),
    };
    if let Some(Json::Array(hooks)) = m.get_mut("hooks") {
        hooks.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        if hooks.len() > MAX_HOOKS {
            hooks.truncate(MAX_HOOKS);
            m.insert("hooks_truncated".into(), json!(true));
        }
    }
    m
}

/// Event payload with its own envelope.
pub fn event_json(e: &Event, ts: &str) -> String {
    Json::Object(e.to_wire(ts)).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rupsd_types::*;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::Duration;

    /// The fenced JSON block after the line that starts with `marker`, in the
    /// `## MQTT payloads` section.
    fn doc_example(marker: &str) -> Json {
        let doc = include_str!("../../../docs/reference.md");
        let sec = doc.split("## MQTT payloads").nth(1).unwrap();
        let sec = sec.split("\n## ").next().unwrap();
        let after = sec
            .split(marker)
            .nth(1)
            .unwrap_or_else(|| panic!("no {marker}"));
        let block = after
            .split("```json")
            .nth(1)
            .unwrap()
            .split("```")
            .next()
            .unwrap();
        serde_json::from_str(block).unwrap()
    }

    fn bt(s: u64) -> BootTime {
        BootTime(Duration::from_secs(s))
    }

    fn val(v: Scalar, unit: Option<Unit>, p: Provenance) -> Value {
        Value {
            v,
            unit,
            provenance: p,
            source: "x".into(),
            inputs: BTreeMap::new(),
            ts: bt(1),
        }
    }

    fn view() -> DeviceView {
        let mut values: BTreeMap<Arc<str>, Value> = BTreeMap::new();
        let m = Provenance::Measured;
        values.insert(
            "battery.charge".into(),
            val(Scalar::Int(100), Some(Unit::Percent), m),
        );
        values.insert(
            "battery.runtime".into(),
            val(Scalar::Int(1260), Some(Unit::Seconds), m),
        );
        values.insert(
            "input.voltage".into(),
            val(Scalar::Float(231.0), Some(Unit::V), m),
        );
        values.insert(
            "input.frequency".into(),
            val(Scalar::Float(50.0), Some(Unit::Hz), m),
        );
        values.insert(
            "ups.load".into(),
            val(Scalar::Int(18), Some(Unit::Percent), m),
        );
        values.insert(
            "ups.power.nominal".into(),
            val(Scalar::Int(1200), Some(Unit::VA), m),
        );
        let mut rp = val(Scalar::Float(130.0), Some(Unit::W), Provenance::Derived);
        rp.source = "derive product(ups.load, ups.realpower.nominal)*0.01".into();
        rp.inputs.insert("ups.load".into(), Provenance::Measured);
        rp.inputs
            .insert("ups.realpower.nominal".into(), Provenance::Configured);
        values.insert("ups.realpower".into(), rp);
        values.insert(
            "ups.status".into(),
            val(Scalar::Text("OL CHRG".into()), None, m),
        );
        values.insert(
            "ups.test.result".into(),
            val(Scalar::Text("not_run".into()), None, m),
        );
        let mut flags = StatusFlags::default();
        flags.insert(Flag::OnLine);
        flags.insert(Flag::Charging);
        DeviceView {
            name: "server".into(),
            key: DeviceKey("hid:06da:ffff@1-5".into()),
            lifecycle: LifecycleState::Online,
            snapshot: Some(Arc::new(CanonicalSnapshot {
                values,
                status: Status {
                    power: Power::OnLine,
                    flags,
                    unknown: StatusFlags::default(),
                },
                read_at: bt(1),
            })),
            last_ok: Some(bt(1)),
            profile: Some(ProfileId("powerwalker-vi-1200-shl".into())),
        }
    }

    #[test]
    fn state_matches_contract_example() {
        let want = doc_example("`rupsd/rack1/server/state`");
        let body = state_body(&view()).unwrap();
        let got: Json =
            serde_json::from_str(&with_envelope(&body, "2026-12-09T10:15:00Z")).unwrap();
        assert_eq!(got, want);
    }

    #[test]
    fn state_without_snapshot_is_none() {
        let mut v = view();
        v.snapshot = None;
        assert!(state_body(&v).is_none());
    }

    #[test]
    fn state_omits_absent_and_non_finite_values_never_null() {
        let mut v = view();
        let mut snap = (**v.snapshot.as_ref().unwrap()).clone();
        snap.values.remove("ups.load");
        snap.values.insert(
            "input.voltage".into(),
            val(Scalar::Float(f64::NAN), None, Provenance::Measured),
        );
        v.snapshot = Some(Arc::new(snap));
        let b = state_body(&v).unwrap();
        assert!(!b.contains_key("ups.load"));
        assert!(!b.contains_key("input.voltage"));
        assert!(b.values().all(|x| !x.is_null()));
    }

    /// Apparent power, temperature, current and capacity: the value in
    /// `state`, the unit as `meta` writes it.
    #[test]
    fn new_units_are_written_as_the_contract_says() {
        let m = Provenance::Measured;
        let mut values: BTreeMap<Arc<str>, Value> = BTreeMap::new();
        for (name, x, u) in [
            ("ups.power", 430.0, Unit::VA),
            ("ups.temperature", 24.9, Unit::Celsius),
            ("battery.temperature", 21.0, Unit::Celsius),
            ("input.current", 0.1, Unit::A),
            ("output.current", 1.7, Unit::A),
            ("battery.capacity", 7.0, Unit::Ah),
        ] {
            values.insert(name.into(), val(Scalar::Float(x), Some(u), m));
        }
        let mut v = view();
        let mut snap = (**v.snapshot.as_ref().unwrap()).clone();
        snap.values = values;
        v.snapshot = Some(Arc::new(snap));
        let state = state_body(&v).unwrap();
        assert_eq!(state["ups.temperature"], json!(24.9));
        assert_eq!(state["battery.capacity"], json!(7.0));
        let extra = MetaExtra {
            profile_version: None,
            inactive_thresholds: vec![],
        };
        let meta = meta_body(&v, &extra, &|_| String::new());
        let unit = |n: &str| meta["values"][n]["unit"].clone();
        assert_eq!(unit("ups.power"), json!("VA"));
        assert_eq!(unit("ups.temperature"), json!("°C"));
        assert_eq!(unit("battery.temperature"), json!("°C"));
        assert_eq!(unit("input.current"), json!("A"));
        assert_eq!(unit("output.current"), json!("A"));
        assert_eq!(unit("battery.capacity"), json!("Ah"));
    }

    #[test]
    fn meta_matches_contract_example() {
        let mut v = view();
        let mut snap = (**v.snapshot.as_ref().unwrap()).clone();
        let only = snap.values.remove("ups.realpower").unwrap();
        snap.values.clear();
        let mut only = only;
        only.ts = bt(7);
        snap.values.insert("ups.realpower".into(), only);
        v.snapshot = Some(Arc::new(snap));
        let extra = MetaExtra {
            profile_version: Some(3),
            inactive_thresholds: vec![],
        };
        let want = doc_example("`rupsd/rack1/server/meta`");
        let body = meta_body(&v, &extra, &|_| "2026-12-09T10:15:00Z".to_string());
        let got: Json =
            serde_json::from_str(&with_envelope(&body, "2026-12-09T10:15:00Z")).unwrap();
        assert_eq!(got, want);
    }

    #[test]
    fn meta_structural_fields_are_null_when_unknown() {
        let mut v = view();
        v.profile = None;
        v.snapshot = None;
        let b = meta_body(&v, &MetaExtra::default(), &|_| String::new());
        assert_eq!(b["profile"], Json::Null);
        assert!(b.get("profile_status").is_none());
        assert_eq!(b["profile_version"], Json::Null);
        assert_eq!(b["values"], json!({}));
    }

    fn hooks(n: usize) -> Vec<HookState> {
        // Out of order, so the cut must sort.
        (0..n)
            .rev()
            .map(|i| HookState {
                name: format!("h{i:02}"),
                trigger: HookTrigger::OnBattery,
                backend: HookBackend::Command,
                target: "/bin/true".into(),
                enabled: true,
                check: "ok".into(),
                last_run: None,
            })
            .collect()
    }

    fn with_hooks(n: usize) -> PolicyState {
        PolicyState {
            sources: vec![],
            min_supplies: 1,
            countdown: None,
            commit: None,
            actions: vec![],
            health: BTreeMap::new(),
            hooks: hooks(n),
            armed: false,
        }
    }

    #[test]
    fn the_policy_payload_carries_at_most_32_hooks_by_name() {
        let ps = with_hooks(40);
        let b = policy_body(&ps);
        let names: Vec<&str> = b["hooks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["name"].as_str().unwrap())
            .collect();
        let want: Vec<String> = (0..32).map(|i| format!("h{i:02}")).collect();
        assert_eq!(names, want);
        assert_eq!(b["hooks_truncated"], json!(true));
        // The state itself, which `status` sends, keeps them all.
        let full = serde_json::to_value(&ps).unwrap();
        assert_eq!(full["hooks"].as_array().unwrap().len(), 40);
    }

    #[test]
    fn a_policy_payload_with_32_hooks_or_fewer_is_not_truncated() {
        for n in [0, 3, 32] {
            let b = policy_body(&with_hooks(n));
            assert_eq!(b["hooks"].as_array().unwrap().len(), n);
            assert!(!b.contains_key("hooks_truncated"), "{n}");
        }
    }

    #[test]
    fn policy_matches_contract_example() {
        let ps = PolicyState {
            sources: vec![SourceState {
                name: "server".into(),
                power_value: 1,
                critical: false,
                last_power: Power::OnLine,
                on_battery_since: None,
                comms: Comms::Ok,
                inactive_thresholds: vec![],
                hold: None,
            }],
            min_supplies: 1,
            countdown: None,
            commit: None,
            actions: vec![ActionState {
                name: "poweroff".into(),
                stage: Stage::PowerOff,
                enabled: true,
                check: CheckResult {
                    ok: true,
                    detail: "CanPowerOff=yes".into(),
                    checked_at: Rfc3339("2026-12-09T09:00:00Z".into()),
                },
            }],
            health: BTreeMap::from([
                (
                    "mqtt".to_string(),
                    Health {
                        state: HealthState::Ok,
                        detail: String::new(),
                    },
                ),
                (
                    "hid".to_string(),
                    Health {
                        state: HealthState::Ok,
                        detail: String::new(),
                    },
                ),
            ]),
            hooks: vec![HookState {
                name: "tell-me".into(),
                trigger: HookTrigger::OnBattery,
                backend: HookBackend::Http,
                target: "https://ntfy.example/...".into(),
                enabled: true,
                check: "ok".into(),
                last_run: Some(HookRun {
                    result: HookResult::Ok,
                    at: Rfc3339("2026-12-09T09:30:00Z".into()),
                    duration_ms: 412,
                    exit: None,
                    http_status: Some(200),
                    unit_result: None,
                }),
            }],
            armed: true,
        };
        let want = doc_example("`rupsd/rack1/policy`");
        let got: Json =
            serde_json::from_str(&with_envelope(&policy_body(&ps), "2026-12-09T10:15:00Z"))
                .unwrap();
        assert_eq!(got, want);
    }

    #[test]
    fn host_event_has_no_ups() {
        let mut want = doc_example("`rupsd/rack1/server/event`");
        want.as_object_mut().unwrap().remove("ups");
        let payload = json!({"on_battery_for_s":5,"charge":98,"runtime":1180});
        let e = Event {
            name: EventName::OutageConfirmed,
            scope: Scope::Host,
            at: Rfc3339("2026-12-09T10:20:03Z".into()),
            payload: payload.as_object().unwrap().clone(),
        };
        let got: Json = serde_json::from_str(&event_json(&e, "2026-12-09T10:20:03Z")).unwrap();
        assert_eq!(got, want);
    }

    #[test]
    fn event_matches_contract_example() {
        let payload = json!({"on_battery_for_s":5,"charge":98,"runtime":1180});
        let e = Event {
            name: EventName::OutageConfirmed,
            scope: Scope::Device("server".into()),
            at: Rfc3339("2026-12-09T10:20:03Z".into()),
            payload: payload.as_object().unwrap().clone(),
        };
        let want = doc_example("`rupsd/rack1/server/event`");
        let got: Json = serde_json::from_str(&event_json(&e, "2026-12-09T10:20:03Z")).unwrap();
        assert_eq!(got, want);
    }
}
