//! HID report descriptor parser.
//!
//! Turns raw descriptor bytes into [`Field`]s. Constant fields are kept
//!. Naming fields with HID paths is a later step; each field keeps
//! its collection stack so a path can be built from it.
//!
//! Rules:
//! - Variable items (main flag bit 1 set): one [`Field`] per data element
//!   (`report_count` elements). Usages are assigned in order and the last one
//!   repeats when there are fewer usages than elements.
//! - Array items (bit 1 clear): an element holds an index into the usage list,
//!   so the item is one [`ArrayField`] (offset of the first element, element
//!   size, count) with its ordered [`UsageEntry`] list; usage ranges stay
//!   ranges. [`ArrayField::usage_for_value`] maps an element value to a usage.
//!   Naming and codecs read `fields` for variables and `arrays` for arrays.
//! - Elements with no usage at all are padding. They are not fields: one
//!   [`Padding`] entry per main item. The "45 fields" of the PPC fixture are
//!   elements with a usage (Constant or not); padding is not counted.
//! - Offsets are per (kind, report id) and exclude the report ID byte.
//! - Locals reset after every main item. A usage's page is taken when the
//!   Usage item is read; a Usage Min/Max pair is resolved when the Max is
//!   read (extended 4-byte usages carry their own page). In a delimiter set
//!   only the first branch is kept (Linux). Designator and string locals are
//!   ignored. Long items are skipped.
//! - Tolerance like Linux and NUT: unknown main tags, reserved item types,
//!   trailing zero bytes and missing End Collections are skipped or accepted
//!   and recorded in [`ReportDescriptor::warnings`]. Unknown global tags are
//!   errors.
//! - Logical min is signed; logical max is signed only if min is negative
//!   (else unsigned). Raw values are kept. Physical min/max both 0 means
//!   "same as logical" (HID spec).
//! - Unit exponent: a value 0..=15 is a 4-bit signed nibble (7 => 7,
//!   0x0E => -2); any other value is read as a full-width signed integer of
//!   the item's size (some devices send 0xFE for -2).
//! - Any error returns no partial result.

use std::collections::BTreeMap;

use thiserror::Error;

/// Maximum collection nesting depth.
pub const MAX_COLLECTION_DEPTH: usize = 32;
/// Maximum Push nesting depth.
pub const MAX_PUSH_DEPTH: usize = 16;
/// Maximum number of fields plus array fields.
pub const MAX_FIELDS: usize = 4096;
/// Maximum usage entries (single usages and ranges) collected for one main item.
pub const MAX_USAGES_PER_ITEM: usize = 1024;
/// Maximum bits of one main item (`report_size * report_count`).
pub const MAX_ITEM_BITS: u32 = 1 << 16;
/// Maximum bits of one report.
pub const MAX_REPORT_BITS: u32 = 1 << 17;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DescriptorError {
    #[error("item at byte {0} is truncated")]
    Truncated(usize),
    #[error("unknown item tag {tag:#x} (type {typ}) at byte {at}")]
    UnknownTag { typ: u8, tag: u8, at: usize },
    #[error("pop with empty push stack at byte {0}")]
    PopEmpty(usize),
    #[error("push stack deeper than {MAX_PUSH_DEPTH} at byte {0}")]
    PushTooDeep(usize),
    #[error("end collection without collection at byte {0}")]
    UnbalancedEnd(usize),
    #[error("collection nesting deeper than {MAX_COLLECTION_DEPTH} at byte {0}")]
    CollectionTooDeep(usize),
    #[error("invalid report id {0}")]
    BadReportId(u32),
    #[error("too many usages at byte {0}")]
    TooManyUsages(usize),
    #[error("more than {MAX_FIELDS} fields at byte {0}")]
    TooManyFields(usize),
    #[error("report size/count too large at byte {0}")]
    TooLarge(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReportKind {
    Input,
    Output,
    Feature,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Usage {
    pub page: u16,
    pub id: u16,
}

/// One entry of a usage list: a single usage or a Usage Min/Max range
/// (inclusive, same page).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageEntry {
    One(Usage),
    Range { lo: Usage, hi: Usage },
}

impl UsageEntry {
    fn first(self) -> Usage {
        match self {
            Self::One(u) => u,
            Self::Range { lo, .. } => lo,
        }
    }
}

/// Something odd the parser tolerated. `at` is the byte offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseWarning {
    /// Main item with an unknown tag, skipped.
    UnknownMainTag { tag: u8, at: usize },
    /// Short item of the reserved type 3, skipped.
    ReservedItem { at: usize },
    /// Zero bytes up to the end of the descriptor, skipped.
    TrailingZeros { at: usize },
    /// Usage Maximum without a Minimum, below it, or on another page: skipped.
    BadUsageRange { at: usize },
    /// End of input with `open` collections still open, accepted.
    UnclosedCollections { open: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CollectionEntry {
    /// First usage of the collection, if it had one.
    pub usage: Option<Usage>,
    /// Collection type byte (0x01 application, 0x84 vendor, ...).
    pub kind: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub kind: ReportKind,
    pub report_id: u8,
    pub bit_offset: u32,
    pub bit_size: u32,
    pub usage: Usage,
    pub logical_min: i64,
    pub logical_max: i64,
    pub physical_min: i64,
    pub physical_max: i64,
    /// The descriptor declared physical 0/0, so the physical range was copied
    /// from the logical one. A patch then moves both together.
    pub physical_defaulted: bool,
    pub unit: u32,
    pub unit_exponent: i8,
    /// Raw main item flag bits (bit 0 Constant, 1 Variable, 2 Relative, ...).
    pub flags: u32,
    pub collections: Vec<CollectionEntry>,
}

impl Field {
    pub fn is_constant(&self) -> bool {
        self.flags & 0x01 != 0
    }
    pub fn is_variable(&self) -> bool {
        self.flags & 0x02 != 0
    }
    pub fn is_relative(&self) -> bool {
        self.flags & 0x04 != 0
    }
}

/// An Array main item (flag bit 1 clear). Each of the `count` elements,
/// `bit_size` bits wide from `bit_offset`, holds an index into `usages`:
/// element value `logical_min` selects the first usage of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArrayField {
    pub kind: ReportKind,
    pub report_id: u8,
    pub bit_offset: u32,
    /// Size of one element in bits.
    pub bit_size: u32,
    pub count: u32,
    /// Ordered usage list; ranges are not expanded.
    pub usages: Vec<UsageEntry>,
    pub logical_min: i64,
    pub logical_max: i64,
    pub flags: u32,
    pub collections: Vec<CollectionEntry>,
}

impl ArrayField {
    /// Usage selected by an element value, or `None` when out of range.
    pub fn usage_for_value(&self, value: i64) -> Option<Usage> {
        let mut idx = u32::try_from(value.checked_sub(self.logical_min)?).ok()?;
        for entry in &self.usages {
            match *entry {
                UsageEntry::One(u) => {
                    if idx == 0 {
                        return Some(u);
                    }
                    idx = idx.saturating_sub(1);
                }
                UsageEntry::Range { lo, hi } => {
                    let span = u32::from(hi.id.saturating_sub(lo.id)).saturating_add(1);
                    if idx < span {
                        let id = u16::try_from(u32::from(lo.id).saturating_add(idx)).ok()?;
                        return Some(Usage { page: lo.page, id });
                    }
                    idx = idx.saturating_sub(span);
                }
            }
        }
        None
    }
}

/// Bits of a main item that carry no usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Padding {
    pub kind: ReportKind,
    pub report_id: u8,
    pub bit_offset: u32,
    pub bit_len: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReportDescriptor {
    /// Variable items, one per element.
    pub fields: Vec<Field>,
    /// Array items.
    pub arrays: Vec<ArrayField>,
    /// Tolerated oddities, in input order.
    pub warnings: Vec<ParseWarning>,
    pub padding: Vec<Padding>,
    /// Bits per report, excluding the report ID byte.
    report_bits: BTreeMap<(ReportKind, u8), u32>,
    /// Ids whose Input report is read beside their Feature report
    /// (`hid.input_reports`); only ids declared both ways.
    input_beside: std::collections::BTreeSet<u8>,
}

impl ReportDescriptor {
    /// Declared report IDs of a kind (0 means "no report ID").
    pub fn report_ids(&self, kind: ReportKind) -> impl Iterator<Item = u8> + '_ {
        self.report_bits
            .keys()
            .filter(move |(k, _)| *k == kind)
            .map(|(_, id)| *id)
    }

    /// Report length in bytes, excluding the report ID byte.
    pub fn report_len_bytes(&self, kind: ReportKind, id: u8) -> Option<u32> {
        let bits = self.report_bits.get(&(kind, id))?;
        Some(bits.div_ceil(8))
    }

    /// Forget the reports with these ids, of every kind (`hid.skip_reports`):
    /// no read plan, path or command sees them afterwards.
    pub fn drop_reports(&mut self, ids: &std::collections::BTreeSet<u8>) {
        if ids.is_empty() {
            return;
        }
        self.fields.retain(|f| !ids.contains(&f.report_id));
        self.arrays.retain(|a| !ids.contains(&a.report_id));
        self.padding.retain(|p| !ids.contains(&p.report_id));
        self.report_bits.retain(|(_, id), _| !ids.contains(id));
        self.input_beside.retain(|id| !ids.contains(id));
    }

    /// Read these ids' Input reports beside their Feature reports
    /// (`hid.input_reports`), replacing an earlier set. An id not declared
    /// as both Input and Feature is ignored: an Input-only id is read
    /// anyway, a Feature-only one has no Input report.
    pub fn read_input_beside(&mut self, ids: &std::collections::BTreeSet<u8>) {
        self.input_beside = ids
            .iter()
            .copied()
            .filter(|&id| {
                self.report_bits.contains_key(&(ReportKind::Input, id))
                    && self.report_bits.contains_key(&(ReportKind::Feature, id))
            })
            .collect();
    }

    /// The ids whose Input report is read beside their Feature report.
    pub fn input_beside(&self) -> &std::collections::BTreeSet<u8> {
        &self.input_beside
    }
}

#[derive(Clone, Copy, Default)]
struct Raw {
    value: u32,
    size: u8,
}

impl Raw {
    fn signed(self) -> i64 {
        match self.size {
            0 => 0,
            1 => i64::from(self.value as u8 as i8),
            2 => i64::from(self.value as u16 as i16),
            _ => i64::from(self.value as i32),
        }
    }
}

#[derive(Clone, Default)]
struct Global {
    page: u16,
    lmin: Raw,
    lmax: Raw,
    pmin: Raw,
    pmax: Raw,
    exp: i8,
    unit: u32,
    size: u32,
    count: u32,
    id: u8,
}

#[derive(Default)]
struct Local {
    usages: Vec<UsageEntry>,
    min: Option<Usage>,
    /// Open delimiter sets seen so far in this item (Linux `delimiter_branch`).
    branch: u8,
}

/// Decode a Unit Exponent item: a 4-bit signed nibble, else full width.
fn unit_exponent(raw: Raw) -> i8 {
    let v = raw.value;
    if v <= 15 {
        // 4-bit signed nibble.
        return if v >= 8 {
            (v as i8).saturating_sub(16)
        } else {
            v as i8
        };
    }
    raw.signed().clamp(-128, 127) as i8
}

fn usage_of(raw: Raw, page: u16) -> Usage {
    if raw.size == 4 {
        Usage {
            page: (raw.value >> 16) as u16,
            id: raw.value as u16,
        }
    } else {
        Usage {
            page,
            id: raw.value as u16,
        }
    }
}

struct Parser {
    g: Global,
    stack: Vec<Global>,
    l: Local,
    coll: Vec<CollectionEntry>,
    out: ReportDescriptor,
}

/// Parse a report descriptor. No partial result on error.
pub fn parse(bytes: &[u8]) -> Result<ReportDescriptor, DescriptorError> {
    let mut p = Parser {
        g: Global::default(),
        stack: Vec::new(),
        l: Local::default(),
        coll: Vec::new(),
        out: ReportDescriptor::default(),
    };
    // Start of the all-zero tail, found once (a per-item scan is quadratic).
    let zero_tail = bytes
        .iter()
        .rposition(|b| *b != 0)
        .map_or(0, |i| i.saturating_add(1));
    let mut pos = 0usize;
    while let Some(&prefix) = bytes.get(pos) {
        let at = pos;
        if prefix == 0 && pos >= zero_tail {
            p.out.warnings.push(ParseWarning::TrailingZeros { at });
            break;
        }
        if prefix == 0xFE {
            let len = bytes
                .get(pos.saturating_add(1))
                .ok_or(DescriptorError::Truncated(at))?;
            let end = pos
                .checked_add(3)
                .and_then(|n| n.checked_add(usize::from(*len)))
                .ok_or(DescriptorError::Truncated(at))?;
            if end > bytes.len() {
                return Err(DescriptorError::Truncated(at));
            }
            pos = end;
            continue;
        }
        let n = match prefix & 3 {
            0 => 0usize,
            1 => 1,
            2 => 2,
            _ => 4,
        };
        let start = pos.saturating_add(1);
        let end = start.checked_add(n).ok_or(DescriptorError::Truncated(at))?;
        let data = bytes
            .get(start..end)
            .ok_or(DescriptorError::Truncated(at))?;
        let value = data
            .iter()
            .rev()
            .fold(0u32, |acc, b| acc.rotate_left(8) | u32::from(*b));
        let raw = Raw {
            value,
            size: n as u8,
        };
        p.item((prefix >> 2) & 3, prefix >> 4, raw, at)?;
        pos = end;
    }
    if !p.coll.is_empty() {
        let open = p.coll.len();
        p.out
            .warnings
            .push(ParseWarning::UnclosedCollections { open });
    }
    Ok(p.out)
}

impl Parser {
    fn item(&mut self, typ: u8, tag: u8, raw: Raw, at: usize) -> Result<(), DescriptorError> {
        match (typ, tag) {
            (0, 8) => self.data(ReportKind::Input, raw, at),
            (0, 9) => self.data(ReportKind::Output, raw, at),
            (0, 0xB) => self.data(ReportKind::Feature, raw, at),
            (0, 0xA) => {
                if self.coll.len() >= MAX_COLLECTION_DEPTH {
                    return Err(DescriptorError::CollectionTooDeep(at));
                }
                let usage = self.l.usages.first().map(|e| e.first()).or(self.l.min);
                self.coll.push(CollectionEntry {
                    usage,
                    kind: raw.value as u8,
                });
                self.l = Local::default();
                Ok(())
            }
            (0, 0xC) => {
                self.coll.pop().ok_or(DescriptorError::UnbalancedEnd(at))?;
                self.l = Local::default();
                Ok(())
            }
            (1, 0) => {
                self.g.page = raw.value as u16;
                Ok(())
            }
            (1, 1) => {
                self.g.lmin = raw;
                Ok(())
            }
            (1, 2) => {
                self.g.lmax = raw;
                Ok(())
            }
            (1, 3) => {
                self.g.pmin = raw;
                Ok(())
            }
            (1, 4) => {
                self.g.pmax = raw;
                Ok(())
            }
            (1, 5) => {
                self.g.exp = unit_exponent(raw);
                Ok(())
            }
            (1, 6) => {
                self.g.unit = raw.value;
                Ok(())
            }
            (1, 7) => {
                self.g.size = raw.value;
                Ok(())
            }
            (1, 8) => {
                self.g.id = u8::try_from(raw.value)
                    .ok()
                    .filter(|v| *v != 0)
                    .ok_or(DescriptorError::BadReportId(raw.value))?;
                Ok(())
            }
            (1, 9) => {
                self.g.count = raw.value;
                Ok(())
            }
            (1, 0xA) => {
                if self.stack.len() >= MAX_PUSH_DEPTH {
                    return Err(DescriptorError::PushTooDeep(at));
                }
                self.stack.push(self.g.clone());
                Ok(())
            }
            (1, 0xB) => {
                self.g = self.stack.pop().ok_or(DescriptorError::PopEmpty(at))?;
                Ok(())
            }
            (0, _) => {
                self.out
                    .warnings
                    .push(ParseWarning::UnknownMainTag { tag, at });
                self.l = Local::default();
                Ok(())
            }
            (1, _) => Err(DescriptorError::UnknownTag { typ, tag, at }),
            (2, 0xA) => {
                if raw.value == 1 {
                    self.l.branch = self.l.branch.saturating_add(1);
                }
                Ok(())
            }
            // Alternative branches of a delimiter set are ignored.
            (2, 0..=2) if self.l.branch > 1 => Ok(()),
            (2, 0) => self.push_usage(UsageEntry::One(usage_of(raw, self.g.page)), at),
            (2, 1) => {
                self.l.min = Some(usage_of(raw, self.g.page));
                Ok(())
            }
            (2, 2) => {
                let hi = usage_of(raw, self.g.page);
                let lo = self.l.min.take();
                match lo {
                    Some(lo) if lo.page == hi.page && lo.id <= hi.id => {
                        self.push_usage(UsageEntry::Range { lo, hi }, at)
                    }
                    // Linux adds no usages for a bad range and carries on.
                    _ => {
                        self.out.warnings.push(ParseWarning::BadUsageRange { at });
                        Ok(())
                    }
                }
            }
            // Designator, string and unknown locals: ignored.
            (2, _) => Ok(()),
            _ => {
                // Linux's hid_parser_reserved leaves the local state alone.
                self.out.warnings.push(ParseWarning::ReservedItem { at });
                Ok(())
            }
        }
    }

    fn push_usage(&mut self, e: UsageEntry, at: usize) -> Result<(), DescriptorError> {
        if self.l.usages.len() >= MAX_USAGES_PER_ITEM {
            return Err(DescriptorError::TooManyUsages(at));
        }
        self.l.usages.push(e);
        Ok(())
    }

    fn data(&mut self, kind: ReportKind, flags: Raw, at: usize) -> Result<(), DescriptorError> {
        let local = std::mem::take(&mut self.l);
        let g = self.g.clone();
        let entries = local.usages;
        let total = g.size.checked_mul(g.count).filter(|t| *t <= MAX_ITEM_BITS);
        let total = total.ok_or(DescriptorError::TooLarge(at))?;
        let bits = self.out.report_bits.entry((kind, g.id)).or_insert(0);
        let offset = *bits;
        *bits = offset
            .checked_add(total)
            .filter(|t| *t <= MAX_REPORT_BITS)
            .ok_or(DescriptorError::TooLarge(at))?;
        if entries.is_empty() {
            if total > 0 {
                self.out.padding.push(Padding {
                    kind,
                    report_id: g.id,
                    bit_offset: offset,
                    bit_len: total,
                });
            }
            return Ok(());
        }
        let count = usize::try_from(g.count).map_err(|_| DescriptorError::TooLarge(at))?;
        let used = self.out.fields.len().saturating_add(self.out.arrays.len());
        let needed = if flags.value & 0x02 != 0 { count } else { 1 };
        if used.saturating_add(needed) > MAX_FIELDS {
            return Err(DescriptorError::TooManyFields(at));
        }
        let lmin = g.lmin.signed();
        let lmax = if lmin < 0 {
            g.lmax.signed()
        } else {
            i64::from(g.lmax.value)
        };
        if flags.value & 0x02 == 0 {
            self.out.arrays.push(ArrayField {
                kind,
                report_id: g.id,
                bit_offset: offset,
                bit_size: g.size,
                count: g.count,
                usages: entries,
                logical_min: lmin,
                logical_max: lmax,
                flags: flags.value,
                collections: self.coll.clone(),
            });
            return Ok(());
        }
        let physical_defaulted = g.pmin.value == 0 && g.pmax.value == 0;
        let (pmin, pmax) = if physical_defaulted {
            (lmin, lmax)
        } else {
            let pmin = g.pmin.signed();
            let pmax = if pmin < 0 {
                g.pmax.signed()
            } else {
                i64::from(g.pmax.value)
            };
            (pmin, pmax)
        };
        let usages = expand(&entries, count);
        let mut off = offset;
        for i in 0..count {
            let Some(usage) = usages.get(i).or(usages.last()).copied() else {
                break;
            };
            self.out.fields.push(Field {
                kind,
                report_id: g.id,
                bit_offset: off,
                bit_size: g.size,
                usage,
                logical_min: lmin,
                logical_max: lmax,
                physical_min: pmin,
                physical_max: pmax,
                physical_defaulted,
                unit: g.unit,
                unit_exponent: g.exp,
                flags: flags.value,
                collections: self.coll.clone(),
            });
            off = off.saturating_add(g.size);
        }
        Ok(())
    }
}

/// Expand a usage list to at most `count` usages.
fn expand(entries: &[UsageEntry], count: usize) -> Vec<Usage> {
    let mut out = Vec::new();
    for e in entries {
        match *e {
            UsageEntry::One(u) => out.push(u),
            UsageEntry::Range { lo, hi } => {
                for id in lo.id..=hi.id {
                    if out.len() >= count {
                        break;
                    }
                    out.push(Usage { page: lo.page, id });
                }
            }
        }
        if out.len() >= count {
            break;
        }
    }
    out
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use super::*;

    #[test]
    fn truncated_item() {
        assert_eq!(parse(&[0x05]), Err(DescriptorError::Truncated(0)));
        assert_eq!(parse(&[0x06, 0x01]), Err(DescriptorError::Truncated(0)));
    }

    #[test]
    fn pop_on_empty_stack() {
        assert_eq!(parse(&[0xB4]), Err(DescriptorError::PopEmpty(0)));
    }

    #[test]
    fn unbalanced_end_collection() {
        assert_eq!(parse(&[0xC0]), Err(DescriptorError::UnbalancedEnd(0)));
    }

    #[test]
    fn nesting_over_limit() {
        let deep: Vec<u8> = (0..=MAX_COLLECTION_DEPTH)
            .flat_map(|_| [0xA1, 0x00])
            .collect();
        assert!(matches!(
            parse(&deep),
            Err(DescriptorError::CollectionTooDeep(_))
        ));
        let pushes = vec![0xA4; MAX_PUSH_DEPTH + 1];
        assert!(matches!(
            parse(&pushes),
            Err(DescriptorError::PushTooDeep(_))
        ));
    }

    #[test]
    fn huge_usage_range() {
        // Usage Min 0, Usage Max 0xFFFF, size 8, count 1, Input: legal.
        let d = [0x19, 0, 0x2A, 0xFF, 0xFF, 0x75, 8, 0x95, 1, 0x81, 0x02];
        assert_eq!(parse(&d).unwrap().fields.len(), 1);
        let d = [0x75, 0xFF, 0x96, 0xFF, 0xFF, 0x09, 1, 0x81, 0x02];
        assert!(matches!(parse(&d), Err(DescriptorError::TooLarge(_))));
    }

    #[test]
    fn long_item_skipped_or_truncated() {
        let d = [0xFE, 2, 0x10, 0xAA, 0xBB, 0x05, 0x84];
        assert!(parse(&d).unwrap().fields.is_empty());
        assert_eq!(
            parse(&[0xFE, 5, 0x10, 1]),
            Err(DescriptorError::Truncated(0))
        );
    }

    #[test]
    fn last_usage_repeats_and_padding() {
        // page 0x84, usage 1, 8 bits x 3 Input, then 5 bits of padding.
        let d = [
            0x05, 0x84, 0x09, 1, 0x75, 8, 0x95, 3, 0x81, 2, 0x75, 5, 0x95, 1, 0x81, 3,
        ];
        let r = parse(&d).unwrap();
        assert_eq!(r.fields.len(), 3);
        assert_eq!(r.fields[2].bit_offset, 16);
        assert_eq!(r.padding.len(), 1);
        assert_eq!(r.padding[0].bit_offset, 24);
        assert_eq!(r.report_len_bytes(ReportKind::Input, 0), Some(4));
    }

    #[test]
    fn unit_exponent_rule() {
        assert_eq!(unit_exponent(Raw { value: 7, size: 1 }), 7);
        assert_eq!(
            unit_exponent(Raw {
                value: 0x0E,
                size: 1
            }),
            -2
        );
        assert_eq!(
            unit_exponent(Raw {
                value: 0xFE,
                size: 1
            }),
            -2
        );
    }
}
