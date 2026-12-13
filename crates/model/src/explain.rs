//! `rupsd explain`: every effective setting and variable spec with the layer
//! that set it, plus the flags a user should see. Pure: callers resolve settings and pass the
//! result in.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Map, Value};

use crate::profile_db::How;
use crate::settings::{EffectiveSettings, Layer, SettingValue};
use crate::variables::Layer as VarLayer;

const CHARGE: &str = "battery.charge";
const RUNTIME: &str = "battery.runtime";
const MEANS: &str = "status.online_discharging_means";
const STAGE_ORDER: [&str; 7] = [
    "from",
    "invalid",
    "valid",
    "transform",
    "value",
    "derive",
    "fallback",
];

/// One variable-spec layer, lowest first, with its label (profile id or
/// the user file).
#[derive(Debug, Clone, Copy)]
pub struct SpecLayer<'a> {
    pub label: &'a str,
    pub layer: Layer,
    pub vars: &'a VarLayer,
}

/// Everything `report` reads.
#[derive(Debug, Clone, Copy)]
pub struct ExplainInput<'a> {
    pub device: &'a str,
    pub profile: Option<&'a str>,
    pub how: How,
    /// Host scope (`policy.accept_derived`, `actions.poweroff.*`).
    pub host: &'a EffectiveSettings,
    pub settings: &'a EffectiveSettings,
    pub spec_layers: &'a [SpecLayer<'a>],
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProfileLine {
    pub id: String,
    /// `pinned`, `matched` or `generic`.
    pub how: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SettingLine {
    pub key: String,
    /// `device` or `host`.
    pub scope: String,
    pub value: String,
    pub layer: String,
    pub file: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StageLine {
    pub stage: String,
    pub value: Value,
    pub layer: String,
    pub file: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct VariableLine {
    pub name: String,
    pub stages: Vec<StageLine>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Flag {
    pub severity: String,
    pub code: String,
    pub key: String,
    pub message: String,
}

/// The meta `explain` field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Summary {
    pub inactive_thresholds: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExplainReport {
    pub device: String,
    pub profile: Option<ProfileLine>,
    pub settings: Vec<SettingLine>,
    pub variables: Vec<VariableLine>,
    pub flags: Vec<Flag>,
    pub summary: Summary,
}

fn layer_name(l: Layer) -> &'static str {
    match l {
        Layer::Builtin => "B",
        Layer::Profile => "P",
        Layer::User => "U",
        Layer::Runtime => "R",
    }
}

/// Merged variable spec with the label of the layer behind every key.
#[derive(Default)]
struct Merged {
    keys: Map<String, Value>,
    from: BTreeMap<String, (Layer, String)>,
}

fn merge(layers: &[SpecLayer<'_>]) -> BTreeMap<String, Merged> {
    let mut acc: BTreeMap<String, Merged> = BTreeMap::new();
    for l in layers {
        for (name, entry) in &l.vars.variables {
            let Value::Object(m) = entry else { continue };
            if m.get("remove") == Some(&Value::Bool(true)) {
                acc.remove(name);
                continue;
            }
            let cur = acc.entry(name.clone()).or_default();
            for (k, v) in m {
                let (key, append) = match k.strip_suffix('+') {
                    Some(b) => (b.to_owned(), true),
                    None => (k.clone(), false),
                };
                if v.is_null() {
                    cur.keys.remove(&key);
                    cur.from.remove(&key);
                    continue;
                }
                match (append, cur.keys.get_mut(&key), v) {
                    (true, Some(Value::Array(have)), Value::Array(add)) => {
                        have.extend(add.iter().cloned());
                    }
                    _ => {
                        cur.keys.insert(key.clone(), v.clone());
                    }
                }
                cur.from.insert(key, (l.layer, l.label.to_owned()));
            }
        }
    }
    acc
}

fn variable_lines(merged: &BTreeMap<String, Merged>) -> Vec<VariableLine> {
    merged
        .iter()
        .map(|(name, m)| {
            let mut stages = Vec::new();
            let mut keys: Vec<&String> = m.keys.keys().collect();
            keys.sort_by_key(|k| {
                STAGE_ORDER
                    .iter()
                    .position(|s| s == k)
                    .unwrap_or(STAGE_ORDER.len())
            });
            for k in keys {
                let (layer, file) = m
                    .from
                    .get(k)
                    .map_or(("?".to_owned(), String::new()), |(l, f)| {
                        (layer_name(*l).to_owned(), f.clone())
                    });
                stages.push(StageLine {
                    stage: k.clone(),
                    value: m.keys[k].clone(),
                    layer,
                    file,
                });
            }
            VariableLine {
                name: name.clone(),
                stages,
            }
        })
        .collect()
}

/// A threshold input is inactive when it has no spec, is set to `ignore`, or
/// is derived without being listed in `policy.accept_derived`.
fn inactive(merged: &BTreeMap<String, Merged>, accept: &[String], name: &str) -> bool {
    let Some(m) = merged.get(name) else {
        return true;
    };
    if m.keys.get("policy").and_then(Value::as_str) == Some("ignore") {
        return true;
    }
    let derived_only = m.keys.contains_key("derive")
        && !m.keys.contains_key("from")
        && !m.keys.contains_key("value");
    derived_only && !accept.iter().any(|a| a == name)
}

/// How long a shutdown takes once committed: the power-off action chain
/// (3 attempts, 7 s of backoff and one fallback attempt),
/// `host_stop_time`, and `budget`, the longest wait for `shutdown`
/// hooks or host sync. The one sum every runtime floor is checked against.
pub fn shutdown_time(
    attempt_timeout: Duration,
    host_stop_time: Duration,
    budget: Duration,
) -> Duration {
    attempt_timeout
        .saturating_mul(4)
        .saturating_add(Duration::from_secs(7))
        .saturating_add(host_stop_time)
        .saturating_add(budget)
}

fn secs_of(s: &EffectiveSettings, key: &str) -> Option<Duration> {
    s.duration(key)
}

fn flag(code: &str, key: &str, message: String) -> Flag {
    Flag {
        severity: "warning".into(),
        code: code.into(),
        key: key.into(),
        message,
    }
}

/// Build the report.
///
/// TODO (not implemented yet):
/// - the two worst-case shutdown latencies;
/// - the poweroff fallback statement, command or none;
/// - which last-good copy is in use (needs the daemon);
/// - active runtime overrides (needs the daemon).
pub fn report(inp: &ExplainInput<'_>) -> ExplainReport {
    let line = |k: &String, r: &crate::settings::Resolved, scope: &str| SettingLine {
        key: k.clone(),
        scope: scope.into(),
        value: r.value.to_string(),
        layer: layer_name(r.layer).into(),
        file: r.source.clone(),
    };
    let mut settings: Vec<SettingLine> = inp
        .settings
        .values
        .iter()
        .map(|(k, r)| line(k, r, "device"))
        .collect();
    settings.extend(
        inp.host
            .values
            .iter()
            .filter(|(k, _)| !inp.settings.values.contains_key(*k))
            .map(|(k, r)| line(k, r, "host")),
    );
    let merged = merge(inp.spec_layers);
    let accept: Vec<String> = match inp.host.get("policy.accept_derived").map(|r| &r.value) {
        Some(SettingValue::List(l)) => l.clone(),
        _ => vec![],
    };
    let mut flags = Vec::new();
    if let Some(res) = inp.settings.get(MEANS)
        && matches!(&res.value, SettingValue::List(l) if l.iter().any(|x| x == "on_battery"))
    {
        flags.push(flag(
            "discharging_means_on_battery",
            MEANS,
            "on line + discharging maps to on_battery: the guard is overridden".into(),
        ));
    }
    let mut inactive_thresholds = Vec::new();
    for name in [CHARGE, RUNTIME] {
        if inactive(&merged, &accept, name) {
            inactive_thresholds.push(name.to_owned());
        }
    }
    if !inactive_thresholds.iter().any(|n| n == CHARGE)
        && inactive_thresholds.iter().any(|n| n == RUNTIME)
        && inp.settings.get("policy.charge_low").is_some()
    {
        flags.push(flag(
            "charge_low_without_runtime",
            "policy.charge_low",
            format!("{RUNTIME} is not usable: only the charge threshold guards this device"),
        ));
    }
    for n in &inactive_thresholds {
        flags.push(flag(
            "inactive_threshold",
            n,
            format!("{n} cannot feed a threshold (no spec, ignored, or derived and not accepted)"),
        ));
    }
    // TODO: this cannot fire from the CLI yet. The `actions.poweroff.*` keys
    // are not in `KeyRegistry` (they live in rupsd-action-host poweroff.rs), so
    // the host scope never carries them.
    if let (Some(low), Some(stop), Some(att)) = (
        secs_of(inp.settings, "policy.runtime_low"),
        secs_of(inp.host, "actions.poweroff.host_stop_time"),
        secs_of(inp.host, "actions.poweroff.attempt_timeout"),
    ) {
        let floor = shutdown_time(att, stop, Duration::ZERO);
        if low < floor {
            flags.push(flag(
                "runtime_low_below_chain",
                "policy.runtime_low",
                format!(
                    "{}s is below the action chain plus host_stop_time ({}s)",
                    low.as_secs(),
                    floor.as_secs()
                ),
            ));
        }
    }
    ExplainReport {
        device: inp.device.to_owned(),
        profile: inp.profile.map(|id| ProfileLine {
            id: id.to_owned(),
            how: match inp.how {
                How::Pinned => "pinned",
                How::Matched => "matched",
                How::Generic => "generic",
            }
            .to_owned(),
        }),
        settings,
        variables: variable_lines(&merged),
        flags,
        summary: Summary {
            inactive_thresholds,
        },
    }
}

impl ExplainReport {
    /// Keep only `key` and keys below it (`key.`), in settings, variables
    /// and flags. The summary is unchanged.
    pub fn filter(&mut self, key: &str) {
        let hit = |k: &str| k == key || k.strip_prefix(key).is_some_and(|r| r.starts_with('.'));
        self.settings = std::mem::take(&mut self.settings)
            .into_iter()
            .filter(|s| hit(&s.key))
            .collect();
        self.variables = std::mem::take(&mut self.variables)
            .into_iter()
            .filter(|v| hit(&v.name))
            .collect();
        self.flags = std::mem::take(&mut self.flags)
            .into_iter()
            .filter(|f| hit(&f.key))
            .collect();
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_default()
    }

    /// One line per key: `key = value  [layer: file]`.
    pub fn to_text(&self) -> String {
        let mut o = String::new();
        let _ = writeln!(o, "device {}", self.device);
        if let Some(p) = &self.profile {
            let _ = writeln!(o, "profile = {} ({})", p.id, p.how);
        }
        o.push_str("\nsettings\n");
        for s in &self.settings {
            let _ = write!(o, "{} = {}  [{}: {}]", s.key, s.value, s.layer, s.file);
            if s.scope == "host" {
                o.push_str("  (host)");
            }
            o.push('\n');
        }
        o.push_str("\nvariables\n");
        for v in &self.variables {
            for st in &v.stages {
                let _ = write!(
                    o,
                    "{}.{} = {}  [{}: {}]",
                    v.name, st.stage, st.value, st.layer, st.file
                );
                o.push('\n');
            }
        }
        if !self.flags.is_empty() {
            o.push_str("\nflags\n");
            for f in &self.flags {
                let _ = writeln!(o, "{} {}: {} ({})", f.severity, f.code, f.message, f.key);
            }
        }
        o
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::Profile;
    use crate::settings::{DeviceInputs, KeyRegistry, UserConfig, resolve_device, resolve_host};

    fn profile(id: &str, body: &str) -> Profile {
        Profile::from_yaml(&format!(
            "schema: 1\nprofile_version: 1\nid: {id}\ndriver: fake\n{body}fake: {{}}\n"
        ))
        .unwrap()
    }

    fn run(p: &Profile, user: &str, how: How) -> ExplainReport {
        let mut reg = KeyRegistry::core();
        reg.add_driver("fake", vec![]).unwrap();
        let u = UserConfig::from_yaml(&format!("schema: 1\n{user}"), "rupsd.yaml").unwrap();
        let host = resolve_host(&reg, &u, "rupsd.yaml").unwrap();
        let chain = [p];
        let eff = resolve_device(
            &reg,
            &host,
            &DeviceInputs {
                name: "d",
                driver: "fake",
                chain: &chain,
                user: &u,
                user_source: "rupsd.yaml",
            },
        )
        .unwrap();
        let pv = VarLayer::from_profile(p);
        let uv = VarLayer::from_device(&u.devices["d"]);
        let layers = [
            SpecLayer {
                label: &p.id,
                layer: Layer::Profile,
                vars: &pv,
            },
            SpecLayer {
                label: "rupsd.yaml",
                layer: Layer::User,
                vars: &uv,
            },
        ];
        report(&ExplainInput {
            device: "d",
            profile: Some(&p.id),
            how,
            host: &host,
            settings: &eff,
            spec_layers: &layers,
        })
    }

    const USER: &str = "devices:\n  d:\n    driver: fake\n";
    const VARS: &str = "variables:\n  battery.charge:\n    from: [{ path: raw.fake.c }]\n";

    #[test]
    fn lists_every_effective_setting_with_its_layer() {
        let p = profile("p", "settings:\n  policy.charge_low: 40\n");
        let r = run(&p, USER, How::Matched);
        let line = |k: &str| r.settings.iter().find(|s| s.key == k).unwrap();
        assert_eq!(line("policy.charge_low").layer, "P");
        assert_eq!(line("policy.charge_low").file, "p");
        assert_eq!(line("policy.runtime_low").layer, "B");
        let text = r.to_text();
        assert!(text.contains("policy.charge_low = 40  [P: p]"), "{text}");
    }

    #[test]
    fn a_line_carries_its_layer_and_file_and_nothing_more() {
        let p = profile("p", &format!("settings:\n  policy.charge_low: 40\n{VARS}"));
        let u = "devices:\n  d:\n    driver: fake\n    policy.charge_low: 50\n";
        let r = run(&p, u, How::Matched);
        let v: Value = serde_json::from_str(&r.to_json()).unwrap();
        let line = v["settings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["key"] == "policy.charge_low")
            .unwrap();
        let keys: Vec<&String> = line.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["file", "key", "layer", "scope", "value"]);
        let var = &v["variables"][0];
        let keys: Vec<&String> = var.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["name", "stages"]);
        assert!(r.flags.iter().all(|f| f.code != "overrides_verified"));
        let text = r.to_text();
        assert!(
            text.lines()
                .any(|l| l == "policy.charge_low = 50  [U: rupsd.yaml]"),
            "{text}"
        );
    }

    #[test]
    fn pinned_profile_is_shown_as_pinned() {
        let p = profile("p", "");
        let r = run(&p, USER, How::Pinned);
        assert!(r.to_text().contains("profile = p (pinned)"));
    }

    #[test]
    fn variable_stages_name_the_layer_that_set_them() {
        let p = profile("p", VARS);
        let u = "devices:\n  d:\n    driver: fake\n    variables:\n      battery.charge:\n        policy: use\n";
        let r = run(&p, u, How::Matched);
        let v = r
            .variables
            .iter()
            .find(|v| v.name == "battery.charge")
            .unwrap();
        let st = |n: &str| v.stages.iter().find(|s| s.stage == n).unwrap();
        assert_eq!(
            (st("from").layer.as_str(), st("from").file.as_str()),
            ("P", "p")
        );
        assert_eq!(st("policy").layer, "U");
    }

    /// Apparent power, temperatures, currents and capacity are explained
    /// like any variable: the layer of each stage.
    #[test]
    fn power_temperature_current_and_capacity_are_explained() {
        let names = [
            "ups.power",
            "ups.temperature",
            "battery.temperature",
            "input.current",
            "output.current",
            "battery.capacity",
        ];
        let mut body = String::from("variables:\n");
        for n in names {
            body.push_str(&format!("  {n}:\n    from: [{{ path: raw.fake.{n} }}]\n"));
        }
        let p = profile("p", &body);
        let r = run(&p, USER, How::Matched);
        for n in names {
            let v = r.variables.iter().find(|v| v.name == n).unwrap();
            let from = v.stages.iter().find(|s| s.stage == "from").unwrap();
            assert_eq!((from.layer.as_str(), from.file.as_str()), ("P", "p"), "{n}");
        }
    }

    #[test]
    fn means_on_battery_and_missing_runtime_are_flagged() {
        let p = profile(
            "p",
            &format!("status:\n  online_discharging_means: [on_battery]\n{VARS}"),
        );
        let r = run(&p, USER, How::Matched);
        let codes: Vec<_> = r.flags.iter().map(|f| f.code.as_str()).collect();
        assert!(codes.contains(&"discharging_means_on_battery"), "{codes:?}");
        assert!(codes.contains(&"charge_low_without_runtime"), "{codes:?}");
        assert_eq!(r.summary.inactive_thresholds, ["battery.runtime"]);
    }

    #[test]
    fn derived_threshold_input_is_inactive_unless_accepted() {
        let body = "variables:\n  battery.charge:\n    from: [{ path: raw.fake.c }]\n  battery.runtime:\n    derive: { fn: product, inputs: [battery.charge] }\n";
        let p = profile("p", body);
        let r = run(&p, USER, How::Matched);
        assert_eq!(r.summary.inactive_thresholds, ["battery.runtime"]);
        let u = "policy:\n  accept_derived: [battery.runtime]\ndevices:\n  d:\n    driver: fake\n";
        let r = run(&p, u, How::Matched);
        assert!(r.summary.inactive_thresholds.is_empty());
    }

    #[test]
    fn key_filter_keeps_the_key_and_its_children() {
        let p = profile("p", VARS);
        let mut r = run(&p, USER, How::Matched);
        r.filter("policy.charge_low");
        assert_eq!(r.settings.len(), 1);
        assert!(r.variables.is_empty());
        let mut r = run(&p, USER, How::Matched);
        r.filter("poll");
        assert!(r.settings.iter().all(|s| s.key.starts_with("poll.")));
        assert!(!r.settings.is_empty());
    }

    #[test]
    fn json_summary_matches_the_meta_shape() {
        let p = profile("p", VARS);
        let r = run(&p, USER, How::Matched);
        let v: Value = serde_json::from_str(&r.to_json()).unwrap();
        assert_eq!(
            v["summary"],
            serde_json::json!({"inactive_thresholds": ["battery.runtime"]})
        );
    }

    #[test]
    fn host_scope_settings_are_listed_with_their_scope() {
        let p = profile("p", "");
        let u = "policy:\n  deadtime: 90s\ndevices:\n  d:\n    driver: fake\n";
        let r = run(&p, u, How::Matched);
        let line = |k: &str| r.settings.iter().find(|s| s.key == k).unwrap();
        assert_eq!(line("policy.deadtime").scope, "host");
        assert_eq!(line("policy.deadtime").layer, "U");
        assert_eq!(line("policy.charge_low").scope, "device");
        assert_eq!(
            r.settings
                .iter()
                .filter(|s| s.key == "policy.charge_low")
                .count(),
            1
        );
        assert!(r.to_text().contains("policy.deadtime = 90s"));
        let v: Value = serde_json::from_str(&r.to_json()).unwrap();
        assert!(
            v["settings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["scope"] == "host")
        );
    }

    #[test]
    fn user_replacing_a_profile_stage_is_attributed_to_the_user() {
        let p = profile("p", VARS);
        let u = "devices:\n  d:\n    driver: fake\n    variables:\n      battery.charge:\n        from: [{ path: raw.fake.other }]\n";
        let r = run(&p, u, How::Matched);
        let v = r
            .variables
            .iter()
            .find(|v| v.name == "battery.charge")
            .unwrap();
        let from = v.stages.iter().find(|s| s.stage == "from").unwrap();
        assert_eq!(
            (from.layer.as_str(), from.file.as_str()),
            ("U", "rupsd.yaml")
        );
        assert!(from.value.to_string().contains("other"));
    }

    #[test]
    fn runtime_low_below_the_action_chain_is_flagged_when_known() {
        let mut reg = KeyRegistry::core();
        reg.add_driver("fake", vec![]).unwrap();
        let p = profile("p", VARS);
        let u = UserConfig::from_yaml(&format!("schema: 1\n{USER}"), "rupsd.yaml").unwrap();
        let mut host = resolve_host(&reg, &u, "rupsd.yaml").unwrap();
        let mk = |s| crate::settings::Resolved {
            value: SettingValue::Duration(Duration::from_secs(s)),
            layer: Layer::User,
            source: "rupsd.yaml".into(),
        };
        host.values
            .insert("actions.poweroff.host_stop_time".into(), mk(60));
        host.values
            .insert("actions.poweroff.attempt_timeout".into(), mk(15));
        let mut eff = EffectiveSettings::default();
        eff.values.insert("policy.runtime_low".into(), mk(60));
        let pv = VarLayer::from_profile(&p);
        let layers = [SpecLayer {
            label: "p",
            layer: Layer::Profile,
            vars: &pv,
        }];
        let r = report(&ExplainInput {
            device: "d",
            profile: None,
            how: How::Generic,
            host: &host,
            settings: &eff,
            spec_layers: &layers,
        });
        assert!(r.flags.iter().any(|f| f.code == "runtime_low_below_chain"));
    }
}
