//! Device identity, lifecycle and raw reads.
use crate::time::BootTime;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Opaque device key with a driver prefix.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DeviceKey(pub String);

/// Profile identifier (`DeviceView.profile`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ProfileId(pub Arc<str>);

/// Opaque driver field path (`write`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FieldPath(pub String);

/// The driver paths read on every poll, in two tiers: `first` the
/// policy's inputs, `then` what only tells a self-test from an outage. A
/// path in both is in `first`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuickPaths {
    pub first: std::collections::BTreeSet<FieldPath>,
    pub then: std::collections::BTreeSet<FieldPath>,
}

impl QuickPaths {
    /// Every quick path.
    pub fn all(&self) -> impl Iterator<Item = &FieldPath> {
        self.first.union(&self.then)
    }
}

/// Device lifecycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecycleState {
    Absent,
    Connecting,
    Online,
    Degraded,
    Recovering { cause: ErrorClass },
    Lost,
    NeedsIntervention { hint: String },
}

impl LifecycleState {
    /// The plain snake_case name used for the meta `lifecycle` field.
    pub fn as_str(&self) -> &'static str {
        match self {
            LifecycleState::Absent => "absent",
            LifecycleState::Connecting => "connecting",
            LifecycleState::Online => "online",
            LifecycleState::Degraded => "degraded",
            LifecycleState::Recovering { .. } => "recovering",
            LifecycleState::Lost => "lost",
            LifecycleState::NeedsIntervention { .. } => "needs_intervention",
        }
    }
}

impl Serialize for LifecycleState {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

/// Generic error class; the driver adds a detail string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorClass {
    Gone,
    Busy,
    Access,
    Timeout,
    Protocol,
    BadData,
    Config,
}

/// Driver error: class plus the driver's detail.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{class:?}: {detail}")]
pub struct DriverError {
    pub class: ErrorClass,
    pub detail: String,
}

/// Result of `Connection::recover`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recovery {
    Reopened,
    Gone,
    NeedsIntervention { hint: String },
}

/// Discovery stream item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoverEvent {
    /// `instance` is the driver's own description of this appearance; it
    /// is the same on `Removed`.
    Added {
        key: DeviceKey,
        instance: String,
    },
    Removed {
        key: DeviceKey,
        instance: String,
    },
}

/// What a connection knows about its device (`identity`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub physical_key: DeviceKey,
    /// Driver-namespaced matching keys, opaque to the core.
    pub matching_keys: BTreeMap<Arc<str>, String>,
    /// Auto-name slug (`DeviceView.name`).
    pub auto_name: Arc<str>,
}

/// Every raw field a device offers (`catalogue`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FieldCatalogue {
    pub fields: Vec<FieldPath>,
}

/// A raw, uninterpreted field value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RawValue {
    Int(i64),
    Float(f64),
    Bool(bool),
    Text(String),
    Bytes(Vec<u8>),
}

/// One raw field with its read time.
#[derive(Debug, Clone, PartialEq)]
pub struct RawField {
    /// The value as the device sent it (for `hid`: the logical integer).
    pub value: RawValue,
    /// The driver's scaled value in SI units, where the driver scales
    /// (`invalid: {scaled: ..}` reads it).
    pub scaled: Option<f64>,
    /// Outside the range the device declares for this field; kept, not
    /// clamped, so the variables pipeline decides.
    pub out_of_range: bool,
    pub read_at: BootTime,
}

/// Raw paths in which a driver hands over what the device says about itself
/// (manufacturer, product and serial strings). The variables pipeline maps
/// them to `ups.mfr`, `ups.model` and `ups.serial`; they never show up as
/// `raw.*` values.
pub const RAW_IDENTITY_MANUFACTURER: &str = "identity.manufacturer";
pub const RAW_IDENTITY_PRODUCT: &str = "identity.product";
pub const RAW_IDENTITY_SERIAL: &str = "identity.serial";

/// Raw read result.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RawSnapshot {
    pub fields: BTreeMap<FieldPath, RawField>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_is_plain_string() {
        let cases = [
            (LifecycleState::Absent, "absent"),
            (LifecycleState::Connecting, "connecting"),
            (LifecycleState::Online, "online"),
            (LifecycleState::Degraded, "degraded"),
            (
                LifecycleState::Recovering {
                    cause: ErrorClass::Timeout,
                },
                "recovering",
            ),
            (LifecycleState::Lost, "lost"),
            (
                LifecycleState::NeedsIntervention { hint: "h".into() },
                "needs_intervention",
            ),
        ];
        for (l, name) in cases {
            assert_eq!(l.as_str(), name);
            assert_eq!(serde_json::to_value(&l).unwrap(), name);
        }
    }

    #[test]
    fn removed_carries_instance() {
        let e = DiscoverEvent::Removed {
            key: DeviceKey("hid:1".into()),
            instance: "1-5".into(),
        };
        assert!(matches!(e, DiscoverEvent::Removed { instance, .. } if instance == "1-5"));
    }
}
