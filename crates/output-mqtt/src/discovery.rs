//! Home Assistant discovery: device-based config
//! payloads, one HA device per UPS plus one for the node's policy and
//! actions. All HA metadata (device classes, state classes) lives here.
use crate::publisher::{Publish, Qos};
use crate::topics::{NameError, Topics};
use rupsd_model::registry::{Category, Kind, Registry, ScalarType};
use rupsd_types::{DeviceView, EventName, Flag, PolicyState, Unit};
use serde_json::{Map, Value as Json, json};
use std::collections::BTreeSet;
use std::time::Duration;

/// HA's birth and last-will topic.
pub const HA_STATUS_TOPIC: &str = "homeassistant/status";
/// Upper bound of the random delay before answering a birth message.
pub const BIRTH_MAX_DELAY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct DiscoveryConfig {
    pub topics: Topics,
    /// `outputs.mqtt.entity_prefix`: entity IDs become `<prefix>_<name>` for the device named `ups`
    /// and `<prefix>_<ups>_<name>` for any other, so several UPSes stay apart.
    pub entity_prefix: Option<String>,
    pub heartbeat: Duration,
}

/// True for HA's `online` birth message.
pub fn is_birth(topic: &str, payload: &[u8]) -> bool {
    topic == HA_STATUS_TOPIC && payload == b"online"
}

/// Map a caller-supplied random sample to a delay in `0..=BIRTH_MAX_DELAY`.
pub fn birth_delay(sample: u64) -> Duration {
    let max = BIRTH_MAX_DELAY.as_millis() as u64 + 1;
    Duration::from_millis(sample % max)
}

fn config_topic(id: &str) -> String {
    format!("homeassistant/device/{id}/config")
}

fn msg(topic: String, payload: String) -> Publish {
    Publish {
        topic,
        payload,
        retained: false,
        qos: Qos::AtLeastOnce,
    }
}

/// Config topic of a UPS device.
pub fn device_topic(cfg: &DiscoveryConfig, ups: &str) -> Result<String, NameError> {
    cfg.topics.device(ups)?;
    Ok(config_topic(&format!("rupsd_{}_{ups}", cfg.topics.node())))
}

/// An empty config removes the device from HA.
pub fn removal(cfg: &DiscoveryConfig, ups: &str) -> Result<Publish, NameError> {
    Ok(msg(device_topic(cfg, ups)?, String::new()))
}

/// Lowercase, every run of non-alphanumerics one `_`, none at the ends.
fn ident(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_end_matches('_').to_owned()
}

/// First letter upper, the rest as is.
fn capitalise(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
        .unwrap_or_default()
}

/// Sentence-case label of a snake_case or dotted phrase, `ups` as `UPS`.
/// An action's label. A hook's entry is `hook:<name>`: the hook's own
/// name is kept as written ("Hook stop-vms check").
fn action_label(name: &str) -> String {
    match name.strip_prefix("hook:") {
        Some(h) => format!("Hook {h}"),
        None => sentence(name),
    }
}

fn sentence(phrase: &str) -> String {
    let words: Vec<String> = phrase
        .split(['_', '.', ' ', '-'])
        .filter(|w| !w.is_empty())
        .map(|w| {
            if w == "ups" {
                "UPS".to_owned()
            } else {
                w.to_owned()
            }
        })
        .collect();
    capitalise(&words.join(" "))
}

/// Label overrides of registry variables (the NUT alias would read badly).
fn variable_override(name: &str) -> Option<&'static str> {
    Some(match name {
        "ups.load" => "Load",
        "ups.realpower" => "Real power",
        "ups.realpower.nominal" => "Nominal real power",
        "ups.power" => "Apparent power",
        "ups.power.nominal" => "Nominal power",
        "ups.beeper.status" => "Beeper",
        "ups.delay.shutdown" => "Shutdown delay",
        "ups.delay.start" => "Start delay",
        "ups.delay.reboot" => "Reboot delay",
        "ups.test.result" => "Self-test result",
        "ups.status" => "Power source",
        _ => return None,
    })
}

/// Entity label of a registry variable: an override, else the NUT alias
/// read as words, else the name without `ups.` and with a trailing
/// `.nominal` moved to the front.
pub fn variable_label(name: &str) -> String {
    if let Some(l) = variable_override(name) {
        return l.to_owned();
    }
    if let Some(a) = nut_alias_of(&name.replace('.', "_")) {
        return sentence(&a);
    }
    let base = name.strip_prefix("ups.").unwrap_or(name);
    match base.strip_suffix(".nominal") {
        Some(b) => sentence(&format!("nominal {b}")),
        None => sentence(base),
    }
}

/// Readable label of an enum token: `_` as spaces, first letter upper.
fn token_label(token: &str) -> String {
    capitalise(&token.replace('_', " "))
}

/// A Jinja dict literal mapping each token to its label.
fn label_map(pairs: &[(&str, String)]) -> String {
    let items: Vec<String> = pairs.iter().map(|(t, l)| format!("'{t}': '{l}'")).collect();
    format!("{{{}}}", items.join(", "))
}

fn flag_label(f: Flag) -> &'static str {
    match f {
        Flag::OnLine => "Mains power",
        Flag::OnBattery => "On battery",
        Flag::LowBattery => "Low battery",
        Flag::Charging => "Charging",
        Flag::Discharging => "Discharging",
        Flag::Overload => "Overload",
        Flag::ReplaceBattery => "Replace battery",
        Flag::Bypass => "Bypass",
        Flag::Boost => "Voltage boost",
        Flag::Buck => "Voltage trim",
        Flag::TestInProgress => "Self-test running",
        Flag::Calibrating => "Calibrating",
        Flag::ShutdownImminent => "Shutdown imminent",
        Flag::InternalFailure => "Internal failure",
    }
}

/// HA metadata per canonical name: (device_class, state_class override).
fn ha_meta(name: &str) -> Option<&'static str> {
    Some(match name {
        "battery.charge" => "battery",
        "battery.voltage"
        | "battery.voltage.nominal"
        | "input.voltage"
        | "input.voltage.nominal"
        | "input.transfer.low"
        | "input.transfer.high"
        | "output.voltage"
        | "output.voltage.nominal" => "voltage",
        "input.frequency"
        | "input.frequency.nominal"
        | "output.frequency"
        | "output.frequency.nominal" => "frequency",
        "battery.runtime"
        | "battery.runtime.low"
        | "ups.delay.shutdown"
        | "ups.delay.start"
        | "ups.timer.shutdown"
        | "ups.timer.start" => "duration",
        "ups.realpower" | "ups.realpower.nominal" => "power",
        "ups.power" | "ups.power.nominal" => "apparent_power",
        "ups.temperature" | "battery.temperature" => "temperature",
        "input.current" | "output.current" => "current",
        // battery.capacity (Ah) has no device class: a plain sensor.
        _ => return None,
    })
}

/// Entities that start disabled in HA: the nominal ratings and the shutdown,
/// start and reboot delays. Everything else starts enabled.
fn off_by_default(name: &str) -> bool {
    name.ends_with(".nominal")
        || matches!(
            name,
            "ups.delay.shutdown" | "ups.delay.start" | "ups.delay.reboot"
        )
}

/// Status flags that start disabled: they only repeat the power source.
fn flag_off_by_default(f: Flag) -> bool {
    matches!(
        f,
        Flag::Boost | Flag::Buck | Flag::Discharging | Flag::OnLine
    )
}

/// Variables whose state is seconds but that HA should show in minutes.
fn suggested_unit(name: &str) -> Option<&'static str> {
    matches!(name, "battery.runtime" | "battery.runtime.low").then_some("min")
}

/// Icon of an entity whose device class supplies none.
fn variable_icon(name: &str) -> Option<&'static str> {
    (name == "ups.load").then_some("mdi:gauge")
}

fn flag_icon(f: Flag) -> Option<&'static str> {
    Some(match f {
        Flag::OnBattery => "mdi:battery-alert",
        Flag::Discharging => "mdi:battery-arrow-down",
        Flag::Boost => "mdi:arrow-up-bold",
        Flag::Buck => "mdi:arrow-down-bold",
        _ => return None,
    })
}

/// Event types of the UPS "Power event" and the node "Shutdown event": rupsd
/// event names, published unchanged.
const POWER_EVENTS: [EventName; 5] = [
    EventName::OnBattery,
    EventName::OnLine,
    EventName::LowBattery,
    EventName::CommsLost,
    EventName::CommsRestored,
];
const SHUTDOWN_EVENTS: [EventName; 3] = [
    EventName::ShutdownPending,
    EventName::ShutdownCancelled,
    EventName::ShutdownCommitted,
];

/// HA's MQTT event platform wants JSON with `event_type`; the rupsd event
/// carries its name in `event`. The whole object is passed on, so HA shows
/// the other keys (`mode`, `charge`, ...) as attributes. Other event kinds
/// render empty and are ignored.
fn event_template(types: &[EventName]) -> String {
    let list: Vec<String> = types.iter().map(|t| format!("'{}'", t.as_str())).collect();
    format!(
        "{{% if value_json.event in [{}] %}}{{{{ dict(value_json, event_type=value_json.event) | tojson }}}}{{% endif %}}",
        list.join(", ")
    )
}

/// HA metadata of a device command's button: label, icon and whether it
/// belongs to the config category. `None` for a name rupsd does not know.
fn button_meta(command: &str) -> Option<(&'static str, &'static str, bool)> {
    Some(match command {
        "beeper.mute" => ("Mute beeper", "mdi:volume-off", true),
        "beeper.enable" => ("Enable beeper", "mdi:volume-high", true),
        "beeper.disable" => ("Disable beeper", "mdi:volume-mute", true),
        "test.battery.start.quick" => ("Start battery test", "mdi:battery-sync", false),
        "test.battery.stop" => ("Stop battery test", "mdi:stop-circle-outline", false),
        _ => return None,
    })
}

/// Jinja that binds `a` to the named action's state (empty if absent).
fn action_binding(name: &str) -> String {
    format!(
        "{{% set a = (value_json.actions | selectattr('name', 'eq', '{name}') | list | first | default({{}})) %}}"
    )
}

fn unit_str(u: Unit) -> &'static str {
    match u {
        Unit::V => "V",
        Unit::Hz => "Hz",
        Unit::Percent => "%",
        Unit::Seconds => "s",
        Unit::W => "W",
        Unit::VA => "VA",
        Unit::A => "A",
        Unit::Ah => "Ah",
        Unit::Celsius => "°C",
    }
}

fn flag_class(f: Flag) -> Option<&'static str> {
    match f {
        Flag::OnLine => Some("power"),
        Flag::LowBattery => Some("battery"),
        Flag::Charging => Some("battery_charging"),
        Flag::Overload | Flag::ReplaceBattery | Flag::InternalFailure => Some("problem"),
        _ => None,
    }
}

/// Entity-ID suffix the Home Assistant NUT integration uses for a rupsd key,
/// from `nut-aliases.txt` (source and date in its header). A key not listed has
/// no NUT counterpart: the id then follows the label.
fn nut_alias_of(key: &str) -> Option<String> {
    include_str!("../nut-aliases.txt")
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once('|'))
        .find(|(k, _)| k.trim().replace('.', "_") == key)
        .map(|(_, v)| v.trim().to_owned())
}

struct Ctx<'a> {
    cfg: &'a DiscoveryConfig,
    /// Entity-ID stem: the UPS name, or none for node entities.
    scope: String,
    avail: Json,
    mode_all: bool,
}

impl Ctx<'_> {
    /// `key` names the NUT alias (dots as `_`); `label` is the entity name.
    fn entity(
        &self,
        platform: &str,
        key: &str,
        label: &str,
        unique: &str,
        mut e: Map<String, Json>,
    ) -> Json {
        e.insert("p".into(), json!(platform));
        e.insert("name".into(), json!(label));
        e.insert("unique_id".into(), json!(unique));
        let suffix = match &self.cfg.entity_prefix {
            Some(p) if !p.is_empty() => {
                let alias = nut_alias_of(key).unwrap_or_else(|| ident(label));
                // The device named `ups` (the single-UPS default) and node
                // entities take the bare prefix, as NUT's one UPS did.
                match self.scope.as_str() {
                    "" | "ups" => format!("{p}_{alias}"),
                    ups => format!("{p}_{ups}_{alias}"),
                }
            }
            _ => format!(
                "rupsd_{}_{}_{}",
                self.cfg.topics.node(),
                self.scope,
                ident(label)
            ),
        };
        e.insert(
            "default_entity_id".into(),
            json!(format!("{platform}.{}", ident(&suffix))),
        );
        e.insert("availability".into(), self.avail.clone());
        if self.mode_all {
            e.insert("availability_mode".into(), json!("all"));
        }
        Json::Object(e)
    }
}

fn obj(v: Json) -> Map<String, Json> {
    match v {
        Json::Object(m) => m,
        _ => Map::new(),
    }
}

fn origin() -> Json {
    json!({
        "name": "rupsd",
        "sw_version": env!("CARGO_PKG_VERSION"),
        "url": "https://github.com/jkaberg/rupsd",
    })
}

fn text<'a>(view: &'a DeviceView, name: &str) -> Option<&'a str> {
    match &view.snapshot.as_ref()?.values.get(name)?.v {
        rupsd_types::Scalar::Text(s) => Some(s),
        _ => None,
    }
}

/// Whether two views of one UPS give the same discovery config: the
/// variable names and units, the unknown status flags, the profile and
/// the identity strings. Values change every poll; these almost never.
pub fn same_config_inputs(a: &DeviceView, b: &DeviceView) -> bool {
    let (Some(x), Some(y)) = (&a.snapshot, &b.snapshot) else {
        return a.snapshot.is_none() && b.snapshot.is_none();
    };
    a.name == b.name
        && a.profile == b.profile
        && x.status.unknown == y.status.unknown
        && x.values.len() == y.values.len()
        && x.values
            .iter()
            .zip(&y.values)
            .all(|((ka, va), (kb, vb))| ka == kb && va.unit == vb.unit)
        && ["ups.model", "ups.mfr", "ups.serial", "ups.firmware"]
            .iter()
            .all(|n| text(a, n) == text(b, n))
}

/// Discovery config of one UPS. `None` until it has a snapshot: only the
/// variables the device actually has get entities. `known` are variables seen
/// earlier: they keep their entity when one read lacks them.
pub fn device_config(
    cfg: &DiscoveryConfig,
    view: &DeviceView,
    known: &BTreeSet<String>,
) -> Option<Publish> {
    device_config_with(cfg, view, known, &[])
}

/// As [`device_config`], with a `button` for each of `buttons`: the
/// command names that are opted in over MQTT and that the device's gate
/// would accept (the caller filters; names outside the compiled-in list
/// get no button).
pub fn device_config_with(
    cfg: &DiscoveryConfig,
    view: &DeviceView,
    known: &BTreeSet<String>,
    buttons: &[&str],
) -> Option<Publish> {
    let snap = view.snapshot.as_ref()?;
    let ups = &*view.name;
    let dt = cfg.topics.device(ups).ok()?;
    let node_avail = cfg.topics.availability();
    let both = json!([{"topic": node_avail}, {"topic": dt.availability}]);
    let node_only = json!([{"topic": node_avail}]);
    let expire = cfg.heartbeat.as_secs() * 3;
    let id = format!("rupsd_{}_{ups}", cfg.topics.node());
    let mk = |avail: &Json, all: bool| Ctx {
        cfg,
        scope: ups.to_owned(),
        avail: avail.clone(),
        mode_all: all,
    };
    let vals = mk(&both, true);
    let diag = mk(&node_only, false);
    let uid = |key: &str| format!("{id}_{key}");
    let mut cmps = Map::new();

    let names: BTreeSet<&str> = snap
        .values
        .keys()
        .map(|k| &**k)
        .chain(known.iter().map(String::as_str))
        .collect();
    for name in names {
        let value = snap.values.get(name);
        // `ups.status` is the enum sensor below, from the derived power source.
        if name == "ups.status" {
            continue;
        }
        // Identity strings live in `dev`, not in entities.
        if matches!(name, "ups.mfr" | "ups.model" | "ups.serial") {
            continue;
        }
        let Some(entry) = Registry::builtin().get(name) else {
            continue;
        };
        let key = name.replace('.', "_");
        let mut e = obj(json!({
            "state_topic": dt.state,
            "value_template": format!("{{{{ value_json.get('{name}') }}}}"),
            "expire_after": expire,
        }));
        let unit = value.and_then(|v| v.unit).or(entry.unit);
        if let Some(u) = unit {
            e.insert("unit_of_measurement".into(), json!(unit_str(u)));
        }
        if let Some(dc) = ha_meta(name) {
            e.insert("device_class".into(), json!(dc));
        }
        if entry.kind == Kind::Enum {
            let pairs: Vec<(&str, String)> =
                entry.tokens.iter().map(|t| (*t, token_label(t))).collect();
            e.insert(
                "value_template".into(),
                json!(format!(
                    "{{{{ {}.get(value_json.get('{name}')) }}}}",
                    label_map(&pairs)
                )),
            );
            e.insert("device_class".into(), json!("enum"));
            e.insert(
                "options".into(),
                json!(pairs.iter().map(|(_, l)| l).collect::<Vec<_>>()),
            );
        }
        if let Some(d) = entry.decimals {
            e.insert("suggested_display_precision".into(), json!(d));
        } else if entry.ty == ScalarType::Int && unit.is_some() {
            e.insert("suggested_display_precision".into(), json!(0));
        }
        if let Some(u) = suggested_unit(name) {
            e.insert("suggested_unit_of_measurement".into(), json!(u));
        }
        if let Some(i) = variable_icon(name) {
            e.insert("icon".into(), json!(i));
        }
        if off_by_default(name) {
            e.insert("enabled_by_default".into(), json!(false));
        }
        match entry.category {
            Category::Measurement if matches!(entry.kind, Kind::Gauge | Kind::Counter) => {
                let sc = if entry.kind == Kind::Counter {
                    "total_increasing"
                } else {
                    "measurement"
                };
                e.insert("state_class".into(), json!(sc));
            }
            Category::Config | Category::Diagnostic => {
                e.insert("entity_category".into(), json!("diagnostic"));
            }
            Category::Measurement => {}
        }
        cmps.insert(
            key.clone(),
            vals.entity("sensor", &key, &variable_label(name), &uid(&key), e),
        );
    }

    cmps.insert(
        "ups_status".into(),
        vals.entity(
            "sensor",
            "ups_status",
            &variable_label("ups.status"),
            &uid("ups_status"),
            obj(json!({
                "state_topic": dt.state,
                "value_template": "{% set p = value_json.get('status', {}).get('power') %}{{ {'on_line': 'Mains', 'on_battery': 'Battery'}.get(p) }}",
                "device_class": "enum",
                "icon": "mdi:power-plug",
                "options": ["Mains", "Battery"],
                "expire_after": expire,
            })),
        ),
    );

    for f in Flag::ALL {
        if snap.status.unknown.contains(f) {
            continue;
        }
        let key = format!("status_{}", f.as_str());
        let mut e = obj(json!({
            "state_topic": dt.state,
            "value_template": format!("{{{{ 'ON' if value_json.get('status', {{}}).get('{}') else 'OFF' }}}}", f.as_str()),
            "expire_after": expire,
        }));
        if let Some(dc) = flag_class(f) {
            e.insert("device_class".into(), json!(dc));
        }
        if let Some(i) = flag_icon(f) {
            e.insert("icon".into(), json!(i));
        }
        if flag_off_by_default(f) {
            e.insert("enabled_by_default".into(), json!(false));
        }
        cmps.insert(
            key.clone(),
            vals.entity("binary_sensor", &key, flag_label(f), &uid(&key), e),
        );
    }

    cmps.insert(
        "power_event".into(),
        vals.entity(
            "event",
            "power_event",
            "Power event",
            &uid("power_event"),
            obj(json!({
                "state_topic": dt.event,
                "value_template": event_template(&POWER_EVENTS),
                "event_types": POWER_EVENTS.map(EventName::as_str),
            })),
        ),
    );
    for command in rupsd_types::command::COMMAND_NAMES {
        let key = format!("press_{}", command.replace('.', "_"));
        let Some((label, icon, config)) =
            button_meta(command).filter(|_| buttons.contains(&command))
        else {
            // Not offered: a component holding only its platform removes
            // the button in HA (discovery is not retained, so the entry is
            // sent every time instead of being remembered across restarts).
            cmps.insert(key, json!({"p": "button"}));
            continue;
        };
        // A press carries no nonce (HA's fixed payload), so it goes to its
        // own topic; docs/reference.md says what that gives up.
        let mut e = obj(json!({
            "command_topic": dt.press(command),
            "payload_press": "PRESS",
            "qos": 1,
            "retain": false,
            "icon": icon,
        }));
        if config {
            e.insert("entity_category".into(), json!("config"));
        }
        cmps.insert(
            key.clone(),
            vals.entity("button", &key, label, &uid(&key), e),
        );
    }
    cmps.insert(
        "comms_lost".into(),
        diag.entity(
            "binary_sensor",
            "comms_lost",
            "Communication lost",
            &uid("comms_lost"),
            obj(json!({
                "state_topic": cfg.topics.policy(),
                "value_template": format!(
                    "{{{{ 'ON' if (value_json.sources | selectattr('name', 'eq', '{ups}') | map(attribute='comms') | first | default('ok')) == 'lost' else 'OFF' }}}}"
                ),
                "device_class": "problem",
                "entity_category": "diagnostic",
            })),
        ),
    );
    cmps.insert(
        "needs_intervention".into(),
        diag.entity(
            "binary_sensor",
            "needs_intervention",
            "Needs intervention",
            &uid("needs_intervention"),
            obj(json!({
                "state_topic": dt.meta,
                "value_template": "{{ 'ON' if value_json.lifecycle == 'needs_intervention' else 'OFF' }}",
                "device_class": "problem",
                "entity_category": "diagnostic",
            })),
        ),
    );

    // The model is the display name; a configured name other than the
    // default `ups` is appended so identical units stay apart.
    let display = match text(view, "ups.model") {
        Some(m) if ups == "ups" => m.to_owned(),
        Some(m) => format!("{m} ({ups})"),
        None => ups.to_owned(),
    };
    let mut dev = obj(json!({
        "identifiers": [id],
        "name": display,
        "via_device": format!("rupsd_{}", cfg.topics.node()),
    }));
    if let Some(p) = &view.profile {
        dev.insert("model_id".into(), json!(&*p.0));
    }
    for (k, n) in [
        ("manufacturer", "ups.mfr"),
        ("model", "ups.model"),
        ("serial_number", "ups.serial"),
        ("sw_version", "ups.firmware"),
    ] {
        if let Some(v) = text(view, n) {
            dev.insert(k.into(), json!(v));
        }
    }
    let payload = json!({"dev": dev, "o": origin(), "cmps": cmps});
    Some(msg(device_topic(cfg, ups).ok()?, payload.to_string()))
}

/// Component key of an action's check in the node config. Names that share
/// an ident share the key.
pub fn action_key(name: &str) -> String {
    format!("action_{}_check", ident(name))
}

/// Discovery config of the node device: the policy state and each action's
/// check. Every entity uses the node availability topic only.
pub fn node_config(cfg: &DiscoveryConfig, policy: &PolicyState) -> Publish {
    node_config_with(cfg, policy, &BTreeSet::new())
}

/// [`node_config`], retracting the action checks in `retired` (keys from
/// [`action_key`]): HA keeps a device-discovery component until it gets the
/// key with only its platform. A key that is current is sent in full.
pub fn node_config_with(
    cfg: &DiscoveryConfig,
    policy: &PolicyState,
    retired: &BTreeSet<String>,
) -> Publish {
    let node = cfg.topics.node();
    let id = format!("rupsd_{node}");
    let ctx = Ctx {
        cfg,
        scope: String::new(),
        avail: json!([{"topic": cfg.topics.availability()}]),
        mode_all: false,
    };
    let mut cmps = Map::new();
    cmps.insert(
        "policy".into(),
        ctx.entity(
            "sensor",
            "policy",
            "Shutdown state",
            &format!("{id}_policy"),
            obj(json!({
                "state_topic": cfg.topics.policy(),
                "value_template": "{% set s = 'committed' if value_json.commit else ('countdown' if value_json.countdown else 'idle') %}{{ {'idle': 'Idle', 'countdown': 'Countdown', 'committed': 'Committed'}.get(s) }}",
                "device_class": "enum",
                "icon": "mdi:power",
                "options": ["Idle", "Countdown", "Committed"],
                "entity_category": "diagnostic",
                // The hooks, as attributes: no
                // secret is ever in the policy payload.
                "json_attributes_topic": cfg.topics.policy(),
                "json_attributes_template": "{{ {'hooks': value_json.hooks | default([]), 'hooks_truncated': value_json.hooks_truncated | default(false)} | tojson }}",
            })),
        ),
    );
    cmps.insert(
        "config_invalid".into(),
        ctx.entity(
            "binary_sensor",
            "config_invalid",
            "Configuration",
            &format!("{id}_config_invalid"),
            obj(json!({
                "state_topic": cfg.topics.policy(),
                "value_template": "{% set ns = namespace(bad=false) %}{% for k, h in (value_json.health | default({})).items() %}{% if (k == 'config' or k.startswith('device.')) and h.get('state', 'ok') != 'ok' %}{% set ns.bad = true %}{% endif %}{% endfor %}{{ 'ON' if ns.bad else 'OFF' }}",
                "device_class": "problem",
                "entity_category": "diagnostic",
            })),
        ),
    );
    for a in &policy.actions {
        let key = action_key(&a.name);
        cmps.insert(
            key.clone(),
            ctx.entity(
                "binary_sensor",
                &key,
                &format!("{} check", action_label(&a.name)),
                &format!("{id}_{key}"),
                obj(json!({
                    "state_topic": cfg.topics.policy(),
                    "value_template": format!(
                        "{}{{{{ 'ON' if (a.enabled and not a.check.ok) else 'OFF' }}}}",
                        action_binding(&a.name)
                    ),
                    "device_class": "problem",
                    "entity_category": "diagnostic",
                })),
            ),
        );
    }
    for key in retired {
        if !cmps.contains_key(key) {
            cmps.insert(key.clone(), json!({"p": "binary_sensor"}));
        }
    }
    cmps.insert(
        "armed".into(),
        ctx.entity(
            "binary_sensor",
            "armed",
            "Shutdown armed",
            &format!("{id}_armed"),
            obj(json!({
                "state_topic": cfg.topics.policy(),
                // The runner's own gate, published as `armed` in the policy.
                "value_template": "{{ 'ON' if value_json.get('armed', false) else 'OFF' }}",
                "icon": "mdi:shield-check",
                "entity_category": "diagnostic",
            })),
        ),
    );
    cmps.insert(
        "shutdown_event".into(),
        ctx.entity(
            "event",
            "shutdown_event",
            "Shutdown event",
            &format!("{id}_shutdown_event"),
            obj(json!({
                "state_topic": cfg.topics.event(),
                "value_template": event_template(&SHUTDOWN_EVENTS),
                "event_types": SHUTDOWN_EVENTS.map(EventName::as_str),
            })),
        ),
    );
    let payload = json!({
        "dev": {
            "identifiers": [id],
            "name": format!("rupsd {node}"),
            "manufacturer": "rupsd",
            "model": "rupsd daemon",
            "sw_version": env!("CARGO_PKG_VERSION"),
        },
        "o": origin(),
        "cmps": cmps,
    });
    msg(config_topic(&id), payload.to_string())
}
