//! Full device readout: fetch every declared report once,
//! decode every field, keep undeclared reports raw, and map the result to
//! the driver-agnostic `RawSnapshot` and `FieldCatalogue`.
//!
//! Which kind is read per id: a Feature report when the descriptor
//! declares one for that id (also when the id is declared as Input too,
//! the Feature copy is the pollable one); an id declared only as Input is
//! read as Input. An id the profile lists in `hid.input_reports`
//! ([`ReportDescriptor::input_beside`]) also has its Input report read,
//! after the Feature reports. Output reports are never read. Paths here
//! are plain HID paths; the `raw.hid.` prefix belongs to the model layer.
//!
//! When one path occurs several times (other ids, copies), every occurrence
//! stays in [`Readout::fields`]; the snapshot keeps the first.

/// Per-array cap on one-boolean-per-usage fields: a hostile descriptor can
/// declare ranges of 65536 usages.
pub const MAX_ARRAY_USAGE_FIELDS: usize = 1024;

use std::collections::{BTreeMap, BTreeSet};

use rupsd_types::{
    BootTime, FieldCatalogue, FieldPath, RAW_IDENTITY_MANUFACTURER, RAW_IDENTITY_PRODUCT,
    RAW_IDENTITY_SERIAL, RawField, RawSnapshot, RawValue,
};
use thiserror::Error;

use crate::codec::{self, ArrayItem, CodecError};
use crate::descriptor::{ReportDescriptor, ReportKind, Usage};
use crate::patch::{self, DescriptorPatch};
use crate::replay::{ReplayTransport, TransportError};
use crate::transport::HidTransport;

/// Largest request used to fetch an undeclared report.
const UNKNOWN_FETCH_LEN: usize = 65_535;

/// Minimal sync report source for the sync [`read_all`]; the async path is
/// [`read_all_async`] over `HidTransport`.
pub trait ReportSource {
    fn get_report(&self, kind: ReportKind, id: u8, len: usize) -> Result<Vec<u8>, TransportError>;
    /// Ids the source can serve data for, whether declared or not.
    fn recorded_ids(&self, kind: ReportKind) -> Vec<u8>;
}

impl ReportSource for ReplayTransport {
    fn get_report(&self, kind: ReportKind, id: u8, len: usize) -> Result<Vec<u8>, TransportError> {
        ReplayTransport::get_report(self, kind, id, len)
    }
    fn recorded_ids(&self, kind: ReportKind) -> Vec<u8> {
        ReplayTransport::recorded_ids(self, kind)
    }
}

#[derive(Debug, Clone, PartialEq, Error)]
pub enum ReadErrorKind {
    #[error("transport: {0}")]
    Transport(TransportError),
    #[error("decode: {0}")]
    Codec(CodecError),
}

/// A report that could not be fetched or fully decoded.
#[derive(Debug, Clone, PartialEq)]
pub struct ReportError {
    pub kind: ReportKind,
    pub report_id: u8,
    pub error: ReadErrorKind,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReadField {
    pub path: String,
    pub kind: ReportKind,
    pub report_id: u8,
    pub bit_offset: u32,
    pub bit_size: u32,
    pub raw: i64,
    pub physical: f64,
    pub si: f64,
    pub out_of_range: bool,
}

/// An array field: per selectable usage path, whether an element selects it.
#[derive(Debug, Clone, PartialEq)]
pub struct ReadArray {
    pub path: String,
    pub kind: ReportKind,
    pub report_id: u8,
    pub usages: Vec<(Usage, String)>,
    pub selected: Vec<bool>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Readout {
    pub fields: Vec<ReadField>,
    pub arrays: Vec<ReadArray>,
    pub errors: Vec<ReportError>,
    /// Raw bytes (with the id byte) of reports the descriptor does not declare.
    pub unknown_reports: BTreeMap<(ReportKind, u8), Vec<u8>>,
    pub snapshot: RawSnapshot,
    pub catalogue: FieldCatalogue,
}

/// The device's own strings (manufacturer, product, serial) as raw identity
/// fields, for the variables pipeline to map to `ups.*` names.
pub fn identity_fields(
    strings: &BTreeMap<String, String>,
    at: BootTime,
) -> Vec<(FieldPath, RawField)> {
    [
        (RAW_IDENTITY_MANUFACTURER, "manufacturer"),
        (RAW_IDENTITY_PRODUCT, "product"),
        (RAW_IDENTITY_SERIAL, "serial"),
    ]
    .into_iter()
    .filter_map(|(path, role)| {
        let v = strings.get(role)?;
        Some((
            FieldPath(path.to_owned()),
            RawField {
                value: RawValue::Text(v.clone()),
                scaled: None,
                out_of_range: false,
                read_at: at,
            },
        ))
    })
    .collect()
}

/// Async [`read_all`] over any [`HidTransport`]: the same plan and decoding,
/// one request at a time (the transport paces them). `probe` lists
/// undeclared `(kind, id)` pairs to try; hits become unknown reports.
pub async fn read_all_async<T: HidTransport>(
    desc: &ReportDescriptor,
    transport: &T,
    patches: &[DescriptorPatch],
    probe: &[(ReportKind, u8)],
    at: BootTime,
) -> Readout {
    let mut desc = desc.clone();
    patch::apply(&mut desc, patches);
    let mut out = Readout::default();
    let feature = declared(&desc, ReportKind::Feature);
    let input = declared(&desc, ReportKind::Input);
    for (kind, id) in walk_plan(&desc) {
        let len = request_len(&desc, kind, id);
        let fetched = transport.get_report(kind, id, len).await;
        ingest(&desc, kind, id, fetched, at, &mut out);
    }
    for &(kind, id) in probe {
        let known = if kind == ReportKind::Feature {
            &feature
        } else {
            &input
        };
        if !known.contains(&id)
            && let Ok(raw) = transport.get_report(kind, id, UNKNOWN_FETCH_LEN).await
        {
            out.unknown_reports.insert((kind, id), raw);
        }
    }
    out
}

/// Fetch and decode one report only (the claim path and `read_status`).
pub async fn read_report_async<T: HidTransport>(
    desc: &ReportDescriptor,
    transport: &T,
    kind: ReportKind,
    id: u8,
    at: BootTime,
) -> Readout {
    let mut out = Readout::default();
    let len = request_len(desc, kind, id);
    ingest(
        desc,
        kind,
        id,
        transport.get_report(kind, id, len).await,
        at,
        &mut out,
    );
    out
}

/// Every report a full walk reads: the Feature reports, then the Input
/// reports no Feature report covers (Input-only ids) and those the
/// profile asks for beside their Feature report (`hid.input_reports`).
pub fn walk_plan(desc: &ReportDescriptor) -> Vec<(ReportKind, u8)> {
    let feature = declared(desc, ReportKind::Feature);
    let input = declared(desc, ReportKind::Input);
    let beside = desc.input_beside();
    feature
        .iter()
        .map(|&id| (ReportKind::Feature, id))
        .chain(
            input
                .iter()
                .filter(|&&id| !feature.contains(&id) || beside.contains(&id))
                .map(|&id| (ReportKind::Input, id)),
        )
        .collect()
}

fn declared(desc: &ReportDescriptor, kind: ReportKind) -> BTreeSet<u8> {
    desc.report_ids(kind).collect()
}

/// Read every declared report once from `src` and decode it.
pub fn read_all<S: ReportSource>(
    desc: &ReportDescriptor,
    src: &S,
    patches: &[DescriptorPatch],
    at: BootTime,
) -> Readout {
    let mut desc = desc.clone();
    patch::apply(&mut desc, patches);
    let mut out = Readout::default();
    let feature = declared(&desc, ReportKind::Feature);
    let input = declared(&desc, ReportKind::Input);

    for (kind, id) in walk_plan(&desc) {
        read_one(&desc, src, kind, id, at, &mut out);
    }

    for kind in [ReportKind::Feature, ReportKind::Input] {
        let known = if kind == ReportKind::Feature {
            &feature
        } else {
            &input
        };
        for id in src.recorded_ids(kind) {
            if !known.contains(&id)
                && let Ok(raw) = src.get_report(kind, id, UNKNOWN_FETCH_LEN)
            {
                out.unknown_reports.insert((kind, id), raw);
            }
        }
    }
    out
}

fn read_one<S: ReportSource>(
    desc: &ReportDescriptor,
    src: &S,
    kind: ReportKind,
    id: u8,
    at: BootTime,
    out: &mut Readout,
) {
    let len = request_len(desc, kind, id);
    ingest(desc, kind, id, src.get_report(kind, id, len), at, out);
}

pub(crate) fn request_len(desc: &ReportDescriptor, kind: ReportKind, id: u8) -> usize {
    let body = desc.report_len_bytes(kind, id).unwrap_or(0);
    usize::try_from(body)
        .unwrap_or(usize::MAX)
        .saturating_add(usize::from(id != 0))
}

/// Decode one fetched report (or record its transport error).
fn ingest(
    desc: &ReportDescriptor,
    kind: ReportKind,
    id: u8,
    fetched: Result<Vec<u8>, TransportError>,
    at: BootTime,
    out: &mut Readout,
) {
    let report = match fetched {
        Ok(r) => r,
        Err(e) => {
            out.errors.push(ReportError {
                kind,
                report_id: id,
                error: ReadErrorKind::Transport(e),
            });
            return;
        }
    };
    let mut first_err = None;
    for f in desc
        .fields
        .iter()
        .filter(|f| f.kind == kind && f.report_id == id)
    {
        match codec::decode(f, &report) {
            Ok(d) => {
                let path = f.path().as_str().to_owned();
                let fp = FieldPath(path.clone());
                out.catalogue.fields.push(fp.clone());
                out.snapshot.fields.entry(fp).or_insert(RawField {
                    value: RawValue::Int(d.raw),
                    scaled: Some(d.si),
                    out_of_range: d.out_of_range,
                    read_at: at,
                });
                out.fields.push(ReadField {
                    path,
                    kind,
                    report_id: id,
                    bit_offset: f.bit_offset,
                    bit_size: f.bit_size,
                    raw: d.raw,
                    physical: d.physical,
                    si: d.si,
                    out_of_range: d.out_of_range,
                });
            }
            Err(e) => first_err = first_err.or(Some(e)),
        }
    }
    for a in desc
        .arrays
        .iter()
        .filter(|a| a.kind == kind && a.report_id == id)
    {
        match codec::decode_array(a, &report) {
            Ok(items) => {
                let chosen: BTreeSet<Usage> = items
                    .iter()
                    .filter_map(|i| {
                        if let ArrayItem::Usage(u) = i {
                            Some(*u)
                        } else {
                            None
                        }
                    })
                    .collect();
                let usages: Vec<(Usage, String)> = a
                    .usage_paths()
                    .take(MAX_ARRAY_USAGE_FIELDS)
                    .map(|(u, p)| (u, p.as_str().to_owned()))
                    .collect();
                let selected: Vec<bool> = usages.iter().map(|(u, _)| chosen.contains(u)).collect();
                for ((_, p), sel) in usages.iter().zip(&selected) {
                    let fp = FieldPath(p.clone());
                    out.catalogue.fields.push(fp.clone());
                    out.snapshot.fields.entry(fp).or_insert(RawField {
                        value: RawValue::Bool(*sel),
                        scaled: None,
                        out_of_range: false,
                        read_at: at,
                    });
                }
                out.arrays.push(ReadArray {
                    path: a.path().as_str().to_owned(),
                    kind,
                    report_id: id,
                    usages,
                    selected,
                });
            }
            Err(e) => first_err = first_err.or(Some(e)),
        }
    }
    if let Some(e) = first_err {
        out.errors.push(ReportError {
            kind,
            report_id: id,
            error: ReadErrorKind::Codec(e),
        });
    }
}
