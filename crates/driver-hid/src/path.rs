//! Canonical HID paths, e.g. `UPS.PowerSummary.RemainingCapacity`.
//!
//! The usage name table below is our own text, written from the USB HID Power
//! Device Class usage tables (pages 0x84 and 0x85). Nothing is copied from NUT.
//!
//! Names follow the PDC spec except where NUT's established spelling differs
//! (e.g. `iDeviceChemistry`), because paths must compare with NUT output.
//! `SwitchOnOff` is the spec's "SwitchOn/Off" with the slash removed (path-safe).
//!
//! A collection without a usage gets the segment `0000:0000`; this keeps the
//! path well-formed and stable (APC devices have such collections).

use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::fmt;

use crate::descriptor::{ArrayField, CollectionEntry, Field, ReportDescriptor, Usage, UsageEntry};

/// Power Device page.
pub const PAGE_POWER_DEVICE: u16 = 0x84;
/// Battery System page.
pub const PAGE_BATTERY_SYSTEM: u16 = 0x85;

/// Usage names of the Power Device page, sorted by id.
const POWER_DEVICE: &[(u16, &str)] = &[
    (0x01, "iName"),
    (0x02, "PresentStatus"),
    (0x03, "ChangedStatus"),
    (0x04, "UPS"),
    (0x05, "PowerSupply"),
    (0x10, "BatterySystem"),
    (0x11, "BatterySystemID"),
    (0x12, "Battery"),
    (0x13, "BatteryID"),
    (0x14, "Charger"),
    (0x15, "ChargerID"),
    (0x16, "PowerConverter"),
    (0x17, "PowerConverterID"),
    (0x18, "OutletSystem"),
    (0x19, "OutletSystemID"),
    (0x1a, "Input"),
    (0x1b, "InputID"),
    (0x1c, "Output"),
    (0x1d, "OutputID"),
    (0x1e, "Flow"),
    (0x1f, "FlowID"),
    (0x20, "Outlet"),
    (0x21, "OutletID"),
    (0x22, "Gang"),
    (0x23, "GangID"),
    (0x24, "PowerSummary"),
    (0x25, "PowerSummaryID"),
    (0x30, "Voltage"),
    (0x31, "Current"),
    (0x32, "Frequency"),
    (0x33, "ApparentPower"),
    (0x34, "ActivePower"),
    (0x35, "PercentLoad"),
    (0x36, "Temperature"),
    (0x37, "Humidity"),
    (0x38, "BadCount"),
    (0x40, "ConfigVoltage"),
    (0x41, "ConfigCurrent"),
    (0x42, "ConfigFrequency"),
    (0x43, "ConfigApparentPower"),
    (0x44, "ConfigActivePower"),
    (0x45, "ConfigPercentLoad"),
    (0x46, "ConfigTemperature"),
    (0x47, "ConfigHumidity"),
    (0x50, "SwitchOnControl"),
    (0x51, "SwitchOffControl"),
    (0x52, "ToggleControl"),
    (0x53, "LowVoltageTransfer"),
    (0x54, "HighVoltageTransfer"),
    (0x55, "DelayBeforeReboot"),
    (0x56, "DelayBeforeStartup"),
    (0x57, "DelayBeforeShutdown"),
    (0x58, "Test"),
    (0x59, "ModuleReset"),
    (0x5a, "AudibleAlarmControl"),
    (0x60, "Present"),
    (0x61, "Good"),
    (0x62, "InternalFailure"),
    (0x63, "VoltageOutOfRange"),
    (0x64, "FrequencyOutOfRange"),
    (0x65, "Overload"),
    (0x66, "OverCharged"),
    (0x67, "OverTemperature"),
    (0x68, "ShutdownRequested"),
    (0x69, "ShutdownImminent"),
    // Spec: "SwitchOn/Off"; slash removed to stay path-safe.
    (0x6b, "SwitchOnOff"),
    (0x6c, "Switchable"),
    (0x6d, "Used"),
    (0x6e, "Boost"),
    (0x6f, "Buck"),
    (0x70, "Initialized"),
    (0x71, "Tested"),
    (0x72, "AwaitingPower"),
    (0x73, "CommunicationLost"),
    (0xfd, "iManufacturer"),
    (0xfe, "iProduct"),
    (0xff, "iSerialNumber"),
];

/// Usage names of the Battery System page, sorted by id.
const BATTERY_SYSTEM: &[(u16, &str)] = &[
    (0x01, "SMBBatteryMode"),
    (0x02, "SMBBatteryStatus"),
    (0x03, "SMBAlarmWarning"),
    (0x04, "SMBChargerMode"),
    (0x05, "SMBChargerStatus"),
    (0x06, "SMBChargerSpecInfo"),
    (0x07, "SMBSelectorState"),
    (0x08, "SMBSelectorPresets"),
    (0x09, "SMBSelectorInfo"),
    (0x10, "OptionalMfgFunction1"),
    (0x11, "OptionalMfgFunction2"),
    (0x12, "OptionalMfgFunction3"),
    (0x13, "OptionalMfgFunction4"),
    (0x14, "OptionalMfgFunction5"),
    (0x15, "ConnectionToSMBus"),
    (0x16, "OutputConnection"),
    (0x17, "ChargerConnection"),
    (0x18, "BatteryInsertion"),
    (0x19, "UseNext"),
    (0x1a, "OKToUse"),
    (0x1b, "BatterySupported"),
    (0x1c, "SelectorRevision"),
    (0x1d, "ChargingIndicator"),
    (0x28, "ManufacturerAccess"),
    (0x29, "RemainingCapacityLimit"),
    (0x2a, "RemainingTimeLimit"),
    (0x2b, "AtRate"),
    (0x2c, "CapacityMode"),
    (0x2d, "BroadcastToCharger"),
    (0x2e, "PrimaryBattery"),
    (0x2f, "ChargeController"),
    (0x40, "TerminateCharge"),
    (0x41, "TerminateDischarge"),
    (0x42, "BelowRemainingCapacityLimit"),
    (0x43, "RemainingTimeLimitExpired"),
    (0x44, "Charging"),
    (0x45, "Discharging"),
    (0x46, "FullyCharged"),
    (0x47, "FullyDischarged"),
    (0x48, "ConditioningFlag"),
    (0x49, "AtRateOK"),
    (0x4a, "SMBErrorCode"),
    (0x4b, "NeedReplacement"),
    (0x60, "AtRateTimeToFull"),
    (0x61, "AtRateTimeToEmpty"),
    (0x62, "AverageCurrent"),
    (0x63, "MaxError"),
    (0x64, "RelativeStateOfCharge"),
    (0x65, "AbsoluteStateOfCharge"),
    (0x66, "RemainingCapacity"),
    (0x67, "FullChargeCapacity"),
    (0x68, "RunTimeToEmpty"),
    (0x69, "AverageTimeToEmpty"),
    (0x6a, "AverageTimeToFull"),
    (0x6b, "CycleCount"),
    (0x80, "BatteryPackModelLevel"),
    (0x81, "InternalChargeController"),
    (0x82, "PrimaryBatterySupport"),
    (0x83, "DesignCapacity"),
    (0x84, "SpecificationInfo"),
    (0x85, "ManufacturerDate"),
    (0x86, "SerialNumber"),
    (0x87, "iManufacturerName"),
    (0x88, "iDeviceName"),
    // NUT spelling (spec: DeviceChemistry string index), kept to match NUT paths.
    (0x89, "iDeviceChemistry"),
    (0x8a, "ManufacturerData"),
    (0x8b, "Rechargable"),
    (0x8c, "WarningCapacityLimit"),
    (0x8d, "CapacityGranularity1"),
    (0x8e, "CapacityGranularity2"),
    (0x8f, "iOEMInformation"),
    (0xc0, "InhibitCharge"),
    (0xc1, "EnablePolling"),
    (0xc2, "ResetToZero"),
    (0xd0, "ACPresent"),
    (0xd1, "BatteryPresent"),
    (0xd2, "PowerFail"),
    (0xd3, "AlarmInhibited"),
    (0xd4, "ThermistorUnderRange"),
    (0xd5, "ThermistorHot"),
    (0xd6, "ThermistorCold"),
    (0xd7, "ThermistorOverRange"),
    (0xd8, "VoltageOutOfRange"),
    (0xd9, "CurrentOutOfRange"),
    (0xda, "CurrentNotRegulated"),
    (0xdb, "VoltageNotRegulated"),
    (0xdc, "MasterMode"),
    (0xf0, "ChargerSelectorSupport"),
    (0xf1, "ChargerSpec"),
    (0xf2, "Level2"),
    (0xf3, "Level3"),
];

/// Name from our table, or `None` for unknown usages and other pages.
pub fn usage_name(usage: Usage) -> Option<&'static str> {
    let table = match usage.page {
        PAGE_POWER_DEVICE => POWER_DEVICE,
        PAGE_BATTERY_SYSTEM => BATTERY_SYSTEM,
        _ => return None,
    };
    let i = table.binary_search_by_key(&usage.id, |&(id, _)| id).ok()?;
    table.get(i).map(|&(_, name)| name)
}

/// Path segment of a usage: its name, else lowercase hex `pppp:uuuu`.
/// A collection without a usage is `0000:0000`.
pub fn usage_segment(usage: Usage) -> String {
    match usage_name(usage) {
        Some(n) => n.to_owned(),
        None => format!("{:04x}:{:04x}", usage.page, usage.id),
    }
}

/// Canonical dotted HID path.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct HidPath(String);

impl HidPath {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The path's segments (split on `.`).
    pub fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split('.').filter(|s| !s.is_empty())
    }
}

impl fmt::Display for HidPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

// Borrow requires Hash/Eq/Ord of HidPath to agree with str. The derives on the
// single String field delegate to String, which behaves exactly like str.
impl Borrow<str> for HidPath {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for HidPath {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

fn push_seg(out: &mut String, seg: &str) {
    if !out.is_empty() {
        out.push('.');
    }
    out.push_str(seg);
}

/// Path of a collection stack. Vendor-defined collection types (0x80..=0xFF)
/// add an `[n]` segment, n = type byte minus 0x80.
pub fn collections_path(collections: &[CollectionEntry]) -> HidPath {
    let mut out = String::new();
    for c in collections {
        let seg = c
            .usage
            .map_or_else(|| "0000:0000".to_owned(), usage_segment);
        push_seg(&mut out, &seg);
        if c.kind >= 0x80 {
            push_seg(&mut out, &format!("[{}]", c.kind.saturating_sub(0x80)));
        }
    }
    HidPath(out)
}

fn with_usage(base: HidPath, usage: Usage) -> HidPath {
    let mut out = base.0;
    push_seg(&mut out, &usage_segment(usage));
    HidPath(out)
}

impl Field {
    /// Canonical path: collection stack, then the field's usage.
    pub fn path(&self) -> HidPath {
        with_usage(collections_path(&self.collections), self.usage)
    }
}

impl ArrayField {
    /// Path of the array's collection position.
    pub fn path(&self) -> HidPath {
        collections_path(&self.collections)
    }

    /// Path of one usage the array can select.
    pub fn usage_path(&self, usage: Usage) -> HidPath {
        with_usage(self.path(), usage)
    }

    /// Every usage the array can select (ranges expanded), with its path.
    pub fn usage_paths(&self) -> impl Iterator<Item = (Usage, HidPath)> + '_ {
        self.usages.iter().flat_map(move |e| {
            let (lo, hi) = match *e {
                UsageEntry::One(u) => (u, u),
                UsageEntry::Range { lo, hi } => (lo, hi),
            };
            (lo.id..=hi.id).map(move |id| {
                let u = Usage { page: lo.page, id };
                (u, self.usage_path(u))
            })
        })
    }
}

/// Lookup from path to fields. A path may occur several times (Input and
/// Feature copies, other report ids).
#[derive(Debug, Default)]
pub struct PathIndex<'a> {
    fields: BTreeMap<HidPath, Vec<&'a Field>>,
    arrays: BTreeMap<HidPath, Vec<&'a ArrayField>>,
}

impl<'a> PathIndex<'a> {
    pub fn new(desc: &'a ReportDescriptor) -> Self {
        let mut idx = Self::default();
        for f in &desc.fields {
            idx.fields.entry(f.path()).or_default().push(f);
        }
        for a in &desc.arrays {
            idx.arrays.entry(a.path()).or_default().push(a);
        }
        idx
    }

    /// Variable fields at `path`, in descriptor order.
    ///
    /// One path can hold different usages (`VoltageOutOfRange` is on both
    /// 0x84:0x63 and 0x85:0xd8) and copies in several reports and kinds, so
    /// callers pick by usage and kind.
    pub fn fields(&self, path: &str) -> &[&'a Field] {
        self.fields.get(path).map_or(&[], Vec::as_slice)
    }

    /// Array fields whose collection position is `path`.
    pub fn arrays(&self, path: &str) -> &[&'a ArrayField] {
        self.arrays.get(path).map_or(&[], Vec::as_slice)
    }

    /// All paths of variable fields, sorted.
    pub fn field_paths(&self) -> impl Iterator<Item = &HidPath> {
        self.fields.keys()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn u(page: u16, id: u16) -> Usage {
        Usage { page, id }
    }

    fn c(page: u16, id: u16, kind: u8) -> CollectionEntry {
        CollectionEntry {
            usage: Some(u(page, id)),
            kind,
        }
    }

    #[test]
    fn tables_sorted_and_unique() {
        for t in [POWER_DEVICE, BATTERY_SYSTEM] {
            assert!(t.windows(2).all(|w| w[0].0 < w[1].0));
        }
    }

    #[test]
    fn names_and_hex_fallback() {
        assert_eq!(usage_segment(u(0x84, 0x24)), "PowerSummary");
        assert_eq!(usage_segment(u(0x85, 0x66)), "RemainingCapacity");
        assert_eq!(usage_segment(u(0x84, 0x7777)), "0084:7777");
        assert_eq!(usage_segment(u(0x84, 0x00)), "0084:0000");
        assert_eq!(usage_segment(u(0xffff, 0xe2)), "ffff:00e2");
        assert_eq!(usage_segment(u(0x01, 0x02)), "0001:0002");
    }

    #[test]
    fn bracket_rule() {
        let p = collections_path(&[c(0x84, 4, 1), c(0x84, 0x1e, 0x84)]);
        assert_eq!(p.as_str(), "UPS.Flow.[4]");
        let p = collections_path(&[c(0x84, 0x1a, 0x81)]);
        assert_eq!(p.as_str(), "Input.[1]");
        let p = collections_path(&[c(0x84, 0x1a, 0x80), c(0x84, 0x1c, 0xff)]);
        assert_eq!(p.as_str(), "Input.[0].Output.[127]");
        // Standard types add no index.
        let p = collections_path(&[c(0x84, 4, 0), c(0x84, 0x24, 2), c(0x84, 0x1a, 0x7f)]);
        assert_eq!(p.as_str(), "UPS.PowerSummary.Input");
    }

    #[test]
    fn collection_without_usage() {
        let p = collections_path(&[CollectionEntry {
            usage: None,
            kind: 1,
        }]);
        assert_eq!(p.as_str(), "0000:0000");
        assert_eq!(collections_path(&[]).as_str(), "");
    }

    #[test]
    fn array_usage_paths() {
        let a = ArrayField {
            kind: crate::descriptor::ReportKind::Input,
            report_id: 1,
            bit_offset: 0,
            bit_size: 8,
            count: 1,
            usages: vec![
                UsageEntry::One(u(0x84, 0x61)),
                UsageEntry::Range {
                    lo: u(0x84, 0x65),
                    hi: u(0x84, 0x66),
                },
            ],
            logical_min: 0,
            logical_max: 3,
            flags: 0,
            collections: vec![c(0x84, 4, 1)],
        };
        assert_eq!(a.path().as_str(), "UPS");
        let v: Vec<String> = a.usage_paths().map(|(_, p)| p.to_string()).collect();
        assert_eq!(v, ["UPS.Good", "UPS.Overload", "UPS.OverCharged"]);
    }
}
