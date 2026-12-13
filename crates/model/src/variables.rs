//! Variables pipeline and status derivation. Specs arrive as opaque JSON from profiles and user YAML,
//! merge per variable and stage across layers, and evaluate against a
//! driver's raw snapshot. Driver-agnostic: paths are opaque strings.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rupsd_types::{
    BootTime, CanonicalSnapshot, FieldPath, Flag, Power, Provenance, QuickPaths,
    RAW_IDENTITY_MANUFACTURER, RAW_IDENTITY_PRODUCT, RAW_IDENTITY_SERIAL, RawField, RawSnapshot,
    RawValue, Scalar, Status, StatusFlags, Unit, Value,
};
use serde::Deserialize;
use serde_json::Value as Json;

use crate::profile::Profile;
use crate::registry::{Registry, RegistryEntry, ScalarType, is_raw_name};
use crate::settings::DeviceEntry;

/// Load failure of a variables or status spec.
#[derive(Debug, thiserror::Error)]
pub enum VariablesError {
    #[error("{name}: {message}")]
    Spec { name: String, message: String },
    #[error("{name}: {what} is Next (not in the MVP)")]
    Next { name: String, what: String },
    #[error("{name}: not a canonical variable (and not raw.*)")]
    UnknownName { name: String },
    #[error("{name}: derives from {input}, which is not defined (removed?)")]
    MissingDependency { name: String, input: String },
    #[error("derive cycle through {name}")]
    Cycle { name: String },
}

fn spec_err(name: &str, message: impl Into<String>) -> VariablesError {
    VariablesError::Spec {
        name: name.into(),
        message: message.into(),
    }
}

fn next_err(name: &str, what: impl Into<String>) -> VariablesError {
    VariablesError::Next {
        name: name.into(),
        what: what.into(),
    }
}

/// One layer's variable and status-flag specs (generic, family, model, user).
#[derive(Debug, Clone, Default)]
pub struct Layer {
    pub variables: BTreeMap<String, Json>,
    /// Flag specs plus status settings; settings are skipped here.
    pub status: BTreeMap<String, Json>,
    /// The profile's `identity.model_name` (display name).
    pub model_name: Option<String>,
    /// The profile's `identity.serial_is_garbage`.
    pub serial_is_garbage: Option<bool>,
}

fn obj_map(v: Option<&Json>) -> BTreeMap<String, Json> {
    v.and_then(Json::as_object)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}

impl Layer {
    pub fn from_profile(p: &Profile) -> Layer {
        Layer {
            variables: p.variables.clone(),
            status: p.status_flags.clone(),
            model_name: p.identity.model_name.clone(),
            serial_is_garbage: p.identity.serial_is_garbage,
        }
    }

    /// A user device entry; its `status` map is already normalised by
    /// `UserConfig` (nested and flat spellings folded, non-maps rejected).
    pub fn from_device(e: &DeviceEntry) -> Layer {
        Layer {
            variables: obj_map(e.structured.get("variables")),
            status: obj_map(e.structured.get("status")),
            model_name: e
                .settings
                .get("identity.model_name")
                .and_then(Json::as_str)
                .map(str::to_owned),
            serial_is_garbage: e
                .settings
                .get("identity.serial_is_garbage")
                .and_then(Json::as_bool),
        }
    }
}

/// Merge one layer into the accumulated specs.
fn merge_layer(
    acc: &mut BTreeMap<String, serde_json::Map<String, Json>>,
    layer: &BTreeMap<String, Json>,
) -> Result<(), VariablesError> {
    for (name, entry) in layer {
        let Json::Object(m) = entry else {
            return Err(spec_err(name, "entry must be a mapping"));
        };
        if let Some(r) = m.get("remove") {
            if r != &Json::Bool(true) || m.len() != 1 {
                return Err(spec_err(
                    name,
                    "remove: true cannot be combined with other keys",
                ));
            }
            acc.remove(name);
            continue;
        }
        if m.contains_key("transform") && m.contains_key("transform+") {
            return Err(spec_err(name, "transform and transform+ in one layer"));
        }
        crate::profile::check_removed("", m.keys()).map_err(|e| spec_err(name, e))?;
        let cur = acc.entry(name.clone()).or_default();
        for (k, v) in m {
            if let Some(base) = k.strip_suffix('+') {
                if base != "transform" {
                    return Err(spec_err(name, format!("{k}: only transform+ appends")));
                }
                let Json::Array(add) = v else {
                    return Err(spec_err(name, "transform+ must be a list"));
                };
                match cur.get_mut(base) {
                    Some(Json::Array(have)) => have.extend(add.iter().cloned()),
                    _ => {
                        cur.insert(base.into(), Json::Array(add.clone()));
                    }
                }
            } else if v.is_null() {
                cur.remove(k);
            } else {
                cur.insert(k.clone(), v.clone());
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq)]
enum Step {
    Scale(f64),
    Offset(f64),
    Clamp(Option<f64>, Option<f64>),
    Invert,
    Bits {
        shift: u32,
        mask: Option<i64>,
        bit: Option<u32>,
    },
    Enum {
        map: BTreeMap<i64, Scalar>,
        default: Option<Scalar>,
    },
    Round(u32),
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Invalid {
    raw: Vec<i64>,
    scaled: Vec<f64>,
}

#[derive(Debug, Clone, PartialEq)]
struct FromEntry {
    path: String,
    transform: Vec<Step>,
    invalid: Invalid,
}

#[derive(Debug, Clone, PartialEq)]
struct Derive {
    inputs: [String; 2],
    scale: f64,
}

/// Refresh class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Refresh {
    Once,
    Slow,
    Fast,
}

/// Whether a variable may drive thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Policy {
    #[default]
    Use,
    Ignore,
}

/// A typed variable (or status flag) spec.
#[derive(Debug, Clone, PartialEq)]
pub struct VariableSpec {
    from: Vec<FromEntry>,
    invalid: Invalid,
    valid: Option<(Option<f64>, Option<f64>)>,
    transform: Vec<Step>,
    value: Option<Scalar>,
    derive: Option<Derive>,
    fallback: Option<Scalar>,
    pub refresh: Option<Refresh>,
    pub policy: Policy,
    host_only: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSpec {
    #[serde(default)]
    from: Option<Vec<Json>>,
    #[serde(default)]
    invalid: Option<Json>,
    #[serde(default)]
    valid: Option<RawValid>,
    #[serde(default)]
    transform: Option<Vec<Json>>,
    #[serde(default)]
    value: Option<Scalar>,
    #[serde(default)]
    derive: Option<Json>,
    #[serde(default)]
    fallback: Option<Scalar>,
    #[serde(default)]
    refresh: Option<Refresh>,
    #[serde(default)]
    policy: Policy,
    #[serde(default)]
    host_only: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawValid {
    #[serde(default)]
    min: Option<f64>,
    #[serde(default)]
    max: Option<f64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFromEntry {
    path: String,
    #[serde(default)]
    transform: Option<Vec<Json>>,
    #[serde(default)]
    decode: Option<Json>,
    #[serde(default)]
    invalid: Option<Json>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawInvalid {
    #[serde(default)]
    raw: Vec<i64>,
    #[serde(default)]
    scaled: Vec<f64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBits {
    #[serde(default)]
    shift: u32,
    #[serde(default)]
    mask: Option<i64>,
    #[serde(default)]
    bit: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawClamp {
    #[serde(default)]
    min: Option<f64>,
    #[serde(default)]
    max: Option<f64>,
}

/// Integer map key as YAML key text: decimal or `0x` hex, optional sign.
fn parse_key(text: &str) -> Option<i64> {
    let t = text.trim();
    let (neg, body) = match t.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let n = match body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        Some(h) => i64::from_str_radix(h, 16).ok()?,
        None => body.parse::<i64>().ok()?,
    };
    if neg { n.checked_neg() } else { Some(n) }
}

fn de<T: serde::de::DeserializeOwned>(
    name: &str,
    what: &str,
    v: &Json,
) -> Result<T, VariablesError> {
    serde_json::from_value(v.clone()).map_err(|e| spec_err(name, format!("{what}: {e}")))
}

fn finite(name: &str, what: &str, x: f64) -> Result<f64, VariablesError> {
    if x.is_finite() {
        Ok(x)
    } else {
        Err(spec_err(name, format!("{what} must be finite")))
    }
}

fn parse_step(name: &str, v: &Json) -> Result<Step, VariablesError> {
    let (key, arg) = match v {
        Json::String(s) => (s.as_str(), Json::Bool(true)),
        Json::Object(m) if m.len() == 1 => {
            let (k, a) = m
                .iter()
                .next()
                .ok_or_else(|| spec_err(name, "empty step"))?;
            (k.as_str(), a.clone())
        }
        _ => {
            return Err(spec_err(
                name,
                "a transform step is a name or a one-key mapping",
            ));
        }
    };
    let num = |what: &str| -> Result<f64, VariablesError> {
        let x = arg
            .as_f64()
            .ok_or_else(|| spec_err(name, format!("{what} takes a number")))?;
        finite(name, what, x)
    };
    Ok(match key {
        "scale" => Step::Scale(num("scale")?),
        "offset" => Step::Offset(num("offset")?),
        "invert" => Step::Invert,
        "round" => {
            let n = arg
                .as_u64()
                .filter(|n| *n <= 15)
                .ok_or_else(|| spec_err(name, "round takes 0..=15 digits"))?;
            Step::Round(n as u32)
        }
        "clamp" => {
            let c: RawClamp = de(name, "clamp", &arg)?;
            for b in [c.min, c.max].into_iter().flatten() {
                finite(name, "clamp bound", b)?;
            }
            if let (Some(a), Some(b)) = (c.min, c.max)
                && a > b
            {
                return Err(spec_err(name, "clamp min above max"));
            }
            Step::Clamp(c.min, c.max)
        }
        "bits" => {
            let b: RawBits = de(name, "bits", &arg)?;
            if b.shift > 63 || b.bit.is_some_and(|x| x > 63) {
                return Err(spec_err(name, "bits shift and bit must be below 64"));
            }
            Step::Bits {
                shift: b.shift,
                mask: b.mask,
                bit: b.bit,
            }
        }
        "enum" => {
            let obj = arg
                .as_object()
                .ok_or_else(|| spec_err(name, "enum takes a mapping of integer keys"))?;
            let mut map = BTreeMap::new();
            let mut default = None;
            for (k, v) in obj {
                let v: Scalar = de(name, "enum value", v)?;
                if k == "default" {
                    default = Some(v);
                    continue;
                }
                let n = parse_key(k)
                    .ok_or_else(|| spec_err(name, format!("enum key {k:?} is not an integer")))?;
                if map.insert(n, v).is_some() {
                    return Err(spec_err(name, format!("enum key {k:?} repeats")));
                }
            }
            Step::Enum { map, default }
        }
        "byteswap" | "pick_scale" | "decode" => {
            return Err(next_err(name, format!("transform step {key}")));
        }
        other => return Err(spec_err(name, format!("unknown transform step {other:?}"))),
    })
}

fn parse_steps(name: &str, v: Option<&Vec<Json>>) -> Result<Vec<Step>, VariablesError> {
    v.map(|l| l.iter().map(|s| parse_step(name, s)).collect())
        .unwrap_or(Ok(vec![]))
}

fn parse_invalid(name: &str, v: Option<&Json>) -> Result<Invalid, VariablesError> {
    let Some(v) = v else {
        return Ok(Invalid::default());
    };
    if v.is_array() {
        return Ok(Invalid {
            raw: de(name, "invalid", v)?,
            scaled: vec![],
        });
    }
    let r: RawInvalid = de(name, "invalid", v)?;
    Ok(Invalid {
        raw: r.raw,
        scaled: r.scaled,
    })
}

fn parse_derive(name: &str, v: &Json) -> Result<Derive, VariablesError> {
    let Json::Object(m) = v else {
        return Err(spec_err(name, "derive must be a mapping"));
    };
    for k in m.keys() {
        match k.as_str() {
            "product" | "scale" => {}
            "ratio" | "linear" | "all" | "none" => {
                return Err(next_err(name, format!("derive {k}")));
            }
            other => return Err(spec_err(name, format!("unknown derive key {other:?}"))),
        }
    }
    let inputs: Vec<String> = match m.get("product") {
        Some(p) => de(name, "derive.product", p)?,
        None => return Err(spec_err(name, "derive needs product")),
    };
    let [a, b]: [String; 2] = inputs
        .try_into()
        .map_err(|_| spec_err(name, "derive.product takes exactly two names"))?;
    let scale = match m.get("scale") {
        Some(s) => finite(
            name,
            "derive.scale",
            s.as_f64()
                .ok_or_else(|| spec_err(name, "derive.scale takes a number"))?,
        )?,
        None => 1.0,
    };
    Ok(Derive {
        inputs: [a, b],
        scale,
    })
}

fn parse_spec(
    name: &str,
    m: &serde_json::Map<String, Json>,
) -> Result<VariableSpec, VariablesError> {
    let r: RawSpec = de(name, "spec", &Json::Object(m.clone()))?;
    let mut from = vec![];
    for e in r.from.iter().flatten() {
        match e {
            Json::String(p) => from.push(FromEntry {
                path: p.clone(),
                transform: vec![],
                invalid: Invalid::default(),
            }),
            Json::Object(_) => {
                let f: RawFromEntry = de(name, "from entry", e)?;
                if f.decode.is_some() {
                    return Err(next_err(name, "from decode"));
                }
                from.push(FromEntry {
                    transform: parse_steps(name, f.transform.as_ref())?,
                    invalid: parse_invalid(name, f.invalid.as_ref())?,
                    path: f.path,
                });
            }
            _ => return Err(spec_err(name, "from entry is a path or a mapping")),
        }
    }
    if r.host_only && !from.is_empty() {
        return Err(spec_err(name, "host_only cannot have device sources"));
    }
    let valid = match r.valid {
        Some(v) => {
            for b in [v.min, v.max].into_iter().flatten() {
                finite(name, "valid bound", b)?;
            }
            Some((v.min, v.max))
        }
        None => None,
    };
    Ok(VariableSpec {
        from,
        invalid: parse_invalid(name, r.invalid.as_ref())?,
        valid,
        transform: parse_steps(name, r.transform.as_ref())?,
        value: r.value,
        derive: r
            .derive
            .as_ref()
            .map(|d| parse_derive(name, d))
            .transpose()?,
        fallback: r.fallback,
        refresh: r.refresh,
        policy: r.policy,
        host_only: r.host_only,
    })
}

/// The variables the policy reads: charge and runtime, and whatever
/// feeds them through a derive.
const THRESHOLD_INPUTS: [&str; 2] = ["battery.charge", "battery.runtime"];

/// The status flags the policy reads: the power state (`on_line`,
/// `on_battery`, `discharging`) and the low-battery signals. The others
/// are for display and default to `slow`.
const POLICY_FLAGS: [Flag; 5] = [
    Flag::OnLine,
    Flag::OnBattery,
    Flag::Discharging,
    Flag::LowBattery,
    Flag::ShutdownImminent,
];

/// What tells a self-test from an outage: the test
/// result, and the input voltage against the low transfer point. Read on
/// every poll unless a profile marks one `slow` or `once`, so a test is
/// seen at its first read and its end at once. They are the second tier:
/// on every poll the policy inputs are read before them, so a short poll
/// budget defers these and never those.
const SELF_TEST_INPUTS: [&str; 3] = ["ups.test.result", "input.voltage", "input.transfer.low"];

/// The driver paths read on every poll: every policy input (never
/// `slow` or `once`, so a fresh outage cannot find them stale) and any
/// variable a profile marks `fast`.
fn quick_paths(
    specs: &BTreeMap<String, VariableSpec>,
    flags: &BTreeMap<Flag, VariableSpec>,
) -> Result<QuickPaths, VariablesError> {
    let refuse = |name: &str, why: &str, refresh: Option<Refresh>| {
        if matches!(refresh, Some(Refresh::Slow | Refresh::Once)) {
            return Err(spec_err(
                name,
                format!("refresh must be fast (or unset): {why} is read on every poll"),
            ));
        }
        Ok(())
    };
    let mut fast: BTreeSet<&str> = BTreeSet::new();
    let mut todo: Vec<(&str, &str)> = THRESHOLD_INPUTS
        .iter()
        .filter(|n| specs.contains_key(**n))
        .map(|n| (*n, *n))
        .collect();
    while let Some((name, why)) = todo.pop() {
        if !fast.insert(name) {
            continue;
        }
        let Some(spec) = specs.get(name) else {
            continue;
        };
        let reason = if name == why {
            name.to_owned()
        } else {
            format!("{name} feeds {why}, which")
        };
        refuse(name, &reason, spec.refresh)?;
        if let Some(d) = &spec.derive {
            todo.extend(d.inputs.iter().map(|i| (i.as_str(), why)));
        }
    }
    let mut out = QuickPaths::default();
    let paths = |spec: &VariableSpec| {
        spec.from
            .iter()
            .map(|e| FieldPath(e.path.clone()))
            .collect::<Vec<_>>()
    };
    for (flag, spec) in flags {
        if POLICY_FLAGS.contains(flag) {
            refuse(
                flag.as_str(),
                "a status flag the policy reads",
                spec.refresh,
            )?;
            out.first.extend(paths(spec));
        } else if spec.refresh == Some(Refresh::Fast) {
            out.first.extend(paths(spec));
        } else if *flag == Flag::TestInProgress && spec.refresh.is_none() {
            out.then.extend(paths(spec));
        }
    }
    for (name, spec) in specs {
        if fast.contains(name.as_str()) || spec.refresh == Some(Refresh::Fast) {
            out.first.extend(paths(spec));
        } else if SELF_TEST_INPUTS.contains(&name.as_str()) && spec.refresh.is_none() {
            out.then.extend(paths(spec));
        }
    }
    out.then = &out.then - &out.first;
    Ok(out)
}

// ---- evaluation helpers -------------------------------------------------

fn as_f64(s: &Scalar) -> Option<f64> {
    match s {
        Scalar::Int(i) => Some(*i as f64),
        Scalar::Float(f) if f.is_finite() => Some(*f),
        _ => None,
    }
}

fn as_int(s: &Scalar) -> Option<i64> {
    match s {
        Scalar::Int(i) => Some(*i),
        Scalar::Float(f) if f.is_finite() && f.fract() == 0.0 && f.abs() < 9.0e15 => {
            Some(*f as i64)
        }
        _ => None,
    }
}

fn float(x: f64) -> Option<Scalar> {
    x.is_finite().then_some(Scalar::Float(x))
}

fn apply(step: &Step, v: Scalar) -> Option<Scalar> {
    match step {
        Step::Scale(k) => float(as_f64(&v)? * k),
        Step::Offset(k) => float(as_f64(&v)? + k),
        Step::Clamp(lo, hi) => {
            let mut x = as_f64(&v)?;
            if let Some(lo) = lo {
                x = x.max(*lo);
            }
            if let Some(hi) = hi {
                x = x.min(*hi);
            }
            float(x)
        }
        Step::Invert => match v {
            Scalar::Bool(b) => Some(Scalar::Bool(!b)),
            other => Some(Scalar::Bool(as_int(&other)? == 0)),
        },
        Step::Bits { shift, mask, bit } => {
            let mut n = as_int(&v)?.checked_shr(*shift)?;
            if let Some(m) = mask {
                n &= m;
            }
            match bit {
                Some(b) => Some(Scalar::Bool(n.checked_shr(*b)? & 1 == 1)),
                None => Some(Scalar::Int(n)),
            }
        }
        Step::Enum { map, default } => as_int(&v)
            .and_then(|n| map.get(&n))
            .or(default.as_ref())
            .cloned(),
        Step::Round(n) => match v {
            Scalar::Float(x) => float(round_to(x, *n)),
            other => Some(other),
        },
    }
}

fn raw_scalar(f: &RawField) -> Option<Scalar> {
    match f.scaled {
        Some(s) => float(s),
        None => match &f.value {
            RawValue::Int(i) => Some(Scalar::Int(*i)),
            RawValue::Float(x) => float(*x),
            RawValue::Bool(b) => Some(Scalar::Bool(*b)),
            RawValue::Text(t) => Some(Scalar::Text(t.clone())),
            RawValue::Bytes(_) => None,
        },
    }
}

fn is_invalid(f: &RawField, a: &Invalid, b: &Invalid) -> bool {
    let raw = match &f.value {
        RawValue::Int(i) => Some(*i),
        RawValue::Float(x) => as_int(&Scalar::Float(*x)),
        _ => None,
    };
    let hit_raw = raw.is_some_and(|r| a.raw.contains(&r) || b.raw.contains(&r));
    let hit_scaled = f
        .scaled
        .is_some_and(|s| a.scaled.iter().chain(&b.scaled).any(|x| *x == s));
    hit_raw || hit_scaled
}

/// A produced value before registry typing.
struct Found {
    v: Scalar,
    provenance: Provenance,
    source: String,
    inputs: BTreeMap<Arc<str>, Provenance>,
    ts: BootTime,
}

/// `from`, invalid, valid and transforms: the measured value, if any.
fn measure(spec: &VariableSpec, raw: &RawSnapshot) -> Option<Found> {
    if spec.host_only {
        return None;
    }
    let entry = spec.from.iter().find(|e| {
        raw.fields
            .contains_key(&rupsd_types::FieldPath(e.path.clone()))
    })?;
    let f = raw
        .fields
        .get(&rupsd_types::FieldPath(entry.path.clone()))?;
    if f.out_of_range || is_invalid(f, &spec.invalid, &entry.invalid) {
        return None;
    }
    let mut v = raw_scalar(f)?;
    if let Some((lo, hi)) = spec.valid {
        let x = as_f64(&v)?;
        if lo.is_some_and(|l| x < l) || hi.is_some_and(|h| x > h) {
            return None;
        }
    }
    for s in entry.transform.iter().chain(&spec.transform) {
        v = apply(s, v)?;
    }
    Some(Found {
        v,
        provenance: Provenance::Measured,
        source: entry.path.clone(),
        inputs: BTreeMap::new(),
        ts: f.read_at,
    })
}

fn device_path_present(spec: &VariableSpec, raw: &RawSnapshot) -> Option<BootTime> {
    spec.from
        .iter()
        .find_map(|e| raw.fields.get(&rupsd_types::FieldPath(e.path.clone())))
        .map(|f| f.read_at)
}

fn coerce(v: Scalar, ty: Option<ScalarType>) -> Option<Scalar> {
    match (ty, v) {
        (None, v) => Some(v),
        (Some(ScalarType::Int), v @ Scalar::Int(_)) => Some(v),
        (Some(ScalarType::Int), Scalar::Float(x)) if x.is_finite() && x.abs() < 9.0e15 => {
            Some(Scalar::Int(x.round() as i64))
        }
        (Some(ScalarType::Float), Scalar::Int(i)) => Some(Scalar::Float(i as f64)),
        (Some(ScalarType::Float), v @ Scalar::Float(_)) => Some(v),
        (Some(ScalarType::Bool), v @ Scalar::Bool(_)) => Some(v),
        (Some(ScalarType::Bool), Scalar::Int(i)) => Some(Scalar::Bool(i != 0)),
        (Some(ScalarType::Bool), Scalar::Float(x)) if x.is_finite() => Some(Scalar::Bool(x != 0.0)),
        (Some(ScalarType::Text), v @ Scalar::Text(_)) => Some(v),
        _ => None,
    }
}

/// Registry facts of one variable, as the pipeline needs them.
#[derive(Debug, Clone, Copy)]
struct Meta {
    ty: Option<ScalarType>,
    unit: Option<Unit>,
    entry: Option<&'static RegistryEntry>,
}

/// An enum's text becomes its token, or the variable is absent.
fn finish_enum(v: Scalar, entry: Option<&'static RegistryEntry>) -> Option<Scalar> {
    match (v, entry) {
        (Scalar::Text(t), Some(e)) if !e.tokens.is_empty() => {
            e.normalise(&t).map(|k| Scalar::Text(k.to_owned()))
        }
        (v, _) => Some(v),
    }
}

/// Round to `digits`; a result that is not finite (a huge value) keeps `x`.
fn round_to(x: f64, digits: u32) -> f64 {
    let k = 10f64.powi(digits as i32);
    let r = (x * k).round() / k;
    if r.is_finite() { r } else { x }
}

/// A loaded pipeline: merged, typed, cycle-free specs in evaluation order.
#[derive(Debug, Clone)]
pub struct Pipeline {
    specs: BTreeMap<String, VariableSpec>,
    order: Vec<String>,
    meta: BTreeMap<String, Meta>,
    flags: BTreeMap<Flag, VariableSpec>,
    means: BTreeSet<Flag>,
    identity: IdentitySettings,
    quick: QuickPaths,
}

/// The profile chain's `identity:` block, later layers winning.
#[derive(Debug, Clone, Default)]
struct IdentitySettings {
    model_name: Option<String>,
    serial_is_garbage: bool,
}

fn is_identity_path(p: &str) -> bool {
    [
        RAW_IDENTITY_MANUFACTURER,
        RAW_IDENTITY_PRODUCT,
        RAW_IDENTITY_SERIAL,
    ]
    .contains(&p)
}

fn flag_by_name(name: &str) -> Option<Flag> {
    Flag::ALL.into_iter().find(|f| f.as_str() == name)
}

impl Pipeline {
    /// Merge `layers` (lowest first) and type the result. `means` is the
    /// resolved `status.online_discharging_means` setting; it wins over the
    /// layers' own value, and `None` falls back to them.
    pub fn load(
        layers: &[Layer],
        registry: &Registry,
        means_override: Option<&[String]>,
    ) -> Result<Pipeline, VariablesError> {
        let mut vars = BTreeMap::new();
        let mut status = BTreeMap::new();
        for l in layers {
            merge_layer(&mut vars, &l.variables)?;
            merge_layer(&mut status, &l.status_flags_only()?)?;
        }
        let mut means: BTreeSet<Flag> = BTreeSet::from([Flag::Calibrating]);
        for l in layers {
            if let Some(m) = l.status.get("online_discharging_means") {
                means = parse_means(m)?;
            }
        }
        if let Some(names) = means_override {
            means = parse_means_names(names)?;
        }
        let mut specs = BTreeMap::new();
        let mut meta = BTreeMap::new();
        let mut merged: BTreeMap<String, Json> = vars
            .iter()
            .map(|(k, v)| (k.clone(), Json::Object(v.clone())))
            .collect();
        // Backstop: config and profile loading already normalised these.
        normalise_enum_literals("variables", &mut merged, registry)?;
        for (name, m) in &vars {
            let entry = registry.get(name);
            if entry.is_none() && !is_raw_name(name) && !name.starts_with("raw.") {
                return Err(VariablesError::UnknownName { name: name.clone() });
            }
            meta.insert(
                name.clone(),
                Meta {
                    ty: entry.map(|e| e.ty),
                    unit: entry.and_then(|e| e.unit),
                    entry,
                },
            );
            let spec = parse_spec(name, m)?;
            check_types(name, &spec, entry.map(|e| e.ty))?;
            specs.insert(name.clone(), spec);
        }
        let mut flags = BTreeMap::new();
        for (name, m) in &status {
            let flag = flag_by_name(name).ok_or_else(|| spec_err(name, "not a status flag"))?;
            let s = parse_spec(name, m)?;
            if s.derive.is_some() {
                return Err(next_err(name, "derive on a status flag"));
            }
            check_types(name, &s, Some(ScalarType::Bool))?;
            flags.insert(flag, s);
        }
        let order = topo(&specs)?;
        let quick = quick_paths(&specs, &flags)?;
        let mut identity = IdentitySettings::default();
        for l in layers {
            if let Some(n) = &l.model_name {
                identity.model_name = Some(n.clone());
            }
            if let Some(g) = l.serial_is_garbage {
                identity.serial_is_garbage = g;
            }
        }
        Ok(Pipeline {
            specs,
            order,
            meta,
            flags,
            means,
            identity,
            quick,
        })
    }

    /// Every driver path read on every poll, the policy's inputs first.
    pub fn quick_paths(&self) -> &QuickPaths {
        &self.quick
    }

    /// The merged spec of a variable, if defined.
    pub fn spec(&self, name: &str) -> Option<&VariableSpec> {
        self.specs.get(name)
    }

    /// Evaluate one raw snapshot. `driver` names the `raw.<driver>.*` space.
    pub fn evaluate(&self, raw: &RawSnapshot, driver: &str, now: BootTime) -> CanonicalSnapshot {
        let mut values: BTreeMap<Arc<str>, Value> = BTreeMap::new();
        for name in &self.order {
            let m = self.meta.get(name).copied().unwrap_or(Meta {
                ty: None,
                unit: None,
                entry: None,
            });
            let unit = m.unit;
            if let Some(f) = self.resolve(name, raw, &values, now)
                && let Some(v) = coerce(f.v, m.ty)
                && let Some(v) = finish_enum(v, m.entry)
            {
                values.insert(
                    Arc::from(name.as_str()),
                    Value {
                        v,
                        unit,
                        provenance: f.provenance,
                        source: f.source,
                        inputs: f.inputs,
                        ts: f.ts,
                    },
                );
            }
        }
        // Rounding is the last step, after every derive has read exact inputs.
        for (name, v) in values.iter_mut() {
            if let Scalar::Float(x) = v.v
                && let Some(d) = self
                    .meta
                    .get(&**name)
                    .and_then(|m| m.entry)
                    .and_then(|e| e.decimals)
            {
                v.v = Scalar::Float(round_to(x, u32::from(d)));
            }
        }
        let used: BTreeSet<&str> = self
            .specs
            .values()
            .chain(self.flags.values())
            .flat_map(|s| s.from.iter().map(|e| e.path.as_str()))
            .collect();
        self.add_identity(raw, &mut values, now);
        for (p, f) in &raw.fields {
            if used.contains(p.0.as_str()) || is_identity_path(&p.0) {
                continue;
            }
            let v = match &f.value {
                RawValue::Int(i) => Scalar::Int(*i),
                RawValue::Float(x) if x.is_finite() => Scalar::Float(*x),
                RawValue::Float(_) => continue,
                RawValue::Bool(b) => Scalar::Bool(*b),
                RawValue::Text(t) => Scalar::Text(t.clone()),
                RawValue::Bytes(b) => Scalar::Text(b.iter().map(|x| format!("{x:02x}")).collect()),
            };
            values.insert(
                Arc::from(format!("raw.{driver}.{}", p.0)),
                Value {
                    v,
                    unit: None,
                    provenance: Provenance::Measured,
                    source: p.0.clone(),
                    inputs: BTreeMap::new(),
                    ts: f.read_at,
                },
            );
        }
        let status = self.status(raw);
        if let Some(text) = status_text(&status) {
            values.insert(
                Arc::from("ups.status"),
                Value {
                    v: Scalar::Text(text),
                    unit: None,
                    provenance: Provenance::Derived,
                    source: "status".into(),
                    inputs: BTreeMap::new(),
                    ts: now,
                },
            );
        }
        CanonicalSnapshot {
            values,
            status,
            read_at: now,
        }
    }

    /// `ups.mfr`, `ups.model` and `ups.serial` from the driver's identity
    /// fields and the profile's `identity:` block. A variable the profile
    /// gives for the same name is already in `values` and wins.
    fn add_identity(
        &self,
        raw: &RawSnapshot,
        values: &mut BTreeMap<Arc<str>, Value>,
        now: BootTime,
    ) {
        let text = |path: &str| -> Option<(String, BootTime)> {
            let f = raw.fields.get(&FieldPath(path.to_owned()))?;
            let RawValue::Text(t) = &f.value else {
                return None;
            };
            let t = t.trim();
            (!t.is_empty()).then(|| (t.to_owned(), f.read_at))
        };
        let model_name = self
            .identity
            .model_name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty());
        let serial = if self.identity.serial_is_garbage {
            None
        } else {
            text(RAW_IDENTITY_SERIAL)
        };
        let found = [
            ("ups.mfr", text(RAW_IDENTITY_MANUFACTURER)),
            (
                "ups.model",
                match model_name {
                    Some(n) => Some((n.to_owned(), now)),
                    None => text(RAW_IDENTITY_PRODUCT),
                },
            ),
            ("ups.serial", serial),
        ];
        for (name, found) in found {
            let Some((v, ts)) = found else { continue };
            values.entry(Arc::from(name)).or_insert(Value {
                v: Scalar::Text(v),
                unit: None,
                provenance: Provenance::Measured,
                source: "identity".into(),
                inputs: BTreeMap::new(),
                ts,
            });
        }
    }

    /// Precedence: value > measured > derived > fallback.
    fn resolve(
        &self,
        name: &str,
        raw: &RawSnapshot,
        done: &BTreeMap<Arc<str>, Value>,
        now: BootTime,
    ) -> Option<Found> {
        let spec = self.specs.get(name)?;
        let measured = measure(spec, raw);
        if let Some(v) = &spec.value {
            let (provenance, ts) = match device_path_present(spec, raw) {
                Some(ts) if !spec.host_only => (Provenance::Overridden, ts),
                _ => (Provenance::Configured, now),
            };
            return Some(Found {
                v: v.clone(),
                provenance,
                source: "value".into(),
                inputs: BTreeMap::new(),
                ts,
            });
        }
        if measured.is_some() {
            return measured;
        }
        if let Some(d) = &spec.derive
            && let Some(f) = derive_product(d, done)
        {
            return Some(f);
        }
        spec.fallback.as_ref().map(|v| Found {
            v: v.clone(),
            provenance: Provenance::Default,
            source: "fallback".into(),
            inputs: BTreeMap::new(),
            ts: now,
        })
    }

    fn flag_value(&self, flag: Flag, raw: &RawSnapshot) -> Option<bool> {
        let spec = self.flags.get(&flag)?;
        let found = if let Some(v) = &spec.value {
            Some(v.clone())
        } else {
            measure(spec, raw)
                .map(|f| f.v)
                .or_else(|| spec.fallback.clone())
        };
        match found? {
            Scalar::Bool(b) => Some(b),
            Scalar::Int(i) => Some(i != 0),
            Scalar::Float(x) if x.is_finite() => Some(x != 0.0),
            _ => None,
        }
    }

    fn status(&self, raw: &RawSnapshot) -> Status {
        let mut flags = StatusFlags::default();
        let mut unknown = StatusFlags::default();
        for f in Flag::ALL {
            match self.flag_value(f, raw) {
                Some(true) => {
                    flags.insert(f);
                }
                Some(false) => {}
                None => {
                    unknown.insert(f);
                }
            }
        }
        let on_line = flags.contains(Flag::OnLine);
        let power = if flags.contains(Flag::OnBattery) {
            Power::OnBattery
        } else if on_line && flags.contains(Flag::Discharging) {
            // Guard: online and discharging is not an
            // outage unless the profile says so.
            if self.means.contains(&Flag::OnBattery) {
                Power::OnBattery
            } else {
                for f in [Flag::Calibrating, Flag::TestInProgress] {
                    if self.means.contains(&f) {
                        flags.insert(f);
                        unknown.0.remove(&f);
                    }
                }
                Power::OnLine
            }
        } else if on_line {
            Power::OnLine
        } else if !unknown.contains(Flag::OnLine) && unknown.contains(Flag::OnBattery) {
            // on_line is known false and nothing says otherwise.
            Power::OnBattery
        } else {
            Power::Unknown
        };
        Status {
            power,
            flags,
            unknown,
        }
    }
}

impl Layer {
    /// The flag specs of `status`, without settings.
    fn status_flags_only(&self) -> Result<BTreeMap<String, Json>, VariablesError> {
        let mut out = BTreeMap::new();
        for (k, v) in &self.status {
            if flag_by_name(k).is_some() {
                out.insert(k.clone(), v.clone());
            } else if !matches!(
                k.as_str(),
                "online_discharging_means" | "lb_debounce" | "ignore_device_lb"
            ) {
                return Err(spec_err(k, "not a status flag or status setting"));
            }
        }
        Ok(out)
    }
}

fn parse_means(v: &Json) -> Result<BTreeSet<Flag>, VariablesError> {
    let names: Vec<String> = de("online_discharging_means", "set", v)?;
    parse_means_names(&names)
}

fn parse_means_names(names: &[String]) -> Result<BTreeSet<Flag>, VariablesError> {
    names
        .iter()
        .map(|n| match flag_by_name(n) {
            Some(f @ (Flag::OnBattery | Flag::Calibrating | Flag::TestInProgress)) => Ok(f),
            _ => Err(spec_err(
                "online_discharging_means",
                format!("{n:?}: only on_battery, test_in_progress or calibrating"),
            )),
        })
        .collect()
}

/// Every literal a variable spec can emit for an enum variable must be one
/// of its tokens: `value`, `fallback`, and the outputs and `default` of any
/// `enum` transform (also inside `from` entries and `transform+`). A literal
/// is normalised like device text (case, separators, `battery.type`
/// aliases) and replaced by its token; anything else is an error.
pub fn normalise_enum_literals(
    source: &str,
    variables: &mut BTreeMap<String, Json>,
    registry: &Registry,
) -> Result<(), VariablesError> {
    for (name, spec) in variables.iter_mut() {
        let Some(entry) = registry.get(name).filter(|e| !e.tokens.is_empty()) else {
            continue;
        };
        let Some(m) = spec.as_object_mut() else {
            continue;
        };
        let mut lits: Vec<&mut Json> = vec![];
        let mut steps: Vec<&mut Json> = vec![];
        for (k, v) in m.iter_mut() {
            match k.as_str() {
                "value" | "fallback" => lits.push(v),
                "transform" | "transform+" => {
                    steps.extend(v.as_array_mut().into_iter().flatten());
                }
                "from" => {
                    for f in v.as_array_mut().into_iter().flatten() {
                        if let Some(t) = f.get_mut("transform") {
                            steps.extend(t.as_array_mut().into_iter().flatten());
                        }
                    }
                }
                _ => {}
            }
        }
        for step in steps {
            if let Some(map) = step.get_mut("enum").and_then(Json::as_object_mut) {
                lits.extend(map.values_mut());
            }
        }
        for lit in lits {
            let token = lit.as_str().and_then(|t| entry.normalise(t));
            match token {
                Some(t) => *lit = Json::String(t.to_owned()),
                None => {
                    let shown = lit.as_str().map_or_else(|| lit.to_string(), str::to_owned);
                    let hint = if shown == "unknown" {
                        "; remove the default, an unmapped value is simply absent"
                    } else {
                        ""
                    };
                    return Err(spec_err(
                        name,
                        format!(
                            "{source}: {shown:?} is not one of {}{hint}",
                            entry.tokens.join(", ")
                        ),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// `value` and `fallback` must fit the variable's registry type.
fn check_types(
    name: &str,
    spec: &VariableSpec,
    ty: Option<ScalarType>,
) -> Result<(), VariablesError> {
    for (what, v) in [("value", &spec.value), ("fallback", &spec.fallback)] {
        if let Some(v) = v
            && coerce(v.clone(), ty).is_none()
        {
            return Err(spec_err(name, format!("{what} {v:?} does not fit {ty:?}")));
        }
    }
    Ok(())
}

fn derive_product(d: &Derive, done: &BTreeMap<Arc<str>, Value>) -> Option<Found> {
    let a = done.get(d.inputs[0].as_str())?;
    let b = done.get(d.inputs[1].as_str())?;
    let x = as_f64(&a.v)? * as_f64(&b.v)? * d.scale;
    let mut provenance = Provenance::Derived;
    for p in [a.provenance, b.provenance] {
        if p == Provenance::Default {
            provenance = provenance.weakest(p);
        }
    }
    Some(Found {
        v: float(x)?,
        provenance,
        source: "derive".into(),
        inputs: BTreeMap::from([
            (Arc::from(d.inputs[0].as_str()), a.provenance),
            (Arc::from(d.inputs[1].as_str()), b.provenance),
        ]),
        ts: a.ts.min(b.ts),
    })
}

/// Dependency order, or a missing-dependency or cycle error.
fn topo(specs: &BTreeMap<String, VariableSpec>) -> Result<Vec<String>, VariablesError> {
    for (name, s) in specs {
        if let Some(d) = &s.derive {
            for i in &d.inputs {
                if !specs.contains_key(i) {
                    return Err(VariablesError::MissingDependency {
                        name: name.clone(),
                        input: i.clone(),
                    });
                }
            }
        }
    }
    let mut indeg: BTreeMap<&str, usize> = BTreeMap::new();
    let mut users: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (name, s) in specs {
        let inputs = s.derive.iter().flat_map(|d| d.inputs.iter());
        let mut n = 0;
        for i in inputs {
            users.entry(i.as_str()).or_default().push(name);
            n += 1;
        }
        indeg.insert(name, n);
    }
    let mut ready: std::collections::VecDeque<&str> = indeg
        .iter()
        .filter(|(_, n)| **n == 0)
        .map(|(k, _)| *k)
        .collect();
    let mut out: Vec<String> = vec![];
    while let Some(n) = ready.pop_front() {
        out.push(n.into());
        for u in users.get(n).into_iter().flatten() {
            if let Some(d) = indeg.get_mut(u) {
                *d -= 1;
                if *d == 0 {
                    ready.push_back(u);
                }
            }
        }
    }
    if out.len() == specs.len() {
        return Ok(out);
    }
    // Every node left has an input left; following inputs reaches a cycle.
    let done: BTreeSet<&str> = out.iter().map(String::as_str).collect();
    let mut at = specs
        .keys()
        .map(String::as_str)
        .find(|k| !done.contains(k))
        .unwrap_or_default();
    let mut seen = BTreeSet::new();
    while seen.insert(at) {
        let next = specs.get(at).and_then(|s| s.derive.as_ref()).and_then(|d| {
            d.inputs
                .iter()
                .map(String::as_str)
                .find(|i| !done.contains(i))
        });
        match next {
            Some(n) => at = n,
            None => break,
        }
    }
    Err(VariablesError::Cycle { name: at.into() })
}

/// NUT-style `ups.status` text; `None` when nothing is known.
pub fn status_text(s: &Status) -> Option<String> {
    // NUT order: FSD, OL/OB, DISCHRG, CHRG, LB, RB, then the rest.
    let mut parts: Vec<&str> = vec![];
    if s.flags.contains(Flag::ShutdownImminent) {
        parts.push("FSD");
    }
    match s.power {
        Power::OnLine => parts.push("OL"),
        Power::OnBattery => parts.push("OB"),
        Power::Unknown => {}
    }
    for (f, t) in [
        (Flag::Discharging, "DISCHRG"),
        (Flag::Charging, "CHRG"),
        (Flag::LowBattery, "LB"),
        (Flag::ReplaceBattery, "RB"),
    ] {
        if s.flags.contains(f) {
            parts.push(t);
        }
    }
    for (f, t) in [
        (Flag::Overload, "OVER"),
        (Flag::Bypass, "BYPASS"),
        (Flag::Boost, "BOOST"),
        (Flag::Buck, "TRIM"),
        (Flag::Calibrating, "CAL"),
    ] {
        if s.flags.contains(f) {
            parts.push(t);
        }
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}
