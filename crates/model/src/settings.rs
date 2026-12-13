//! Settings resolution with provenance and bounds (see docs/settings.md). The core declares only the generic keys; drivers, actions and
//! outputs extend the [`KeyRegistry`] with their own specs at startup.
//!
//! Device scope resolves per device: built-in < profile (generic, families
//! root first, model) < user (`device_defaults`, then `devices.<name>`).
//! Host scope resolves built-in < user. The runtime layer is reserved
//! ([`Layer::Runtime`]) and not loaded yet.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use crate::profile::{Profile, removed_key};
use crate::yaml::{YamlError, from_yaml_str, parse_duration};

/// Where a value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Layer {
    Builtin,
    Profile,
    User,
    /// Reserved (Next): never loaded.
    Runtime,
}

impl fmt::Display for Layer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Layer::Builtin => "B",
            Layer::Profile => "P",
            Layer::User => "U",
            Layer::Runtime => "R",
        })
    }
}

/// Whether a key is resolved per device or once per host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scope {
    Device,
    Host,
}

/// Layer sets.
pub const L_BPUR: &[Layer] = &[Layer::Builtin, Layer::Profile, Layer::User, Layer::Runtime];
pub const L_BPU: &[Layer] = &[Layer::Builtin, Layer::Profile, Layer::User];
pub const L_PU: &[Layer] = &[Layer::Profile, Layer::User];
pub const L_BU: &[Layer] = &[Layer::Builtin, Layer::User];
pub const L_BUR: &[Layer] = &[Layer::Builtin, Layer::User, Layer::Runtime];

/// A resolved setting value.
#[derive(Debug, Clone, PartialEq)]
pub enum SettingValue {
    Duration(Duration),
    Int(i64),
    Bool(bool),
    Str(String),
    List(Vec<String>),
    Argv(Vec<String>),
    Path(String),
    /// Owner-validated structure (`KeyType::Structured`).
    Structured(Value),
}

impl fmt::Display for SettingValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SettingValue::Duration(d) if d.subsec_millis() == 0 => write!(f, "{}s", d.as_secs()),
            SettingValue::Duration(d) => write!(f, "{}ms", d.as_millis()),
            SettingValue::Int(n) => write!(f, "{n}"),
            SettingValue::Bool(b) => write!(f, "{b}"),
            SettingValue::Str(s) | SettingValue::Path(s) => f.write_str(s),
            SettingValue::List(v) | SettingValue::Argv(v) => write!(f, "[{}]", v.join(", ")),
            SettingValue::Structured(v) => write!(f, "{v}"),
        }
    }
}

impl SettingValue {
    fn order(&self, other: &SettingValue) -> Option<Ordering> {
        match (self, other) {
            (SettingValue::Duration(a), SettingValue::Duration(b)) => Some(a.cmp(b)),
            (SettingValue::Int(a), SettingValue::Int(b)) => Some(a.cmp(b)),
            _ => None,
        }
    }
}

/// Length and character rules for a string key.
#[derive(Debug, Clone, Copy)]
pub struct StringRule {
    pub min_len: usize,
    pub max_len: usize,
    pub allowed: Option<fn(char) -> bool>,
}

/// Value type of a key.
#[derive(Debug, Clone)]
pub enum KeyType {
    Duration,
    Int,
    Bool,
    Enum(&'static [&'static str]),
    String(StringRule),
    /// List of names; `Some` restricts the members.
    List(Option<&'static [&'static str]>),
    Argv,
    Path,
    /// Any YAML structure (e.g. a list of maps such as a driver's
    /// descriptor patches), validated by the key's owner.
    Structured(fn(&Value) -> Result<(), String>),
}

/// Inclusive bounds for `Int` and `Duration` keys.
#[derive(Debug, Clone, Default)]
pub struct Bounds {
    pub min: Option<SettingValue>,
    pub max: Option<SettingValue>,
}

/// Declaration of one key.
#[derive(Debug, Clone)]
pub struct KeySpec {
    pub key: String,
    pub ty: KeyType,
    pub default: Option<SettingValue>,
    pub bounds: Bounds,
    pub layers: &'static [Layer],
    pub scope: Scope,
    /// The driver that declares a device-scope key; `None` = generic.
    pub owner: Option<String>,
    /// Read before the device matches: a profile sets it under `pre_match:`,
    /// never under `settings:`.
    pub pre_match_only: bool,
}

impl KeySpec {
    pub fn new(key: &str, ty: KeyType, scope: Scope, layers: &'static [Layer]) -> KeySpec {
        KeySpec {
            key: key.into(),
            ty,
            default: None,
            bounds: Bounds::default(),
            layers,
            scope,
            owner: None,
            pre_match_only: false,
        }
    }

    pub fn pre_match_only(mut self) -> KeySpec {
        self.pre_match_only = true;
        self
    }

    pub fn default(mut self, v: SettingValue) -> KeySpec {
        self.default = Some(v);
        self
    }

    pub fn min(mut self, v: SettingValue) -> KeySpec {
        self.bounds.min = Some(v);
        self
    }

    pub fn max(mut self, v: SettingValue) -> KeySpec {
        self.bounds.max = Some(v);
        self
    }

    /// Parse and bound-check `v` for this key. The error text names the bound.
    pub fn parse(&self, v: &Value) -> Result<SettingValue, String> {
        let strings = |what: &str| -> Result<Vec<String>, String> {
            let items = v.as_array().ok_or_else(|| format!("expected {what}"))?;
            items
                .iter()
                .map(|i| {
                    i.as_str()
                        .map(String::from)
                        .ok_or_else(|| format!("expected {what} of strings"))
                })
                .collect()
        };
        let val = match &self.ty {
            KeyType::Duration => {
                let s = v.as_str().ok_or("expected a duration such as 2s")?;
                SettingValue::Duration(parse_duration(s).map_err(|e| e.to_string())?)
            }
            KeyType::Int => SettingValue::Int(v.as_i64().ok_or("expected an integer")?),
            KeyType::Bool => SettingValue::Bool(v.as_bool().ok_or("expected true or false")?),
            KeyType::Enum(opts) => {
                let s = v.as_str().ok_or("expected a string")?;
                if !opts.contains(&s) {
                    return Err(format!("{s:?} is not one of {}", opts.join("/")));
                }
                SettingValue::Str(s.into())
            }
            KeyType::String(rule) => {
                let s = v.as_str().ok_or("expected a string")?;
                let n = s.chars().count();
                if n < rule.min_len || n > rule.max_len {
                    return Err(format!(
                        "length {n} outside {}-{} characters",
                        rule.min_len, rule.max_len
                    ));
                }
                if let Some(ok) = rule.allowed
                    && !s.chars().all(ok)
                {
                    return Err(format!("{s:?} has characters outside the allowed set"));
                }
                SettingValue::Str(s.into())
            }
            KeyType::List(members) => {
                let items = strings("a list")?;
                if let Some(ms) = members
                    && let Some(bad) = items.iter().find(|i| !ms.contains(&i.as_str()))
                {
                    return Err(format!("{bad:?} is not one of {}", ms.join("/")));
                }
                SettingValue::List(items)
            }
            KeyType::Argv => {
                let items = strings("an argv list")?;
                if items.first().is_none_or(String::is_empty) {
                    return Err("argv must start with a program".into());
                }
                SettingValue::Argv(items)
            }
            KeyType::Path => {
                let s = v.as_str().ok_or("expected a path")?;
                if s.is_empty() {
                    return Err("path is empty".into());
                }
                SettingValue::Path(s.into())
            }
            KeyType::Structured(check) => {
                check(v)?;
                SettingValue::Structured(v.clone())
            }
        };
        if let Some(min) = &self.bounds.min
            && val.order(min) == Some(Ordering::Less)
        {
            return Err(format!("{val} is below the minimum {min}"));
        }
        if let Some(max) = &self.bounds.max
            && val.order(max) == Some(Ordering::Greater)
        {
            return Err(format!("{val} is above the maximum {max}"));
        }
        Ok(val)
    }
}

/// A load error naming the key, the layer and source, and the reason.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{key} [{layer} {origin}]: {message}")]
pub struct SettingsError {
    pub key: String,
    pub layer: Layer,
    pub origin: String,
    pub message: String,
}

/// Registration failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("key {key}: {reason}")]
pub struct RegisterError {
    pub key: String,
    pub reason: String,
}

/// Why a cross-key check failed: the keys involved and the message.
pub type CrossFailure = (Vec<String>, String);

/// Cross-key check run after a device resolves: `(host, device)`. An
/// implementation crate adds checks that need its own specs here. A failure
/// names the keys involved so the error can carry their provenance.
pub type CrossCheck =
    Box<dyn Fn(&EffectiveSettings, &EffectiveSettings) -> Result<(), CrossFailure> + Send + Sync>;

/// First segments the core owns; no driver, output or action may take them.
const RESERVED_PREFIXES: &[&str] = &[
    "policy",
    "poll",
    "lifecycle",
    "status",
    "self_test",
    "identity",
    "node",
    "runtime",
    "diagnostics",
    "power_value",
    "devices",
    "device_defaults",
    "drivers",
    "outputs",
    "actions",
    // Structural names in profiles and device entries.
    "variables",
    "commands",
    "capabilities",
    "match",
    "pre_match",
    "profile",
    "driver",
    "connection",
    "schema",
    "settings",
];

/// All declared keys.
#[derive(Default)]
pub struct KeyRegistry {
    specs: BTreeMap<(Scope, String), KeySpec>,
    cross: Vec<CrossCheck>,
}

impl fmt::Debug for KeyRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyRegistry")
            .field("keys", &self.specs.len())
            .field("cross_checks", &self.cross.len())
            .finish()
    }
}

fn secs(n: u64) -> SettingValue {
    SettingValue::Duration(Duration::from_secs(n))
}
fn ms(n: u64) -> SettingValue {
    SettingValue::Duration(Duration::from_millis(n))
}
fn int(n: i64) -> SettingValue {
    SettingValue::Int(n)
}

fn node_char(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-'
}

impl KeyRegistry {
    /// The generic keys only.
    pub fn core() -> KeyRegistry {
        use KeyType as T;
        use Scope::{Device as D, Host as H};
        let dur = |k, s, l, def: SettingValue, lo: SettingValue, hi: Option<SettingValue>| {
            let mut spec = KeySpec::new(k, T::Duration, s, l).default(def).min(lo);
            spec.bounds.max = hi;
            spec
        };
        let opt_dur = |k, lo: SettingValue, hi: SettingValue| {
            KeySpec::new(k, T::Duration, H, L_BU).min(lo).max(hi)
        };
        let specs = vec![
            KeySpec::new("lifecycle.reopen_after_failures", T::Int, D, L_BPU)
                .default(int(4))
                .min(int(1))
                .max(int(20)),
            dur(
                "poll.interval",
                D,
                L_BPUR,
                secs(5),
                secs(1),
                Some(secs(100)),
            ),
            dur(
                "poll.on_battery_interval",
                D,
                L_BPUR,
                secs(2),
                secs(1),
                Some(secs(100)),
            ),
            dur(
                "poll.full_every",
                D,
                L_BPU,
                secs(60),
                secs(5),
                Some(secs(3600)),
            ),
            KeySpec::new("poll.cycle_budget", T::Duration, D, L_BPU).min(ms(200)),
            dur(
                "status.lb_debounce",
                D,
                L_BPU,
                secs(3),
                secs(0),
                Some(secs(60)),
            ),
            KeySpec::new("status.ignore_device_lb", T::Bool, D, L_PU)
                .default(SettingValue::Bool(false)),
            dur(
                "self_test.hold_max",
                D,
                L_BPU,
                secs(60),
                secs(10),
                Some(secs(300)),
            ),
            KeySpec::new(
                "status.online_discharging_means",
                T::List(Some(&["on_battery", "test_in_progress", "calibrating"])),
                D,
                L_PU,
            )
            .default(SettingValue::List(vec!["calibrating".into()])),
            KeySpec::new("identity.serial_is_garbage", T::Bool, D, L_PU)
                .default(SettingValue::Bool(false)),
            KeySpec::new(
                "identity.model_name",
                T::String(StringRule {
                    min_len: 1,
                    max_len: 64,
                    allowed: None,
                }),
                D,
                L_PU,
            ),
            KeySpec::new("policy.charge_low", T::Int, D, L_BPUR)
                .default(int(30))
                .min(int(10))
                .max(int(90)),
            dur(
                "policy.runtime_low",
                D,
                L_BPUR,
                secs(300),
                secs(60),
                Some(secs(1800)),
            ),
            KeySpec::new("power_value", T::Int, D, L_BU)
                .default(int(1))
                .min(int(0))
                .max(int(16)),
            // Host scope.
            KeySpec::new(
                "node",
                T::String(StringRule {
                    min_len: 1,
                    max_len: 32,
                    allowed: Some(node_char),
                }),
                H,
                L_BU,
            ),
            KeySpec::new(
                "runtime",
                T::Enum(&["auto", "systemd", "docker", "plain"]),
                H,
                L_BU,
            )
            .default(SettingValue::Str("auto".into())),
            KeySpec::new("policy.min_supplies", T::Int, H, L_BU)
                .min(int(1))
                .max(int(16)),
            dur(
                "policy.stale_after",
                H,
                L_BU,
                secs(15),
                secs(3),
                Some(secs(300)),
            ),
            dur(
                "policy.deadtime",
                H,
                L_BU,
                secs(30),
                secs(5),
                Some(secs(300)),
            ),
            dur(
                "policy.ob_confirm",
                H,
                L_BU,
                secs(5),
                secs(0),
                Some(secs(60)),
            ),
            dur("policy.grace", H, L_BU, secs(0), secs(0), Some(secs(3600))),
            dur("policy.settle", H, L_BU, secs(10), secs(0), Some(secs(300))),
            dur(
                "policy.threshold_hold",
                H,
                L_BU,
                secs(5),
                secs(0),
                Some(secs(60)),
            ),
            KeySpec::new("policy.accept_derived", T::List(None), H, L_BU)
                .default(SettingValue::List(vec![])),
            opt_dur("policy.max_on_battery", secs(60), secs(86_400)),
            opt_dur("policy.blind_on_line_after", secs(600), secs(7 * 86_400)),
            KeySpec::new("policy.charge_low", T::Int, H, L_BUR)
                .default(int(30))
                .min(int(10))
                .max(int(90)),
            dur(
                "policy.runtime_low",
                H,
                L_BUR,
                secs(300),
                secs(60),
                Some(secs(1800)),
            ),
            KeySpec::new("diagnostics.ring_size", T::Int, H, L_BU)
                .default(int(256))
                .min(int(16))
                .max(int(4096)),
        ];
        let mut reg = KeyRegistry::default();
        for s in specs {
            reg.specs.insert((s.scope, s.key.clone()), s);
        }
        reg
    }

    /// Validate every group, then insert all of them (all or nothing).
    fn add(
        &mut self,
        owner: Option<&str>,
        groups: Vec<(String, Vec<KeySpec>)>,
    ) -> Result<(), RegisterError> {
        let fail = |key: &str, reason: String| RegisterError {
            key: key.into(),
            reason,
        };
        let mut seen = BTreeSet::new();
        for (prefix, specs) in &groups {
            let dotted = format!("{prefix}.");
            for s in specs {
                if !s.key.starts_with(&dotted) {
                    return Err(fail(&s.key, format!("does not belong under {dotted}")));
                }
                if self.specs.contains_key(&(s.scope, s.key.clone()))
                    || !seen.insert((s.scope, s.key.clone()))
                {
                    return Err(fail(&s.key, "already registered".into()));
                }
            }
        }
        for (_, specs) in groups {
            for mut s in specs {
                s.owner = owner.map(String::from);
                self.specs.insert((s.scope, s.key.clone()), s);
            }
        }
        Ok(())
    }

    /// Driver keys: device scope under `<driver>.`, host scope under
    /// `drivers.<driver>.`. A driver may not take a core prefix as its name.
    pub fn add_driver(&mut self, driver: &str, specs: Vec<KeySpec>) -> Result<(), RegisterError> {
        if RESERVED_PREFIXES.contains(&driver) {
            return Err(RegisterError {
                key: driver.into(),
                reason: "driver name is a core prefix".into(),
            });
        }
        let (host, device): (Vec<_>, Vec<_>) =
            specs.into_iter().partition(|s| s.scope == Scope::Host);
        self.add(
            Some(driver),
            vec![
                (driver.to_owned(), device),
                (format!("drivers.{driver}"), host),
            ],
        )
    }

    /// Output keys under `outputs.<name>.`.
    pub fn add_output(&mut self, name: &str, specs: Vec<KeySpec>) -> Result<(), RegisterError> {
        self.add(None, vec![(format!("outputs.{name}"), specs)])
    }

    /// Action keys under `actions.<name>.`.
    pub fn add_action(&mut self, name: &str, specs: Vec<KeySpec>) -> Result<(), RegisterError> {
        self.add(None, vec![(format!("actions.{name}"), specs)])
    }

    /// Add a cross-key check that needs specs the core does not know.
    pub fn add_cross_check(&mut self, check: CrossCheck) {
        self.cross.push(check);
    }

    pub fn get(&self, scope: Scope, key: &str) -> Option<&KeySpec> {
        self.specs.get(&(scope, key.to_owned()))
    }

    fn specs(&self, scope: Scope) -> impl Iterator<Item = &KeySpec> {
        self.specs.values().filter(move |s| s.scope == scope)
    }
}

/// One effective value with its provenance.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    pub value: SettingValue,
    pub layer: Layer,
    /// File or profile id.
    pub source: String,
}

/// Resolved settings of one device or of the host.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EffectiveSettings {
    pub values: BTreeMap<String, Resolved>,
}

impl EffectiveSettings {
    pub fn get(&self, key: &str) -> Option<&Resolved> {
        self.values.get(key)
    }

    pub fn duration(&self, key: &str) -> Option<Duration> {
        match self.values.get(key)?.value {
            SettingValue::Duration(d) => Some(d),
            _ => None,
        }
    }

    pub fn int(&self, key: &str) -> Option<i64> {
        match self.values.get(key)?.value {
            SettingValue::Int(n) => Some(n),
            _ => None,
        }
    }
}

/// One `devices.<name>` entry of `rupsd.yaml`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeviceEntry {
    pub driver: Option<String>,
    pub match_block: Option<Value>,
    pub connection: Option<Value>,
    pub profile: Option<String>,
    /// Setting keys, flattened to dotted names.
    pub settings: BTreeMap<String, Value>,
    /// `variables`, `capabilities` and status flag specs: typed by later
    /// stages.
    pub structured: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawUser {
    schema: i64,
    #[serde(default)]
    node: Option<Value>,
    #[serde(default)]
    runtime: Option<Value>,
    #[serde(default)]
    policy: BTreeMap<String, Value>,
    #[serde(default)]
    diagnostics: BTreeMap<String, Value>,
    #[serde(default)]
    device_defaults: BTreeMap<String, Value>,
    #[serde(default)]
    devices: BTreeMap<String, BTreeMap<String, Value>>,
    #[serde(default)]
    drivers: BTreeMap<String, BTreeMap<String, Value>>,
    #[serde(default)]
    outputs: BTreeMap<String, BTreeMap<String, Value>>,
    #[serde(default)]
    actions: BTreeMap<String, BTreeMap<String, Value>>,
}

/// `rupsd.yaml` load failure.
#[derive(Debug, thiserror::Error)]
pub enum UserConfigError {
    #[error(transparent)]
    Yaml(#[from] YamlError),
    #[error("unsupported schema {0}, expected 1")]
    Schema(i64),
    #[error("{0}")]
    Settings(SettingsError),
}

/// Typed `rupsd.yaml`. Driver, output and action maps are dynamic and are
/// validated against the registry, not by serde types.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UserConfig {
    /// Host-scope keys, flattened (`node`, `policy.*`, `drivers.<d>.*`, ...).
    pub host: BTreeMap<String, Value>,
    pub device_defaults: BTreeMap<String, Value>,
    pub devices: BTreeMap<String, DeviceEntry>,
    /// `actions.hooks.<name>`, as written. They are a list of user-named
    /// entries, not keys of the registry; the daemon checks them.
    pub hooks: BTreeMap<String, Value>,
    /// `outputs.<name>.users`, as written, per output: user-named entries,
    /// checked by the output.
    pub output_users: BTreeMap<String, Value>,
    /// Host keys set by a `RUPSD_*` variable, with its origin label
    /// (`env RUPSD_NODE`); see [`crate::env`].
    pub env: BTreeMap<String, String>,
}

const STATUS_SETTINGS: &[&str] = &[
    "lb_debounce",
    "ignore_device_lb",
    "online_discharging_means",
];

/// Status flag names; everything else under `status:`
/// must be a status setting.
const STATUS_FLAGS: &[&str] = &[
    "on_line",
    "on_battery",
    "low_battery",
    "charging",
    "discharging",
    "overload",
    "replace_battery",
    "bypass",
    "boost",
    "buck",
    "test_in_progress",
    "calibrating",
    "shutdown_imminent",
    "internal_failure",
];

enum StatusName {
    Flag,
    Setting,
}

fn er_name(e: &crate::variables::VariablesError) -> String {
    match e {
        crate::variables::VariablesError::Spec { name, .. } => name.clone(),
        _ => String::new(),
    }
}

fn status_name(name: &str) -> Result<StatusName, String> {
    if STATUS_SETTINGS.contains(&name) {
        Ok(StatusName::Setting)
    } else if STATUS_FLAGS.contains(&name) {
        Ok(StatusName::Flag)
    } else {
        Err(format!(
            "{name:?} is neither a status flag ({}) nor a status setting ({})",
            STATUS_FLAGS.join("/"),
            STATUS_SETTINGS.join("/")
        ))
    }
}

pub(crate) fn flatten(prefix: &str, v: &Value, out: &mut Vec<(String, Value)>) {
    match v {
        Value::Object(m) => {
            for (k, v) in m {
                let key = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                flatten(&key, v, out);
            }
        }
        leaf => out.push((prefix.to_owned(), leaf.clone())),
    }
}

fn flat_map(
    prefix: &str,
    m: &BTreeMap<String, Value>,
    source: &str,
    out: &mut BTreeMap<String, Value>,
) -> Result<(), SettingsError> {
    for (k, v) in m {
        let key = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        let mut items = Vec::new();
        flatten(&key, v, &mut items);
        for (k, v) in items {
            if out.insert(k.clone(), v).is_some() {
                return Err(SettingsError {
                    key: k,
                    layer: Layer::User,
                    origin: source.into(),
                    message: "set twice (flat and nested spelling)".into(),
                });
            }
        }
    }
    Ok(())
}

impl UserConfig {
    /// Parse `rupsd.yaml` text; `source` labels errors.
    pub fn from_yaml(text: &str, source: &str) -> Result<UserConfig, UserConfigError> {
        let raw: RawUser = from_yaml_str(text)?;
        if raw.schema != 1 {
            return Err(UserConfigError::Schema(raw.schema));
        }
        let fail = UserConfigError::Settings;
        let mut cfg = UserConfig::default();
        let mut raw = raw;
        if let Some(hooks) = raw.actions.remove("hooks") {
            cfg.hooks = hooks;
        }
        for (name, m) in &mut raw.outputs {
            if let Some(u) = m.remove("users") {
                cfg.output_users.insert(name.clone(), u);
            }
        }
        let top: BTreeMap<String, Value> = [("node", raw.node), ("runtime", raw.runtime)]
            .into_iter()
            .filter_map(|(k, v)| v.map(|v| (k.to_owned(), v)))
            .collect();
        flat_map("", &top, source, &mut cfg.host).map_err(fail)?;
        flat_map("policy", &raw.policy, source, &mut cfg.host).map_err(fail)?;
        flat_map("diagnostics", &raw.diagnostics, source, &mut cfg.host).map_err(fail)?;
        for (prefix, group) in [
            ("drivers", raw.drivers),
            ("outputs", raw.outputs),
            ("actions", raw.actions),
        ] {
            for (name, m) in group {
                flat_map(&format!("{prefix}.{name}"), &m, source, &mut cfg.host).map_err(fail)?;
            }
        }
        let dd = split_entry(&raw.device_defaults, source).map_err(|mut e| {
            e.key = format!("device_defaults.{}", e.key);
            fail(e)
        })?;
        if let Some(k) = dd.structured.keys().next() {
            return Err(fail(SettingsError {
                key: format!("device_defaults.{k}"),
                layer: Layer::User,
                origin: source.into(),
                message: "device_defaults holds setting keys only; put variables and status flags under devices.<name>".into(),
            }));
        }
        cfg.device_defaults = dd.settings;
        for (name, m) in raw.devices {
            let mut m = m;
            let take = |m: &mut BTreeMap<String, Value>, k: &str| m.remove(k);
            let text = |m: &mut BTreeMap<String, Value>, k: &str| match take(m, k) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(s)) => Ok(Some(s)),
                Some(_) => Err(fail(SettingsError {
                    key: format!("devices.{name}.{k}"),
                    layer: Layer::User,
                    origin: source.into(),
                    message: "expected a string".into(),
                })),
            };
            let driver = text(&mut m, "driver")?;
            let profile = text(&mut m, "profile")?;
            let match_block = take(&mut m, "match");
            let connection = take(&mut m, "connection");
            let mut e = split_entry(&m, source).map_err(fail)?;
            e.driver = driver;
            e.profile = profile;
            e.match_block = match_block;
            e.connection = connection;
            cfg.devices.insert(name, e);
        }
        Ok(cfg)
    }
}

/// Whether a `commands` key in a device entry holds a profile-style
/// command spec (`write`/`value`) rather than an allow-list.
fn is_command_spec(key: &str, v: &Value) -> bool {
    let spec =
        |m: &serde_json::Map<String, Value>| m.contains_key("write") || m.contains_key("value");
    if key.ends_with(".write") || key.ends_with(".value") {
        return true;
    }
    match v {
        Value::Object(m) if spec(m) => true,
        Value::Object(m) => m.values().any(|e| matches!(e, Value::Object(e) if spec(e))),
        _ => false,
    }
}

fn split_entry(m: &BTreeMap<String, Value>, source: &str) -> Result<DeviceEntry, SettingsError> {
    let mut e = DeviceEntry::default();
    let mut settings = BTreeMap::new();
    // Status flag specs from both spellings, folded into one map.
    let mut status_flags = serde_json::Map::new();
    let bad = |key: String, message: String| SettingsError {
        key,
        layer: Layer::User,
        origin: source.into(),
        message,
    };
    for (k, v) in m {
        let base = k.split('.').next().unwrap_or(k);
        match base {
            "commands" => {
                let message = if is_command_spec(k, v) {
                    "removed: user config maps no commands; put the mapping in a profile under \
                     profiles.d and drop this key"
                } else {
                    "removed: a command the profile offers runs without an allow-list; drop this key"
                };
                return Err(bad(k.clone(), message.into()));
            }
            "variables" | "capabilities" => {
                let mut v = v.clone();
                if k == "variables"
                    && let Some(obj) = v.as_object()
                {
                    let mut vars: BTreeMap<String, serde_json::Value> =
                        obj.iter().map(|(a, b)| (a.clone(), b.clone())).collect();
                    crate::variables::normalise_enum_literals(
                        "user config",
                        &mut vars,
                        crate::registry::Registry::builtin(),
                    )
                    .map_err(|er| bad(format!("variables.{}", er_name(&er)), er.to_string()))?;
                    v = serde_json::Value::Object(vars.into_iter().collect());
                }
                e.structured.insert(k.clone(), v);
            }
            "status" if k == "status" => {
                let Some(obj) = v.as_object() else {
                    return Err(bad("status".into(), "status must be a mapping".into()));
                };
                let mut keys = BTreeMap::new();
                for (n, v) in obj {
                    match status_name(n).map_err(|m| bad(format!("status.{n}"), m))? {
                        StatusName::Flag => {
                            if status_flags.insert(n.clone(), v.clone()).is_some() {
                                return Err(bad(
                                    format!("status.{n}"),
                                    "status flag set twice".into(),
                                ));
                            }
                        }
                        StatusName::Setting => {
                            keys.insert(n.clone(), v.clone());
                        }
                    }
                }
                flat_map("status", &keys, source, &mut settings)?;
            }
            "status" => {
                let name = k["status.".len()..].split('.').next().unwrap_or("");
                match status_name(name).map_err(|m| bad(k.clone(), m))? {
                    StatusName::Flag => {
                        if k != &format!("status.{name}") {
                            return Err(bad(
                                k.clone(),
                                format!("write the spec as status.{name}: {{...}}"),
                            ));
                        }
                        if status_flags.insert(name.to_string(), v.clone()).is_some() {
                            return Err(bad(k.clone(), "status flag set twice".into()));
                        }
                    }
                    StatusName::Setting => {
                        let one = BTreeMap::from([(k.clone(), v.clone())]);
                        flat_map("", &one, source, &mut settings)?;
                    }
                }
            }
            _ => {
                let one = BTreeMap::from([(k.clone(), v.clone())]);
                flat_map("", &one, source, &mut settings)?;
            }
        }
    }
    if !status_flags.is_empty() {
        e.structured
            .insert("status".into(), Value::Object(status_flags));
    }
    e.settings = settings;
    Ok(e)
}

struct Applier<'a> {
    reg: &'a KeyRegistry,
    scope: Scope,
    driver: Option<&'a str>,
    out: EffectiveSettings,
    errors: Vec<SettingsError>,
}

impl<'a> Applier<'a> {
    fn new(reg: &'a KeyRegistry, scope: Scope, driver: Option<&'a str>) -> Self {
        let mut out = EffectiveSettings::default();
        for s in reg.specs(scope) {
            let usable = s.owner.is_none() || s.owner.as_deref() == driver;
            if let (true, Some(d)) = (usable, &s.default) {
                out.values.insert(
                    s.key.clone(),
                    Resolved {
                        value: d.clone(),
                        layer: Layer::Builtin,
                        source: "built-in".into(),
                    },
                );
            }
        }
        Applier {
            reg,
            scope,
            driver,
            out,
            errors: vec![],
        }
    }

    fn err(&mut self, key: &str, layer: Layer, source: &str, message: String) {
        self.errors.push(SettingsError {
            key: key.into(),
            layer,
            origin: source.into(),
            message,
        });
    }

    fn apply(&mut self, layer: Layer, source: &str, key: &str, raw: &Value) {
        let Some(spec) = self.reg.get(self.scope, key) else {
            let message = match (self.scope, self.reg.get(Scope::Host, key)) {
                (Scope::Device, Some(_)) => "host-scope key, not allowed per device".to_owned(),
                (Scope::Device, None) => {
                    format!("not declared by driver {}", self.driver.unwrap_or("?"))
                }
                (Scope::Host, _) => "not a declared host key".to_owned(),
            };
            return self.err(key, layer, source, message);
        };
        if let Some(owner) = &spec.owner
            && Some(owner.as_str()) != self.driver
            && self.scope == Scope::Device
        {
            let msg = format!("not declared by driver {}", self.driver.unwrap_or("?"));
            return self.err(key, layer, source, msg);
        }
        if !spec.layers.contains(&layer) {
            let allowed: Vec<String> = spec.layers.iter().map(Layer::to_string).collect();
            let msg = format!(
                "may not be set in layer {layer} (allowed: {})",
                allowed.join(" ")
            );
            return self.err(key, layer, source, msg);
        }
        let value = match spec.parse(raw) {
            Ok(v) => v,
            Err(m) => return self.err(key, layer, source, m),
        };
        self.out.values.insert(
            key.into(),
            Resolved {
                value,
                layer,
                source: source.into(),
            },
        );
    }

    /// Apply a profile-style map: bare values or `{ value }`.
    fn apply_profile_map(&mut self, p: &Profile, entries: &BTreeMap<String, Value>) {
        for (k, v) in entries {
            let mut items = Vec::new();
            flatten_entries(k, v, &mut items);
            for (key, v) in items {
                let v = match v {
                    Ok(v) => v,
                    Err(m) => {
                        self.err(&key, Layer::Profile, &p.id, m);
                        continue;
                    }
                };
                if self
                    .reg
                    .get(self.scope, &key)
                    .is_some_and(|s| s.pre_match_only)
                {
                    self.err(
                        &key,
                        Layer::Profile,
                        &p.id,
                        "is read before the device matches; set it under pre_match:, not settings:"
                            .into(),
                    );
                    continue;
                }
                self.apply(Layer::Profile, &p.id, &key, &v);
            }
        }
    }

    /// A profile's `status:` settings and `identity:` fields, resolved like
    /// the user side's. Flags are typed by a later stage.
    fn apply_status_and_identity(&mut self, p: &Profile) {
        for (name, v) in &p.status_flags {
            match status_name(name) {
                Ok(StatusName::Flag) => {}
                Ok(StatusName::Setting) => {
                    let mut items = Vec::new();
                    flatten_entries(&format!("status.{name}"), v, &mut items);
                    for (key, v) in items {
                        match v {
                            Ok(v) => self.apply(Layer::Profile, &p.id, &key, &v),
                            Err(m) => self.err(&key, Layer::Profile, &p.id, m),
                        }
                    }
                }
                Err(m) => self.err(&format!("status.{name}"), Layer::Profile, &p.id, m),
            }
        }
        if let Some(b) = p.identity.serial_is_garbage {
            let v = Value::Bool(b);
            self.apply(Layer::Profile, &p.id, "identity.serial_is_garbage", &v);
        }
        if let Some(n) = &p.identity.model_name {
            let v = Value::String(n.clone());
            self.apply(Layer::Profile, &p.id, "identity.model_name", &v);
        }
    }

    /// `device_defaults`: keys of another driver are skipped, not errors, and
    /// undeclared ones are reported once by [`resolve_host`].
    fn apply_device_defaults(&mut self, source: &str, entries: &BTreeMap<String, Value>) {
        for (k, v) in entries {
            let usable = self
                .reg
                .get(Scope::Device, k)
                .is_some_and(|s| s.owner.is_none() || s.owner.as_deref() == self.driver);
            if usable {
                self.apply(Layer::User, source, k, v);
            }
        }
    }

    fn apply_user(&mut self, source: &str, entries: &BTreeMap<String, Value>) {
        for (k, v) in entries {
            self.apply(Layer::User, source, k, v);
        }
    }

    fn finish(self) -> Result<EffectiveSettings, Vec<SettingsError>> {
        if self.errors.is_empty() {
            Ok(self.out)
        } else {
            Err(self.errors)
        }
    }
}

/// A flattened profile key: its value, or why the entry is refused.
type Flat = (String, Result<Value, String>);

fn flatten_entries(prefix: &str, v: &Value, out: &mut Vec<Flat>) {
    if let Value::Object(m) = v {
        let is_entry = m.contains_key("value")
            && m.keys()
                .all(|k| matches!(k.as_str(), "value" | "reason" | "evidence"));
        if is_entry {
            // `{ value }`; `reason` and `evidence` beside it were removed.
            let v = match m.keys().find(|k| k.as_str() != "value") {
                None => Ok(m["value"].clone()),
                Some(k) => Err(removed_key("", k)),
            };
            out.push((prefix.to_owned(), v));
        } else {
            for (k, v) in m {
                flatten_entries(&format!("{prefix}.{k}"), v, out);
            }
        }
    } else {
        out.push((prefix.to_owned(), Ok(v.clone())));
    }
}

fn cross_err(key: &str, r: &Resolved, message: String) -> SettingsError {
    SettingsError {
        key: key.into(),
        layer: r.layer,
        origin: r.source.clone(),
        message,
    }
}

/// Resolve the host scope (B < U). `source` labels the user file.
pub fn resolve_host(
    reg: &KeyRegistry,
    user: &UserConfig,
    source: &str,
) -> Result<EffectiveSettings, Vec<SettingsError>> {
    let mut a = Applier::new(reg, Scope::Host, None);
    for (k, v) in &user.host {
        let origin = user.env.get(k).map_or(source, String::as_str);
        a.apply(Layer::User, origin, k, v);
    }
    let mut errors = a.errors;
    errors.extend(check_device_defaults(reg, user, source));
    if !errors.is_empty() {
        return Err(errors);
    }
    let out = a.out;
    if let (Some(dead), Some(stale)) = (
        out.duration("policy.deadtime"),
        out.duration("policy.stale_after"),
    ) && dead < stale
    {
        let r = &out.values["policy.deadtime"];
        return Err(vec![cross_err(
            "policy.deadtime",
            r,
            format!(
                "{} is below policy.stale_after {}",
                r.value, out.values["policy.stale_after"].value
            ),
        )]);
    }
    Ok(out)
}

/// Validate `device_defaults` against the union of declared device keys,
/// independent of any device.
fn check_device_defaults(reg: &KeyRegistry, user: &UserConfig, source: &str) -> Vec<SettingsError> {
    let mut errors = Vec::new();
    for (k, v) in &user.device_defaults {
        let fail = |message: String| SettingsError {
            key: format!("device_defaults.{k}"),
            layer: Layer::User,
            origin: source.into(),
            message,
        };
        let Some(spec) = reg.get(Scope::Device, k) else {
            let m = if reg.get(Scope::Host, k).is_some() {
                "host-scope key, not allowed per device"
            } else {
                "not declared by any driver"
            };
            errors.push(fail(m.into()));
            continue;
        };
        if !spec.layers.contains(&Layer::User) {
            errors.push(fail("may not be set in layer U".into()));
        } else if let Err(m) = spec.parse(v) {
            errors.push(fail(m));
        }
    }
    errors
}

/// Inputs for one device.
#[derive(Debug)]
pub struct DeviceInputs<'a> {
    pub name: &'a str,
    pub driver: &'a str,
    /// Profile chain, root first (generic, families, model), as
    /// `ProfileDb::chain` returns it. Empty = no profile.
    pub chain: &'a [&'a Profile],
    pub user: &'a UserConfig,
    pub user_source: &'a str,
}

/// Resolve one device: B < P generic < P families < P model < U
/// (`device_defaults`, then `devices.<name>`). Keys that also exist at host
/// scope take the host user value below the profile layers.
pub fn resolve_device(
    reg: &KeyRegistry,
    host: &EffectiveSettings,
    inp: &DeviceInputs<'_>,
) -> Result<EffectiveSettings, Vec<SettingsError>> {
    let mut a = Applier::new(reg, Scope::Device, Some(inp.driver));
    for (k, r) in &host.values {
        if r.layer == Layer::User && reg.get(Scope::Device, k).is_some() {
            a.out.values.insert(k.clone(), r.clone());
        }
    }
    for p in inp.chain {
        // The matched profile's own pre_match values are its effective ones.
        for (k, e) in &p.pre_match {
            a.apply(Layer::Profile, &p.id, k, &e.value);
        }
        a.apply_profile_map(p, &p.settings);
        a.apply_status_and_identity(p);
    }
    a.apply_device_defaults(inp.user_source, &inp.user.device_defaults);
    if let Some(e) = inp.user.devices.get(inp.name) {
        a.apply_user(inp.user_source, &e.settings);
    }
    let mut out = a.finish()?;
    check_device(reg, host, &mut out).map(|()| out)
}

/// Quick reports besides the status one that the freshness check allows
/// for (a descriptor with more is the profile author's to keep fresh).
const QUICK_OTHER_REPORTS: u32 = 3;

/// How old a fast value can get on battery: a poll
/// takes at most `cycle_budget` and the status report is read first, so
/// the other quick reports are read in turn, at least one per poll. With
/// up to [`QUICK_OTHER_REPORTS`] of them, one value is read at the latest
/// after that many polls (each an on-battery interval plus a cycle) plus
/// the cycle that reads it. The load check holds this to `stale_after`;
/// the worker gives a device command on battery only what is left.
#[must_use]
pub fn fast_value_worst(
    on_battery_interval: core::time::Duration,
    cycle_budget: core::time::Duration,
) -> core::time::Duration {
    on_battery_interval
        .saturating_add(cycle_budget)
        .saturating_mul(QUICK_OTHER_REPORTS)
        .saturating_add(cycle_budget)
}

fn check_device(
    reg: &KeyRegistry,
    host: &EffectiveSettings,
    out: &mut EffectiveSettings,
) -> Result<(), Vec<SettingsError>> {
    let mut errors = Vec::new();
    let intervals = ["poll.interval", "poll.on_battery_interval"];
    let shortest = intervals
        .iter()
        .filter_map(|k| out.duration(k).map(|d| (*k, d)))
        .min_by_key(|(_, d)| *d);
    if !out.values.contains_key("poll.cycle_budget")
        && let Some((_, s)) = shortest
    {
        out.values.insert(
            "poll.cycle_budget".into(),
            Resolved {
                value: SettingValue::Duration(s.min(Duration::from_secs(2))),
                layer: Layer::Builtin,
                source: "built-in".into(),
            },
        );
    }
    if let Some(stale) = host.duration("policy.stale_after") {
        for k in intervals {
            if let Some(d) = out.duration(k)
                && d.checked_mul(3).is_none_or(|x| x > stale)
            {
                errors.push(cross_err(
                    k,
                    &out.values[k],
                    format!("{d:?} exceeds policy.stale_after/3 ({stale:?}/3)"),
                ));
            }
        }
    }
    if let (Some(b), Some((sk, s))) = (out.duration("poll.cycle_budget"), shortest)
        && b > s
    {
        errors.push(cross_err(
            "poll.cycle_budget",
            &out.values["poll.cycle_budget"],
            format!("{b:?} exceeds the shortest poll interval {sk} ({s:?})"),
        ));
    }
    // A fast value must be refreshable within `stale_after` (see
    // `fast_value_worst`).
    if let (Some(stale), Some(ob), Some(b)) = (
        host.duration("policy.stale_after"),
        out.duration("poll.on_battery_interval"),
        out.duration("poll.cycle_budget"),
    ) {
        let worst = fast_value_worst(ob, b);
        if worst > stale {
            errors.push(cross_err(
                "poll.on_battery_interval",
                &out.values["poll.on_battery_interval"],
                format!(
                    "a fast value can age {worst:?} (poll.on_battery_interval {ob:?} plus \
                     poll.cycle_budget {b:?}, for {QUICK_OTHER_REPORTS} quick reports besides \
                     status, plus one cycle), over policy.stale_after {stale:?}"
                ),
            ));
        }
    }
    for check in &reg.cross {
        if let Err((keys, message)) = check(host, out) {
            let prov = |k: &String| match out.values.get(k).or_else(|| host.values.get(k)) {
                Some(r) => format!("{k} [{} {}]", r.layer, r.source),
                None => k.clone(),
            };
            let named: Vec<String> = keys.iter().map(prov).collect();
            let first = keys
                .first()
                .and_then(|k| out.values.get(k).or_else(|| host.values.get(k)));
            errors.push(SettingsError {
                key: keys.join(", "),
                layer: first.map_or(Layer::User, |r| r.layer),
                origin: first.map_or_else(|| "check".into(), |r| r.source.clone()),
                message: format!("{message} ({})", named.join(", ")),
            });
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use KeyType as T;
    use Scope::{Device as D, Host as H};

    fn fake_registry() -> KeyRegistry {
        let mut r = KeyRegistry::core();
        r.add_driver(
            "fake",
            vec![
                KeySpec::new("fake.depth", T::Int, D, L_BPU)
                    .default(int(3))
                    .min(int(1))
                    .max(int(10)),
                KeySpec::new("fake.mode", T::Enum(&["a", "b"]), D, L_BPU),
                KeySpec::new("fake.delay", T::Duration, D, L_BPU)
                    .min(ms(0))
                    .max(secs(1)),
                KeySpec::new("drivers.fake.rescan", T::Duration, H, L_BU)
                    .min(ms(200))
                    .max(secs(5)),
            ],
        )
        .unwrap();
        r.add_driver("other", vec![KeySpec::new("other.x", T::Int, D, L_BPU)])
            .unwrap();
        r.add_output(
            "fake",
            vec![
                KeySpec::new(
                    "outputs.fake.host",
                    T::String(StringRule {
                        min_len: 1,
                        max_len: 64,
                        allowed: None,
                    }),
                    H,
                    L_BU,
                ),
                KeySpec::new("outputs.fake.port", T::Int, H, L_BU)
                    .min(int(1))
                    .max(int(65535)),
            ],
        )
        .unwrap();
        r.add_action(
            "fake",
            vec![
                KeySpec::new("actions.fake.enabled", T::Bool, H, L_BU)
                    .default(SettingValue::Bool(false)),
            ],
        )
        .unwrap();
        r
    }

    fn profile(id: &str, settings: &str) -> Profile {
        Profile::from_yaml(&format!(
            "schema: 1\nprofile_version: 1\nid: {id}\ndriver: fake\nsettings:\n{settings}\nfake: {{}}\n"
        ))
        .unwrap()
    }

    fn user(text: &str) -> UserConfig {
        UserConfig::from_yaml(&format!("schema: 1\n{text}"), "rupsd.yaml").unwrap()
    }

    fn device(
        reg: &KeyRegistry,
        chain: &[&Profile],
        u: &UserConfig,
        name: &str,
    ) -> Result<EffectiveSettings, Vec<SettingsError>> {
        let host = resolve_host(reg, u, "rupsd.yaml")?;
        resolve_device(
            reg,
            &host,
            &DeviceInputs {
                name,
                driver: "fake",
                chain,
                user: u,
                user_source: "rupsd.yaml",
            },
        )
    }

    fn msgs(e: &[SettingsError]) -> String {
        e.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ")
    }

    #[test]
    fn defaults_are_builtin() {
        let reg = fake_registry();
        let s = device(&reg, &[], &user(""), "d").unwrap();
        let r = s.get("fake.depth").unwrap();
        assert_eq!((r.layer, &r.value), (Layer::Builtin, &SettingValue::Int(3)));
        assert_eq!(
            s.duration("poll.cycle_budget"),
            Some(Duration::from_secs(2))
        );
        assert!(s.get("other.x").is_none());
    }

    #[test]
    fn precedence_and_provenance() {
        let reg = fake_registry();
        let g = profile("gen", "  fake.depth: 4\n  poll.interval: 2s");
        let f = profile("fam", "  fake.depth: { value: 5 }\n  poll.interval: 3s");
        let m = profile("mod", "  poll.interval: 4s");
        let u = user(
            "device_defaults:\n  poll.interval: 5s\n  fake.depth: 6\ndevices:\n  d:\n    fake: { depth: 7 }\n",
        );
        let s = device(&reg, &[&g, &f, &m], &u, "d").unwrap();
        assert_eq!(s.int("fake.depth"), Some(7));
        assert_eq!(s.get("fake.depth").unwrap().layer, Layer::User);
        assert_eq!(s.duration("poll.interval"), Some(Duration::from_secs(5)));
        // other device: device_defaults still beat the profiles
        let s2 = device(&reg, &[&g, &f, &m], &u, "e").unwrap();
        assert_eq!(s2.int("fake.depth"), Some(6));
        // without user: model > family > generic, provenance kept
        let s3 = device(&reg, &[&g, &f, &m], &user(""), "d").unwrap();
        assert_eq!(s3.duration("poll.interval"), Some(Duration::from_secs(4)));
        let r = s3.get("fake.depth").unwrap();
        assert_eq!((r.layer, r.source.as_str()), (Layer::Profile, "fam"));
    }

    #[test]
    fn bounds_and_types_everywhere() {
        let reg = fake_registry();
        let e = device(
            &reg,
            &[],
            &user("devices:\n  d:\n    fake.depth: 11\n"),
            "d",
        )
        .unwrap_err();
        let m = msgs(&e);
        assert!(
            m.contains("fake.depth") && m.contains("maximum 10") && m.contains("rupsd.yaml"),
            "{m}"
        );
        let p = profile("p", "  fake.depth: 0");
        let m = msgs(&device(&reg, &[&p], &user(""), "d").unwrap_err());
        assert!(m.contains("minimum 1") && m.contains("[P p]"), "{m}");
        let m = msgs(
            &device(&reg, &[], &user("devices:\n  d:\n    fake.depth: x\n"), "d").unwrap_err(),
        );
        assert!(m.contains("expected an integer"), "{m}");
        let m = msgs(
            &device(
                &reg,
                &[],
                &user("devices:\n  d:\n    fake.delay: 2s\n"),
                "d",
            )
            .unwrap_err(),
        );
        assert!(m.contains("maximum 1s"), "{m}");
        let m =
            msgs(&device(&reg, &[], &user("devices:\n  d:\n    fake.mode: c\n"), "d").unwrap_err());
        assert!(m.contains("a/b"), "{m}");
    }

    #[test]
    fn undeclared_and_misplaced_keys() {
        let reg = fake_registry();
        let m =
            msgs(&device(&reg, &[], &user("devices:\n  d:\n    fake.nope: 1\n"), "d").unwrap_err());
        assert!(m.contains("fake.nope") && m.contains("driver fake"), "{m}");
        let m =
            msgs(&device(&reg, &[], &user("devices:\n  d:\n    other.x: 1\n"), "d").unwrap_err());
        assert!(m.contains("driver fake"), "{m}");
        let m = msgs(
            &device(
                &reg,
                &[],
                &user("devices:\n  d:\n    policy.stale_after: 20s\n"),
                "d",
            )
            .unwrap_err(),
        );
        assert!(m.contains("host-scope"), "{m}");
        let p = profile("p", "  power_value: 2");
        let m = msgs(&device(&reg, &[&p], &user(""), "d").unwrap_err());
        assert!(
            m.contains("power_value") && m.contains("may not be set in layer P"),
            "{m}"
        );
        let e = UserConfig::from_yaml("schema: 1\nbogus: 1\n", "rupsd.yaml").unwrap_err();
        assert!(e.to_string().contains("bogus"), "{e}");
        assert!(matches!(
            UserConfig::from_yaml("schema: 2\n", "x"),
            Err(UserConfigError::Schema(2))
        ));
    }

    #[test]
    fn cross_key_checks() {
        let reg = fake_registry();
        let u = user("policy:\n  stale_after: 15s\ndevices:\n  d:\n    poll.interval: 6s\n");
        let m = msgs(&device(&reg, &[], &u, "d").unwrap_err());
        assert!(
            m.contains("poll.interval") && m.contains("policy.stale_after"),
            "{m}"
        );
        let u = user("policy:\n  stale_after: 15s\n  deadtime: 10s\n");
        let e = resolve_host(&reg, &u, "rupsd.yaml").unwrap_err();
        let m = msgs(&e);
        assert!(
            m.contains("policy.deadtime") && m.contains("policy.stale_after"),
            "{m}"
        );
        let u = user("devices:\n  d:\n    poll.cycle_budget: 3s\n");
        let m = msgs(&device(&reg, &[], &u, "d").unwrap_err());
        assert!(
            m.contains("poll.cycle_budget") && m.contains("poll.on_battery_interval"),
            "{m}"
        );
        let ok = user("policy:\n  stale_after: 30s\ndevices:\n  d:\n    poll.interval: 10s\n");
        device(&reg, &[], &ok, "d").unwrap();
    }

    #[test]
    fn the_fast_value_worst_case_is_three_polls_and_a_cycle() {
        let s = std::time::Duration::from_secs;
        assert_eq!(fast_value_worst(s(2), s(2)), s(14));
        assert_eq!(fast_value_worst(s(5), s(1)), s(19));
    }

    #[test]
    fn a_fast_value_must_be_refreshable_within_stale_after() {
        let reg = fake_registry();
        // 3 * (on_battery_interval + cycle_budget) + cycle_budget = 17 s.
        let u =
            user("policy:\n  stale_after: 15s\ndevices:\n  d:\n    poll.on_battery_interval: 3s\n");
        let m = msgs(&device(&reg, &[], &u, "d").unwrap_err());
        assert!(
            m.contains("poll.on_battery_interval")
                && m.contains("poll.cycle_budget")
                && m.contains("policy.stale_after"),
            "{m}"
        );
        // The defaults (2 s and 2 s: 14 s) fit 15 s.
        let ok = user("policy:\n  stale_after: 15s\n");
        device(&reg, &[], &ok, "d").unwrap();
    }

    #[test]
    fn cross_check_hook() {
        let mut reg = fake_registry();
        reg.add_cross_check(Box::new(|_, d| {
            if d.int("fake.depth") == Some(9) {
                Err((
                    vec!["fake.depth".into(), "poll.interval".into()],
                    "fake.depth 9 is banned".into(),
                ))
            } else {
                Ok(())
            }
        }));
        let p = profile("pp", "  poll.interval: 2s");
        let m = msgs(
            &device(
                &reg,
                &[&p],
                &user("devices:\n  d:\n    fake.depth: 9\n"),
                "d",
            )
            .unwrap_err(),
        );
        assert!(m.contains("banned"), "{m}");
        assert!(
            m.contains("fake.depth") && m.contains("[U rupsd.yaml]"),
            "{m}"
        );
        assert!(m.contains("poll.interval") && m.contains("[P pp]"), "{m}");
    }

    #[test]
    fn per_device_policy_order() {
        let reg = fake_registry();
        let p = profile("p", "  policy.charge_low: 40");
        let none = user("");
        assert_eq!(
            device(&reg, &[], &none, "d")
                .unwrap()
                .int("policy.charge_low"),
            Some(30)
        );
        let host = user("policy:\n  charge_low: 20\n");
        let s = device(&reg, &[], &host, "d").unwrap();
        assert_eq!(
            (
                s.int("policy.charge_low"),
                s.get("policy.charge_low").unwrap().layer
            ),
            (Some(20), Layer::User)
        );
        // device P beats host U
        assert_eq!(
            device(&reg, &[&p], &host, "d")
                .unwrap()
                .int("policy.charge_low"),
            Some(40)
        );
        // device U beats device P
        let dev = user("policy:\n  charge_low: 20\ndevices:\n  d:\n    policy.charge_low: 50\n");
        assert_eq!(
            device(&reg, &[&p], &dev, "d")
                .unwrap()
                .int("policy.charge_low"),
            Some(50)
        );
        assert_eq!(
            device(&reg, &[&p], &dev, "e")
                .unwrap()
                .int("policy.charge_low"),
            Some(40)
        );
    }

    #[test]
    fn hostile_durations_do_not_panic() {
        let reg = fake_registry();
        for k in ["poll.interval", "poll.on_battery_interval"] {
            let u = user(&format!("devices:\n  d:\n    {k}: 18446744073709551615s\n"));
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                device(&reg, &[], &u, "d")
            }));
            assert!(r.expect("no panic").is_err());
            let p = profile("p", &format!("  {k}: 300000000000000000d"));
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                device(&reg, &[&p], &user(""), "d")
            }));
            assert!(r.expect("no panic").is_err());
        }
        // the static maximum is 100 s
        let m = msgs(
            &device(
                &reg,
                &[],
                &user("policy:\n  stale_after: 300s\n  deadtime: 300s\ndevices:\n  d:\n    poll.interval: 101s\n"),
                "d",
            )
            .unwrap_err(),
        );
        assert!(m.contains("maximum 100s"), "{m}");
    }

    #[test]
    fn status_and_identity_resolve() {
        let reg = fake_registry();
        let p = Profile::from_yaml("schema: 1\nprofile_version: 1\nid: p\ndriver: fake\nidentity: { serial_is_garbage: true, model_name: Foo }\nstatus:\n  lb_debounce: 9s\n  ignore_device_lb: true\n  online_discharging_means: [on_battery]\n  on_line: { from: [] }\nfake: {}\n").unwrap();
        let s = device(&reg, &[&p], &user(""), "d").unwrap();
        for k in [
            "status.lb_debounce",
            "status.ignore_device_lb",
            "status.online_discharging_means",
            "identity.serial_is_garbage",
            "identity.model_name",
        ] {
            let r = s.get(k).unwrap_or_else(|| panic!("{k} missing"));
            assert_eq!((r.layer, r.source.as_str()), (Layer::Profile, "p"), "{k}");
        }
        assert_eq!(
            s.duration("status.lb_debounce"),
            Some(Duration::from_secs(9))
        );
        // user still wins
        let u = user("devices:\n  d:\n    status: { lb_debounce: 1s }\n");
        let s = device(&reg, &[&p], &u, "d").unwrap();
        assert_eq!(s.get("status.lb_debounce").unwrap().layer, Layer::User);
    }

    #[test]
    fn misspelt_status_setting_is_an_error() {
        let reg = fake_registry();
        let p = Profile::from_yaml("schema: 1\nprofile_version: 1\nid: p\ndriver: fake\nstatus:\n  lb_debounse: 9s\nfake: {}\n").unwrap();
        let m = msgs(&device(&reg, &[&p], &user(""), "d").unwrap_err());
        assert!(m.contains("lb_debounse"), "{m}");
        for text in [
            "devices:\n  d:\n    status: { lb_debounse: 1s }\n",
            "devices:\n  d:\n    status.lb_debounse: 1s\n",
            "device_defaults:\n  status: { lb_debounse: 1s }\n",
        ] {
            let e = UserConfig::from_yaml(&format!("schema: 1\n{text}"), "rupsd.yaml").unwrap_err();
            assert!(e.to_string().contains("lb_debounse"), "{e}");
        }
        // real flags stay flags
        let u = user(
            "devices:\n  d:\n    status: { on_line: { from: [] }, low_battery: { from: [] } }\n",
        );
        assert!(u.devices["d"].structured.contains_key("status"));
        assert!(u.devices["d"].settings.is_empty());
    }

    #[test]
    fn status_flags_normalise_and_reject_bad_shapes() {
        // flat and nested spellings land in the same map
        let u = user(
            "devices:\n  d:\n    status.on_line: { from: [a] }\n    status: { low_battery: { from: [b] } }\n",
        );
        let st = u.devices["d"].structured["status"].as_object().unwrap();
        assert!(st.contains_key("on_line") && st.contains_key("low_battery"));
        assert!(!u.devices["d"].structured.contains_key("status.on_line"));
        for text in [
            "devices:\n  d:\n    status.on_line: { from: [a] }\n    status: { on_line: { from: [b] } }\n",
            "devices:\n  d:\n    status: 5\n",
            "devices:\n  d:\n    status: ~\n",
        ] {
            assert!(
                UserConfig::from_yaml(&format!("schema: 1\n{text}"), "rupsd.yaml").is_err(),
                "{text}"
            );
        }
    }

    #[test]
    fn user_enum_literals_are_checked_and_normalised_at_load() {
        for text in [
            "devices:\n  d:\n    variables:\n      ups.beeper.status: { from: [a], transform: [{ enum: { 1: disabled, default: unknown } }] }\n",
            "devices:\n  d:\n    variables:\n      ups.type: { value: online-ish }\n",
        ] {
            let e = UserConfig::from_yaml(&format!("schema: 1\n{text}"), "rupsd.yaml")
                .unwrap_err()
                .to_string();
            assert!(e.contains("variables.ups."), "{e}");
        }
        let e = UserConfig::from_yaml(
            "schema: 1\ndevices:\n  d:\n    variables:\n      ups.beeper.status: { from: [a], transform: [{ enum: { default: unknown } }] }\n",
            "rupsd.yaml",
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("remove the default"), "{e}");
        let u = user(
            "devices:\n  d:\n    variables:\n      ups.type: { value: Line-Interactive }\n      battery.type: { from: [a], fallback: PbAc }\n",
        );
        let v = &u.devices["d"].structured["variables"];
        assert_eq!(v["ups.type"]["value"], "line_interactive");
        assert_eq!(v["battery.type"]["fallback"], "lead_acid");
    }

    #[test]
    fn device_commands_in_user_config_are_a_removed_key() {
        for text in [
            "commands: [beeper.mute]\n",
            "commands: { beeper.mute: true }\n",
            "commands.beeper.mute: true\n",
            "commands:\n      beeper.mute: { write: [A], value: 3 }\n",
            "commands.beeper.mute: { write: [A], value: 3 }\n",
            "commands.beeper.mute.write: [A]\n",
        ] {
            let e = UserConfig::from_yaml(
                &format!("schema: 1\ndevices:\n  d:\n    {text}"),
                "rupsd.yaml",
            )
            .unwrap_err()
            .to_string();
            assert!(
                e.contains("commands") && e.contains("removed"),
                "{text}: {e}"
            );
            let spec = text.contains("write");
            assert_eq!(e.contains("profiles.d"), spec, "{text}: {e}");
        }
    }

    #[test]
    fn device_defaults_is_settings_only() {
        for text in [
            "device_defaults:\n  variables:\n    ups.x: { value: 1 }\n",
            "device_defaults:\n  commands: {}\n",
            "device_defaults:\n  status: { on_line: { from: [] } }\n",
        ] {
            let e = UserConfig::from_yaml(&format!("schema: 1\n{text}"), "rupsd.yaml").unwrap_err();
            assert!(e.to_string().contains("device_defaults"), "{e}");
        }
    }

    #[test]
    fn pre_match_only_keys_rejected_in_profile_settings() {
        let mut reg = fake_registry();
        reg.add_driver(
            "pm",
            vec![KeySpec::new("pm.deadline", T::Duration, D, L_BPU).pre_match_only()],
        )
        .unwrap();
        let p = Profile::from_yaml(
            "schema: 1\nprofile_version: 1\nid: p\ndriver: pm\nsettings:\n  pm.deadline: 1s\npm: {}\n",
        )
        .unwrap();
        let host = resolve_host(&reg, &user(""), "rupsd.yaml").unwrap();
        let run = |p: &Profile| {
            resolve_device(
                &reg,
                &host,
                &DeviceInputs {
                    name: "d",
                    driver: "pm",
                    chain: &[p],
                    user: &user(""),
                    user_source: "rupsd.yaml",
                },
            )
        };
        let m = msgs(&run(&p).unwrap_err());
        assert!(m.contains("pm.deadline") && m.contains("pre_match"), "{m}");
        let ok = Profile::from_yaml(
            "schema: 1\nprofile_version: 1\nid: p\ndriver: pm\npre_match:\n  pm.deadline: { value: 1s }\npm: {}\n",
        )
        .unwrap();
        assert!(run(&ok).is_ok());
    }

    #[test]
    fn non_string_profile_or_driver_rejected() {
        for body in ["profile: 5", "driver: [x]", "profile: [a]", "driver: 1"] {
            let t = format!("schema: 1\ndevices:\n  d:\n    {body}\n");
            let e = UserConfig::from_yaml(&t, "rupsd.yaml").unwrap_err();
            assert!(e.to_string().contains("devices.d"), "{e}");
        }
    }

    #[test]
    fn registration_rejects_reserved_and_duplicates() {
        for name in [
            "policy",
            "poll",
            "lifecycle",
            "status",
            "identity",
            "node",
            "runtime",
            "diagnostics",
            "power_value",
            "devices",
            "device_defaults",
        ] {
            let mut r = KeyRegistry::core();
            let key = format!("{name}.x");
            assert!(
                r.add_driver(name, vec![KeySpec::new(&key, T::Bool, D, L_BPU)])
                    .is_err(),
                "{name}"
            );
        }
        let mut r = fake_registry();
        assert!(
            r.add_driver("fake", vec![KeySpec::new("fake.depth", T::Int, D, L_BPU)])
                .is_err()
        );
        let mut r = KeyRegistry::core();
        let dup = vec![
            KeySpec::new("zz.a", T::Bool, D, L_BPU),
            KeySpec::new("zz.a", T::Bool, D, L_BPU),
        ];
        assert!(r.add_driver("zz", dup).is_err());
        assert!(r.get(D, "zz.a").is_none(), "failed registration is atomic");
    }

    #[test]
    fn device_defaults_validated_without_devices() {
        let reg = fake_registry();
        for text in [
            "device_defaults:\n  fake.nope: 1\n",
            "device_defaults:\n  fake.depth: 99\n",
            "device_defaults:\n  policy.stale_after: 20s\n",
        ] {
            let u = user(text);
            let e = resolve_host(&reg, &u, "rupsd.yaml").unwrap_err();
            assert!(
                msgs(&e).contains("device_defaults")
                    || msgs(&e).contains("fake")
                    || msgs(&e).contains("policy"),
                "{}",
                msgs(&e)
            );
        }
        // a driver-scoped default applies only to that driver's devices
        let u = user("device_defaults:\n  other.x: 5\n  fake.depth: 6\n");
        let s = device(&reg, &[], &u, "d").unwrap();
        assert!(s.get("other.x").is_none());
        assert_eq!(s.int("fake.depth"), Some(6));
    }

    #[test]
    fn pre_match_values_apply_after_match() {
        let reg = fake_registry();
        let p = Profile::from_yaml(
            "schema: 1\nprofile_version: 1\nid: p\ndriver: fake\npre_match:\n  fake.delay: { value: 500ms }\nfake: {}\n",
        )
        .unwrap();
        let s = device(&reg, &[&p], &user(""), "d").unwrap();
        let r = s.get("fake.delay").unwrap();
        assert_eq!(
            (r.layer, r.source.as_str(), &r.value),
            (
                Layer::Profile,
                "p",
                &SettingValue::Duration(Duration::from_millis(500))
            )
        );
    }

    #[test]
    fn registration_rejects_foreign_prefix() {
        let mut r = KeyRegistry::core();
        assert!(
            r.add_output("fake", vec![KeySpec::new("fake.x", T::Bool, H, L_BU)])
                .is_err()
        );
    }

    #[test]
    fn full_example_parses() {
        let mut reg = fake_registry();
        reg.add_driver(
            "hid",
            vec![
                KeySpec::new("hid.transport.pacing", T::Duration, D, L_BPU)
                    .min(ms(0))
                    .max(secs(1)),
                KeySpec::new("drivers.hid.rescan", T::Duration, H, L_BU)
                    .min(ms(200))
                    .max(secs(5)),
            ],
        )
        .unwrap();
        let s = |k: &str, t| KeySpec::new(k, t, H, L_BU);
        reg.add_output(
            "mqtt",
            vec![
                s(
                    "outputs.mqtt.host",
                    T::String(StringRule {
                        min_len: 1,
                        max_len: 253,
                        allowed: None,
                    }),
                ),
                s("outputs.mqtt.port", T::Int).min(int(1)).max(int(65535)),
                s("outputs.mqtt.tls", T::Bool),
                s(
                    "outputs.mqtt.username",
                    T::String(StringRule {
                        min_len: 1,
                        max_len: 64,
                        allowed: None,
                    }),
                ),
                s("outputs.mqtt.password_file", T::Path),
                s("outputs.mqtt.ca_file", T::Path),
                s(
                    "outputs.mqtt.client_id",
                    T::String(StringRule {
                        min_len: 1,
                        max_len: 64,
                        allowed: None,
                    }),
                ),
                s("outputs.mqtt.heartbeat", T::Duration)
                    .min(secs(5))
                    .max(secs(600)),
            ],
        )
        .unwrap();
        reg.add_action(
            "poweroff",
            vec![
                s("actions.poweroff.enabled", T::Bool),
                s("actions.poweroff.backend", T::Enum(&["logind", "command"])),
                s("actions.poweroff.command", T::Argv),
                s("actions.poweroff.attempt_timeout", T::Duration)
                    .min(secs(2))
                    .max(secs(120)),
                s("actions.poweroff.host_stop_time", T::Duration)
                    .min(secs(10))
                    .max(secs(600)),
            ],
        )
        .unwrap();
        let doc = include_str!("../../../docs/settings.md");
        let after = &doc[doc.find("### Full example").expect("full example section")..];
        let start = after.find("```yaml\n").expect("yaml block") + "```yaml\n".len();
        let text = &after[start..start + after[start..].find("```").expect("block end")];
        let u = UserConfig::from_yaml(text, "rupsd.yaml").unwrap();
        let host = resolve_host(&reg, &u, "rupsd.yaml").unwrap();
        assert_eq!(host.int("outputs.mqtt.port"), Some(8883));
        assert_eq!(
            host.duration("drivers.hid.rescan"),
            Some(Duration::from_secs(1))
        );
        let server = &u.devices["server"];
        assert_eq!(server.driver.as_deref(), Some("hid"));
        assert!(server.structured.contains_key("variables"));
        let eff = resolve_device(
            &reg,
            &host,
            &DeviceInputs {
                name: "server",
                driver: "hid",
                chain: &[],
                user: &u,
                user_source: "rupsd.yaml",
            },
        )
        .unwrap();
        assert_eq!(
            eff.duration("policy.runtime_low"),
            Some(Duration::from_secs(240))
        );
        assert_eq!(
            eff.duration("hid.transport.pacing"),
            Some(Duration::from_millis(50))
        );
        assert_eq!(eff.int("power_value"), Some(1));
    }
}

#[cfg(test)]
mod structured_key_tests {
    use super::*;

    fn list_of_maps(v: &Value) -> Result<(), String> {
        match v.as_array() {
            Some(items) if items.iter().all(Value::is_object) => Ok(()),
            _ => Err("expected a list of maps".into()),
        }
    }

    #[test]
    fn structured_key_is_owner_validated() {
        let spec = KeySpec::new(
            "fake.patches",
            KeyType::Structured(list_of_maps),
            Scope::Device,
            L_PU,
        );
        let ok = serde_json::json!([{"path": "A", "report": 1}]);
        assert_eq!(spec.parse(&ok), Ok(SettingValue::Structured(ok.clone())));
        assert!(spec.parse(&serde_json::json!(["x"])).is_err());
    }

    #[test]
    fn structural_names_are_reserved_for_drivers() {
        for name in ["variables", "match", "schema", "settings", "profile"] {
            let mut reg = KeyRegistry::core();
            assert!(reg.add_driver(name, vec![]).is_err(), "{name}");
        }
    }
}
