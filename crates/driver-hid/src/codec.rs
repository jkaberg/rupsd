//! Report codec: extract and insert field values from
//! and to report bytes, with logical to physical scaling and unit exponent.
//!
//! Report bytes are as returned by GET_REPORT: when the field's `report_id`
//! is non-zero the first byte is the report ID and `Field::bit_offset`
//! counts from the byte after it; with `report_id == 0` there is no prefix.
//! Bit order is little-endian per HID. Fields are 1 to 32 bits wide; wider
//! or zero-width fields give [`CodecError::BadWidth`] (no raw-bytes mode
//! yet). A field is signed when `logical_min < 0` (HID rule).
//!
//! Out-of-range values are returned flagged, never clamped; the variables
//! pipeline decides what to do with them.
//!
//! `Decoded::si` is in SI base units only for the SI Linear system (see
//! below); any other system gets just the exponent applied. Kelvin offsets
//! (temperature) and unit newtypes are applied by the variables pipeline,
//! which reads the field's unit; [`UnitInfo`] exposes the decoded unit item
//! so later layers need not re-decode it.
//!
//! SI conversion: HID "SI Linear" (unit system nibble 1) uses cm, g, s, K,
//! A, cd, so `value_si = physical * 10^(exponent - (2*L + 3*M))` for the
//! signed length nibble `L` and mass nibble `M` of the unit item (volts
//! carry 10^7). For any other unit system (none or the rotation systems) no
//! SI conversion is known and only the exponent is applied.

use thiserror::Error;

use crate::descriptor::{ArrayField, Field, Usage};

/// Widest supported field in bits.
pub const MAX_FIELD_BITS: u32 = 32;

/// Relative tolerance for [`encode_physical`], capped at
/// [`ENCODE_TOLERANCE_MAX_ABS`] raw units.
pub const ENCODE_TOLERANCE: f64 = 1e-9;

/// Absolute cap on the [`encode_physical`] tolerance, in raw units.
pub const ENCODE_TOLERANCE_MAX_ABS: f64 = 1e-3;

/// A HID unit item decoded into its signed nibbles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UnitInfo {
    /// Unit system nibble: 0 none, 1 SI linear, 2 SI rotation, 3 English
    /// linear, 4 English rotation.
    pub system: u8,
    pub length: i8,
    pub mass: i8,
    pub time: i8,
    pub temperature: i8,
    pub current: i8,
    pub luminous: i8,
}

impl UnitInfo {
    /// Decode a raw unit item value.
    pub fn from_unit(unit: u32) -> Self {
        let n = |i: u32| i8::try_from(nibble_signed(unit, i)).unwrap_or(0);
        Self {
            system: u8::try_from(unit & 0xf).unwrap_or(0),
            length: n(1),
            mass: n(2),
            time: n(3),
            temperature: n(4),
            current: n(5),
            luminous: n(6),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Error)]
pub enum CodecError {
    #[error("report has {have} bytes, field needs {need}")]
    ShortReport { need: usize, have: usize },
    #[error("report ID byte is {got:#04x}, field belongs to {want:#04x}")]
    ReportIdMismatch { want: u8, got: u8 },
    #[error("unsupported field width {0} bits (1 to 32 supported)")]
    BadWidth(u32),
    #[error("value {value} outside logical range {min}..={max}")]
    OutOfRange { value: i64, min: i64, max: i64 },
    #[error("value {0} does not fit the field's bit width")]
    DoesNotFit(i64),
    #[error("value {0} is not exactly representable in this field")]
    NotRepresentable(f64),
    #[error("field offset arithmetic overflowed")]
    Overflow,
}

/// A decoded field value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Decoded {
    /// The raw logical value, sign-extended when `logical_min < 0`.
    pub raw: i64,
    /// Raw lies outside `logical_min..=logical_max`.
    pub out_of_range: bool,
    /// After the logical to physical mapping, before the unit exponent.
    pub physical: f64,
    /// Physical value with the unit exponent applied; in SI base units
    /// (V, A, Hz, ...) when `si_linear` is set.
    pub si: f64,
    /// The unit item was in the SI Linear system.
    pub si_linear: bool,
    /// The field's unit item, decoded.
    pub unit: UnitInfo,
}

/// One decoded element of an array field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrayItem {
    /// Element value outside `logical_min..=logical_max`: no usage selected.
    None,
    Usage(Usage),
    /// Element value that selects no declared usage.
    Unknown(i64),
}

fn is_signed(logical_min: i64) -> bool {
    logical_min < 0
}

/// Report payload after the optional report ID byte.
fn payload(report: &[u8], report_id: u8) -> Result<&[u8], CodecError> {
    if report_id == 0 {
        return Ok(report);
    }
    match report.split_first() {
        Some((&got, rest)) if got == report_id => Ok(rest),
        Some((&got, _)) => Err(CodecError::ReportIdMismatch {
            want: report_id,
            got,
        }),
        None => Err(CodecError::ShortReport { need: 1, have: 0 }),
    }
}

fn payload_mut(report: &mut [u8], report_id: u8) -> Result<&mut [u8], CodecError> {
    if report_id == 0 {
        return Ok(report);
    }
    match report.split_first_mut() {
        Some((&mut got, rest)) if got == report_id => Ok(rest),
        Some((&mut got, _)) => Err(CodecError::ReportIdMismatch {
            want: report_id,
            got,
        }),
        None => Err(CodecError::ShortReport { need: 1, have: 0 }),
    }
}

/// Check width and that `data` covers `offset..offset+size` bits.
fn check_span(data_len: usize, report_id: u8, offset: u32, size: u32) -> Result<(), CodecError> {
    if size == 0 || size > MAX_FIELD_BITS {
        return Err(CodecError::BadWidth(size));
    }
    let end = offset.checked_add(size).ok_or(CodecError::Overflow)?;
    let need = usize::try_from(end.div_ceil(8)).map_err(|_| CodecError::Overflow)?;
    if data_len < need {
        let prefix = usize::from(report_id != 0);
        return Err(CodecError::ShortReport {
            need: need.saturating_add(prefix),
            have: data_len.saturating_add(prefix),
        });
    }
    Ok(())
}

fn bit_index(pos: u32) -> Option<(usize, u32)> {
    Some((usize::try_from(pos / 8).ok()?, pos % 8))
}

fn extract_bits(
    report: &[u8],
    report_id: u8,
    offset: u32,
    size: u32,
    signed: bool,
) -> Result<i64, CodecError> {
    let data = payload(report, report_id)?;
    check_span(data.len(), report_id, offset, size)?;
    let mut value: u64 = 0;
    for i in 0..size {
        let pos = offset.checked_add(i).ok_or(CodecError::Overflow)?;
        let (byte, bit) = bit_index(pos).ok_or(CodecError::Overflow)?;
        let set = data.get(byte).is_some_and(|b| (b >> bit) & 1 == 1);
        if set {
            value |= 1u64.checked_shl(i).ok_or(CodecError::Overflow)?;
        }
    }
    let value = i64::try_from(value).map_err(|_| CodecError::Overflow)?;
    if signed {
        let top = 1i64
            .checked_shl(size.saturating_sub(1))
            .ok_or(CodecError::Overflow)?;
        if value >= top {
            let full = 1i64.checked_shl(size).ok_or(CodecError::Overflow)?;
            return value.checked_sub(full).ok_or(CodecError::Overflow);
        }
    }
    Ok(value)
}

/// Raw logical value of a field (sign-extended when `logical_min < 0`).
pub fn extract_raw(field: &Field, report: &[u8]) -> Result<i64, CodecError> {
    extract_bits(
        report,
        field.report_id,
        field.bit_offset,
        field.bit_size,
        is_signed(field.logical_min),
    )
}

fn nibble_signed(unit: u32, index: u32) -> i32 {
    let n = unit.checked_shr(index.saturating_mul(4)).unwrap_or(0) & 0xf;
    let n = i32::try_from(n).unwrap_or(0);
    if n >= 8 { n.saturating_sub(16) } else { n }
}

/// `(decimal exponent to SI, unit is SI Linear)` for a field.
fn si_exponent(field: &Field) -> (i32, bool) {
    let exp = i32::from(field.unit_exponent);
    if field.unit & 0xf != 1 {
        return (exp, false);
    }
    let length = nibble_signed(field.unit, 1);
    let mass = nibble_signed(field.unit, 2);
    let scale = length
        .saturating_mul(2)
        .saturating_add(mass.saturating_mul(3));
    (exp.saturating_sub(scale), true)
}

fn has_physical_range(field: &Field) -> bool {
    field.physical_min != field.physical_max && field.logical_min != field.logical_max
}

// i64 to f64 is lossy above 2^53, irrelevant for fields of at most 32 bits.
#[allow(clippy::cast_precision_loss)]
fn to_f64(v: i64) -> f64 {
    v as f64
}

fn logical_to_physical(field: &Field, raw: i64) -> f64 {
    if !has_physical_range(field) {
        return to_f64(raw);
    }
    let lspan = to_f64(field.logical_max) - to_f64(field.logical_min);
    let pspan = to_f64(field.physical_max) - to_f64(field.physical_min);
    let frac = (to_f64(raw) - to_f64(field.logical_min)) / lspan;
    frac.mul_add(pspan, to_f64(field.physical_min))
}

/// Decode a field: raw value, range flag, physical and SI values.
pub fn decode(field: &Field, report: &[u8]) -> Result<Decoded, CodecError> {
    let raw = extract_raw(field, report)?;
    let physical = logical_to_physical(field, raw);
    let (exp, si_linear) = si_exponent(field);
    Ok(Decoded {
        raw,
        out_of_range: raw < field.logical_min || raw > field.logical_max,
        physical,
        si: physical * 10f64.powi(exp),
        si_linear,
        unit: UnitInfo::from_unit(field.unit),
    })
}

/// Decode every element of an array field.
pub fn decode_array(array: &ArrayField, report: &[u8]) -> Result<Vec<ArrayItem>, CodecError> {
    let signed = is_signed(array.logical_min);
    let mut out = Vec::new();
    for i in 0..array.count {
        let step = i.checked_mul(array.bit_size).ok_or(CodecError::Overflow)?;
        let offset = array
            .bit_offset
            .checked_add(step)
            .ok_or(CodecError::Overflow)?;
        let v = extract_bits(report, array.report_id, offset, array.bit_size, signed)?;
        out.push(if v < array.logical_min || v > array.logical_max {
            ArrayItem::None
        } else {
            array
                .usage_for_value(v)
                .map_or(ArrayItem::Unknown(v), ArrayItem::Usage)
        });
    }
    Ok(out)
}

/// Write a raw logical value into `report`, leaving all other bits intact.
///
/// `report` includes the report ID byte when the field has one, and its ID
/// must match. Errors when `raw` is outside `logical_min..=logical_max` or
/// does not fit the field's bit width.
pub fn insert_raw(field: &Field, report: &mut [u8], raw: i64) -> Result<(), CodecError> {
    if raw < field.logical_min || raw > field.logical_max {
        return Err(CodecError::OutOfRange {
            value: raw,
            min: field.logical_min,
            max: field.logical_max,
        });
    }
    let size = field.bit_size;
    let data = payload_mut(report, field.report_id)?;
    check_span(data.len(), field.report_id, field.bit_offset, size)?;
    let full = 1i64.checked_shl(size).ok_or(CodecError::Overflow)?;
    let (lo, hi) = if is_signed(field.logical_min) {
        let half = full / 2;
        (half.saturating_neg(), half)
    } else {
        (0, full)
    };
    if raw < lo || raw >= hi {
        return Err(CodecError::DoesNotFit(raw));
    }
    let bits = u64::try_from(raw.rem_euclid(full)).map_err(|_| CodecError::Overflow)?;
    for i in 0..size {
        let pos = field
            .bit_offset
            .checked_add(i)
            .ok_or(CodecError::Overflow)?;
        let (byte, bit) = bit_index(pos).ok_or(CodecError::Overflow)?;
        let set = bits.checked_shr(i).is_some_and(|b| b & 1 == 1);
        let mask = 1u8.checked_shl(bit).ok_or(CodecError::Overflow)?;
        let b = data.get_mut(byte).ok_or(CodecError::Overflow)?;
        if set {
            *b |= mask;
        } else {
            *b &= !mask;
        }
    }
    Ok(())
}

/// Inverse of [`decode`]: the raw logical value for an SI value.
///
/// Refuses values that are not an integer raw value within a relative
/// tolerance of [`ENCODE_TOLERANCE`] (so 27.15 V on a 0.1 V field fails
/// instead of silently rounding). The result is not range-checked; that
/// happens in [`insert_raw`].
pub fn encode_physical(field: &Field, si: f64) -> Result<i64, CodecError> {
    let (exp, _) = si_exponent(field);
    let physical = si / 10f64.powi(exp);
    let raw_f = if has_physical_range(field) {
        let lspan = to_f64(field.logical_max) - to_f64(field.logical_min);
        let pspan = to_f64(field.physical_max) - to_f64(field.physical_min);
        ((physical - to_f64(field.physical_min)) / pspan).mul_add(lspan, to_f64(field.logical_min))
    } else {
        physical
    };
    let rounded = raw_f.round();
    let tol = (ENCODE_TOLERANCE * rounded.abs().max(1.0)).min(ENCODE_TOLERANCE_MAX_ABS);
    if !raw_f.is_finite() || (raw_f - rounded).abs() > tol {
        return Err(CodecError::NotRepresentable(si));
    }
    // Saturating float to int cast; the range check in insert_raw rejects it.
    #[allow(clippy::cast_possible_truncation)]
    Ok(rounded as i64)
}
