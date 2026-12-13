//! Data-driven descriptor patches.
//!
//! Patches fix attributes a broken firmware declares wrongly (logical range,
//! physical range, unit, exponent). They are addressed by report ID and HID
//! path, applied after parsing and before mapping. The descriptor checksum
//! is taken over the raw bytes, before any patch.

use std::fmt::Write as _;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::descriptor::ReportDescriptor;

/// Attributes a patch may set. At least one must be present. Sizes are not
/// patchable: changing them would shift every later offset.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchSet {
    pub logical_min: Option<i64>,
    pub logical_max: Option<i64>,
    pub physical_min: Option<i64>,
    pub physical_max: Option<i64>,
    pub unit_exponent: Option<i8>,
    pub unit: Option<u32>,
}

impl PatchSet {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// One patch: the fields at `path` in report `report` get `set`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RawPatch")]
pub struct DescriptorPatch {
    pub path: String,
    pub report: u8,
    pub set: PatchSet,
    /// In a higher layer: drop the inherited entry. Never combined with `set`.
    pub remove: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum ReportId {
    Int(u64),
    Text(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPatch {
    path: String,
    report: ReportId,
    set: Option<PatchSet>,
    // Removed keys, read only to name them in the error.
    reason: Option<serde::de::IgnoredAny>,
    evidence: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    remove: bool,
    when: Option<serde::de::IgnoredAny>,
}

pub(crate) fn report_id(r: ReportId) -> Result<u8, String> {
    let n = match r {
        ReportId::Int(n) => n,
        ReportId::Text(s) => {
            let t = s.trim();
            match t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
                Some(h) => u64::from_str_radix(h, 16),
                None => t.parse(),
            }
            .map_err(|_| format!("report `{s}` is not a number"))?
        }
    };
    u8::try_from(n).map_err(|_| format!("report {n} does not fit a report ID (0..=255)"))
}

impl TryFrom<RawPatch> for DescriptorPatch {
    type Error = String;

    fn try_from(raw: RawPatch) -> Result<Self, String> {
        let report = report_id(raw.report)?;
        for (k, present) in [
            ("reason", raw.reason.is_some()),
            ("evidence", raw.evidence.is_some()),
        ] {
            if present {
                let at = format!("descriptor patch {} report {report:#04x}", raw.path);
                return Err(rupsd_model::profile::removed_key(&at, k));
            }
        }
        if raw.when.is_some() {
            return Err("`when` on a descriptor patch is not supported yet (Next)".to_owned());
        }
        let set = match (raw.remove, raw.set) {
            (true, Some(_)) => return Err("`remove` cannot be combined with `set`".to_owned()),
            (true, None) => PatchSet::default(),
            (false, None) => return Err("patch needs `set` (or `remove: true`)".to_owned()),
            (false, Some(s)) if s.is_empty() => {
                return Err("`set` needs at least one attribute".to_owned());
            }
            (false, Some(s)) => s,
        };
        if set.unit_exponent.is_some_and(|e| !(-8..=7).contains(&e)) {
            return Err("`unit_exponent` must be in -8..=7".to_owned());
        }
        Ok(Self {
            path: raw.path,
            report,
            set,
            remove: raw.remove,
        })
    }
}

/// What happened to one patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchOutcome {
    /// Applied to `matched` fields.
    Applied { matched: usize },
    /// No field has this path and report ID (log a warning; firmware
    /// revisions differ).
    Unmatched,
    /// The result would be inconsistent; nothing was changed.
    Rejected(String),
}

/// Apply `patches` in order. One outcome per patch, same order.
pub fn apply(desc: &mut ReportDescriptor, patches: &[DescriptorPatch]) -> Vec<PatchOutcome> {
    patches.iter().map(|p| apply_one(desc, p)).collect()
}

fn check_range(what: &str, min: i64, max: i64) -> Result<(), String> {
    if min <= max {
        Ok(())
    } else {
        Err(format!("{what} min {min} is above max {max}"))
    }
}

/// Whether `v` fits `bits` bits, signed when `signed`.
fn fits(v: i64, bits: u32, signed: bool) -> bool {
    let Some(full) = 1i64.checked_shl(bits) else {
        return true;
    };
    if signed {
        let half = full / 2;
        v >= half.saturating_neg() && v < half
    } else {
        v >= 0 && v < full
    }
}

fn check_fits(min: i64, max: i64, bits: u32) -> Result<(), String> {
    let signed = min < 0;
    if fits(min, bits, signed) && fits(max, bits, signed) {
        Ok(())
    } else {
        Err(format!(
            "logical range {min}..={max} does not fit {bits} bits"
        ))
    }
}

fn apply_one(desc: &mut ReportDescriptor, p: &DescriptorPatch) -> PatchOutcome {
    let s = &p.set;
    let hit_f: Vec<usize> = desc
        .fields
        .iter()
        .enumerate()
        .filter(|(_, f)| f.report_id == p.report && f.path().as_str() == p.path)
        .map(|(i, _)| i)
        .collect();
    let touches_logical = s.logical_min.is_some() || s.logical_max.is_some();
    let hit_a: Vec<usize> = if touches_logical {
        desc.arrays
            .iter()
            .enumerate()
            .filter(|(_, a)| a.report_id == p.report && a.path().as_str() == p.path)
            .map(|(i, _)| i)
            .collect()
    } else {
        Vec::new()
    };
    if hit_f.is_empty() && hit_a.is_empty() {
        return PatchOutcome::Unmatched;
    }

    // Validate every target first so a patch is never half-applied.
    for f in hit_f.iter().filter_map(|i| desc.fields.get(*i)) {
        if touches_logical {
            let (lo, hi) = (
                s.logical_min.unwrap_or(f.logical_min),
                s.logical_max.unwrap_or(f.logical_max),
            );
            let r = check_range("logical", lo, hi).and_then(|()| check_fits(lo, hi, f.bit_size));
            if let Err(e) = r {
                return PatchOutcome::Rejected(e);
            }
        }
        if s.physical_min.is_some() || s.physical_max.is_some() {
            let r = check_range(
                "physical",
                s.physical_min.unwrap_or(f.physical_min),
                s.physical_max.unwrap_or(f.physical_max),
            );
            if let Err(e) = r {
                return PatchOutcome::Rejected(e);
            }
        }
    }
    for a in hit_a.iter().filter_map(|i| desc.arrays.get(*i)) {
        let (lo, hi) = (
            s.logical_min.unwrap_or(a.logical_min),
            s.logical_max.unwrap_or(a.logical_max),
        );
        let r = check_range("logical", lo, hi).and_then(|()| check_fits(lo, hi, a.bit_size));
        if let Err(e) = r {
            return PatchOutcome::Rejected(e);
        }
    }

    for (_, f) in (desc.fields.iter_mut().enumerate()).filter(|(i, _)| hit_f.contains(i)) {
        if let Some(v) = s.logical_min {
            f.logical_min = v;
        }
        if let Some(v) = s.logical_max {
            f.logical_max = v;
        }
        if f.physical_defaulted && s.physical_min.is_none() && s.physical_max.is_none() {
            f.physical_min = f.logical_min;
            f.physical_max = f.logical_max;
        }
        if let Some(v) = s.physical_min {
            f.physical_min = v;
            f.physical_defaulted = false;
        }
        if let Some(v) = s.physical_max {
            f.physical_max = v;
            f.physical_defaulted = false;
        }
        if let Some(v) = s.unit_exponent {
            f.unit_exponent = v;
        }
        if let Some(v) = s.unit {
            f.unit = v;
        }
    }
    for (_, a) in (desc.arrays.iter_mut().enumerate()).filter(|(i, _)| hit_a.contains(i)) {
        if let Some(v) = s.logical_min {
            a.logical_min = v;
        }
        if let Some(v) = s.logical_max {
            a.logical_max = v;
        }
    }
    PatchOutcome::Applied {
        matched: hit_f.len().saturating_add(hit_a.len()),
    }
}

/// Layer merge: an entry with the same `path`+`report`
/// in `higher` replaces the lower one as a whole; `remove: true` drops it.
/// Lower order is kept, new entries append.
pub fn merge(lower: &[DescriptorPatch], higher: &[DescriptorPatch]) -> Vec<DescriptorPatch> {
    let mut out: Vec<DescriptorPatch> = Vec::new();
    for p in lower.iter().chain(higher) {
        let same = |q: &DescriptorPatch| q.path == p.path && q.report == p.report;
        let pos = out.iter().position(same);
        match (pos, p.remove) {
            (Some(i), true) => {
                out.remove(i);
            }
            (None, true) => {}
            (Some(i), false) => {
                if let Some(slot) = out.get_mut(i) {
                    *slot = p.clone();
                }
            }
            (None, false) => out.push(p.clone()),
        }
    }
    out
}

/// The effective patches of a profile chain: each layer's `hid:` block
/// (the profile's driver data), lowest first, merged with [`merge`]. A
/// layer without `descriptor_patches` adds nothing.
pub fn from_driver_data<'a>(
    layers: impl IntoIterator<Item = &'a serde_json::Value>,
) -> Result<Vec<DescriptorPatch>, String> {
    let mut out = Vec::new();
    for layer in layers {
        let Some(v) = layer.get("descriptor_patches") else {
            continue;
        };
        let list = v.as_array().ok_or("descriptor_patches must be a list")?;
        let mut own = Vec::with_capacity(list.len());
        for (i, p) in list.iter().enumerate() {
            let p: DescriptorPatch = serde_json::from_value(p.clone())
                .map_err(|e| format!("descriptor_patches[{i}]: {e}"))?;
            own.push(p);
        }
        out = merge(&out, &own);
    }
    Ok(out)
}

/// Lowercase hex SHA-256 of the raw descriptor bytes (before any patch).
pub fn descriptor_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut s = String::with_capacity(64);
    for b in digest {
        let _ = write!(s, "{b:02x}");
    }
    s
}
