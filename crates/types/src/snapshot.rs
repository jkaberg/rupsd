//! Canonical values and device view.
use crate::device::{DeviceKey, LifecycleState, ProfileId};
use crate::time::BootTime;
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Value unit (`Value.unit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Unit {
    V,
    Hz,
    #[serde(rename = "%")]
    Percent,
    #[serde(rename = "s")]
    Seconds,
    W,
    VA,
    /// Ampere.
    A,
    /// Ampere-hour.
    Ah,
    /// Degree Celsius.
    #[serde(rename = "°C")]
    Celsius,
}

/// Scalar value. A non-finite float does not serialize.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum Scalar {
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
}

impl Serialize for Scalar {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Scalar::Bool(b) => s.serialize_bool(*b),
            Scalar::Int(i) => s.serialize_i64(*i),
            Scalar::Float(f) if f.is_finite() => s.serialize_f64(*f),
            Scalar::Float(_) => Err(serde::ser::Error::custom("non-finite float value")),
            Scalar::Text(t) => s.serialize_str(t),
        }
    }
}

/// Where a value came from. Declared weakest first, so the
/// derived `Ord` ranks measured > overridden > configured > derived > default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provenance {
    Default,
    Derived,
    Configured,
    Overridden,
    Measured,
}

impl Provenance {
    /// Provenance of a value derived from `self` and `other`: the weaker one.
    /// Any `Default` input gives `Default`.
    pub fn weakest(self, other: Provenance) -> Provenance {
        self.min(other)
    }
}

/// One canonical value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Value {
    pub v: Scalar,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<Unit>,
    pub provenance: Provenance,
    pub source: String,
    /// Provenance of each input, for derived values; empty otherwise.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<Arc<str>, Provenance>,
    pub ts: BootTime,
}

/// Canonical snapshot.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CanonicalSnapshot {
    pub values: BTreeMap<Arc<str>, Value>,
    pub status: Status,
    pub read_at: BootTime,
}

/// Raw status flags (`Status.flags`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Flag {
    OnLine,
    OnBattery,
    LowBattery,
    Charging,
    Discharging,
    Overload,
    ReplaceBattery,
    Bypass,
    Boost,
    Buck,
    TestInProgress,
    Calibrating,
    ShutdownImminent,
    InternalFailure,
}

impl Flag {
    /// Every flag, in the order of the `status` object.
    pub const ALL: [Flag; 14] = [
        Flag::OnLine,
        Flag::OnBattery,
        Flag::LowBattery,
        Flag::Charging,
        Flag::Discharging,
        Flag::Overload,
        Flag::ReplaceBattery,
        Flag::Bypass,
        Flag::Boost,
        Flag::Buck,
        Flag::TestInProgress,
        Flag::Calibrating,
        Flag::ShutdownImminent,
        Flag::InternalFailure,
    ];

    /// The snake_case wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Flag::OnLine => "on_line",
            Flag::OnBattery => "on_battery",
            Flag::LowBattery => "low_battery",
            Flag::Charging => "charging",
            Flag::Discharging => "discharging",
            Flag::Overload => "overload",
            Flag::ReplaceBattery => "replace_battery",
            Flag::Bypass => "bypass",
            Flag::Boost => "boost",
            Flag::Buck => "buck",
            Flag::TestInProgress => "test_in_progress",
            Flag::Calibrating => "calibrating",
            Flag::ShutdownImminent => "shutdown_imminent",
            Flag::InternalFailure => "internal_failure",
        }
    }
}

/// A set of [`Flag`]s.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusFlags(pub BTreeSet<Flag>);

impl StatusFlags {
    pub fn contains(&self, f: Flag) -> bool {
        self.0.contains(&f)
    }
    pub fn insert(&mut self, f: Flag) -> bool {
        self.0.insert(f)
    }
}

/// Power source derived from the flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Power {
    OnLine,
    OnBattery,
    Unknown,
}

/// Device status.
#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    pub power: Power,
    pub flags: StatusFlags,
    /// Flags whose inputs are missing (not false).
    pub unknown: StatusFlags,
}

/// Wire form: `power` plus one boolean per known flag;
/// flags in `unknown` are omitted.
impl Serialize for Status {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut m = s.serialize_map(None)?;
        m.serialize_entry("power", &self.power)?;
        for f in Flag::ALL {
            if !self.unknown.contains(f) {
                m.serialize_entry(f.as_str(), &self.flags.contains(f))?;
            }
        }
        m.end()
    }
}

/// Per-device view published to watchers.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DeviceView {
    pub name: Arc<str>,
    pub key: DeviceKey,
    pub lifecycle: LifecycleState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Arc<CanonicalSnapshot>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_ok: Option<BootTime>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<ProfileId>,
}

/// Plain input to the pure policy.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceInput {
    pub name: Arc<str>,
    pub view: DeviceView,
    /// Per-device values; `Default` is every host value.
    pub settings: SourceSettings,
}

/// The per-device policy values a source carries (scope `P`).
/// `None` means the host value; `ignore_lb: false` means do not ignore.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceSettings {
    pub charge_low: Option<u32>,
    pub runtime_low: Option<std::time::Duration>,
    pub lb_debounce: Option<std::time::Duration>,
    pub ignore_lb: bool,
    /// The longest a self-test may hold the thresholds back.
    pub hold_max: Option<std::time::Duration>,
}

#[cfg(test)]
mod tests {
    use super::Provenance::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn status_matches_contract_example() {
        let mut flags = StatusFlags::default();
        flags.insert(Flag::OnLine);
        flags.insert(Flag::Charging);
        let st = Status {
            power: Power::OnLine,
            flags,
            unknown: StatusFlags::default(),
        };
        let want = json!({"power":"on_line","on_line":true,"on_battery":false,
          "low_battery":false,"charging":true,"discharging":false,"overload":false,
          "replace_battery":false,"bypass":false,"boost":false,"buck":false,
          "test_in_progress":false,"calibrating":false,"shutdown_imminent":false,
          "internal_failure":false});
        assert_eq!(serde_json::to_value(&st).unwrap(), want);
    }

    #[test]
    fn status_omits_unknown_flags() {
        let mut unknown = StatusFlags::default();
        unknown.insert(Flag::Bypass);
        unknown.insert(Flag::Buck);
        let st = Status {
            power: Power::Unknown,
            flags: StatusFlags::default(),
            unknown,
        };
        let v = serde_json::to_value(&st).unwrap();
        assert_eq!(v["power"], "unknown");
        assert!(v.get("bypass").is_none() && v.get("buck").is_none());
        assert_eq!(v["on_line"], false);
        assert_eq!(v.as_object().unwrap().len(), 1 + 14 - 2);
    }

    #[test]
    fn flag_names_match_serde() {
        for f in Flag::ALL {
            assert_eq!(serde_json::to_value(f).unwrap(), f.as_str());
        }
    }

    #[test]
    fn non_finite_scalar_is_error() {
        for f in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(serde_json::to_string(&Scalar::Float(f)).is_err());
        }
        assert_eq!(
            serde_json::to_string(&Scalar::Float(231.0)).unwrap(),
            "231.0"
        );
        assert_eq!(serde_json::to_string(&Scalar::Int(18)).unwrap(), "18");
    }

    #[test]
    fn unit_strings() {
        let got: Vec<_> = [
            Unit::Percent,
            Unit::Seconds,
            Unit::V,
            Unit::Hz,
            Unit::W,
            Unit::VA,
            Unit::A,
            Unit::Ah,
            Unit::Celsius,
        ]
        .iter()
        .map(|u| serde_json::to_value(u).unwrap())
        .collect();
        assert_eq!(got, ["%", "s", "V", "Hz", "W", "VA", "A", "Ah", "°C"]);
        let back: Unit = serde_json::from_str("\"°C\"").unwrap();
        assert_eq!(back, Unit::Celsius);
    }

    #[test]
    fn value_inputs_and_absent() {
        let mut v = Value {
            v: Scalar::Float(129.6),
            unit: Some(Unit::W),
            provenance: Derived,
            source: "derive".into(),
            inputs: BTreeMap::new(),
            ts: BootTime(core::time::Duration::from_secs(1)),
        };
        let j = serde_json::to_value(&v).unwrap();
        assert!(j.get("inputs").is_none());
        v.inputs.insert("ups.load".into(), Measured);
        v.unit = None;
        let j = serde_json::to_value(&v).unwrap();
        assert_eq!(j["inputs"], json!({"ups.load":"measured"}));
        assert!(j.get("unit").is_none());
        assert_eq!(serde_json::from_value::<Value>(j).unwrap(), v);
    }

    #[test]
    fn weakest_table() {
        let order = [Default, Derived, Configured, Overridden, Measured];
        for (i, a) in order.iter().enumerate() {
            for (j, b) in order.iter().enumerate() {
                assert_eq!(a.weakest(*b), order[i.min(j)]);
                assert_eq!(a.weakest(*b), b.weakest(*a));
            }
            assert_eq!(a.weakest(Default), Default);
        }
        assert_eq!(Measured.weakest(Overridden), Overridden);
        assert_eq!(Configured.weakest(Derived), Derived);
    }
}
