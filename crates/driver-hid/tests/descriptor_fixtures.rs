//! Acceptance tests for the report descriptor parser.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::collections::BTreeSet;

use proptest::prelude::*;
use rupsd_driver_hid::descriptor::{
    DescriptorError, ParseWarning, ReportKind, Usage, UsageEntry, parse,
};
use rupsd_driver_hid::fixture::HidFixture;

fn fixture(rel: &str) -> String {
    let path = format!("{}/../../fixtures/{rel}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(path).unwrap()
}

fn hex(s: &str) -> Vec<u8> {
    s.split_whitespace()
        .map(|b| u8::from_str_radix(b, 16).unwrap())
        .collect()
}

fn ppc_bytes() -> Vec<u8> {
    hex(&fixture(
        "powerwalker/06da-ffff-vi-1200-shl/report-descriptor.hex",
    ))
}

fn ids(d: &rupsd_driver_hid::descriptor::ReportDescriptor, k: ReportKind) -> BTreeSet<u8> {
    d.report_ids(k).collect()
}

#[test]
fn ppc_field_counts() {
    let d = parse(&ppc_bytes()).unwrap();
    assert_eq!(d.fields.len(), 45);
    let feat = d.fields.iter().filter(|f| f.kind == ReportKind::Feature);
    let inp = d.fields.iter().filter(|f| f.kind == ReportKind::Input);
    assert_eq!(feat.count(), 34);
    assert_eq!(inp.count(), 11);
    assert_eq!(d.fields.iter().filter(|f| f.is_constant()).count(), 39);
    let f82 = d.fields.iter().filter(|f| f.flags == 0x82).count();
    assert_eq!(f82, 6);
    assert!(
        d.fields
            .iter()
            .all(|f| matches!(f.flags, 0x03 | 0x83 | 0x82))
    );
}

#[test]
fn ppc_report_ids() {
    let d = parse(&ppc_bytes()).unwrap();
    let feat: BTreeSet<u8> = [
        1, 6, 7, 9, 10, 11, 16, 19, 36, 45, 49, 54, 66, 74, 114, 116, 226,
    ]
    .into_iter()
    .collect();
    assert_eq!(ids(&d, ReportKind::Feature), feat);
    assert_eq!(ids(&d, ReportKind::Input), BTreeSet::from([1, 6, 45]));
    assert!(ids(&d, ReportKind::Output).is_empty());
    assert_eq!(d.report_len_bytes(ReportKind::Feature, 0x42), Some(4));
}

#[test]
fn ppc_offsets_match_nut() {
    let d = parse(&ppc_bytes()).unwrap();
    let find = |id: u8, off: u32, size: u32| {
        d.fields.iter().any(|f| {
            f.kind == ReportKind::Feature
                && f.report_id == id
                && f.bit_offset == off
                && f.bit_size == size
        })
    };
    assert!(find(0x42, 0, 16));
    assert!(find(0x42, 16, 16));
    assert!(find(0x10, 32, 8));
    assert!(find(0x01, 48, 8));
}

#[test]
fn ppc_fields_keep_collection_stack() {
    let d = parse(&ppc_bytes()).unwrap();
    let f = d
        .fields
        .iter()
        .find(|f| f.kind == ReportKind::Feature && f.report_id == 0x74)
        .unwrap();
    // UPS.Flow.[4]: Application(UPS), Logical/vendor collection 0x84.
    assert!(f.collections.iter().any(|c| c.kind == 0x84));
    assert_eq!(f.collections.first().map(|c| c.kind), Some(0x01));
}

#[test]
fn apc_parses_and_declares_feature_ids() {
    let f = HidFixture::parse(&fixture("apc/051d-0002-bx2200mi/replay.dump")).unwrap();
    assert_eq!(f.descriptor.len(), 745);
    let d = parse(&f.descriptor).unwrap();
    let declared = ids(&d, ReportKind::Feature);
    assert!(!f.feature.is_empty());
    for id in f.feature.keys() {
        assert!(declared.contains(id), "id {id:#x}");
    }
}

fn u(page: u16, id: u16) -> Usage {
    Usage { page, id }
}

fn with(prefix: &[u8], tail: &[u8]) -> Vec<u8> {
    let mut v = prefix.to_vec();
    v.extend_from_slice(tail);
    v
}

fn var_ids(bytes: &[u8]) -> Vec<u16> {
    parse(bytes)
        .unwrap()
        .fields
        .iter()
        .map(|f| f.usage.id)
        .collect()
}

#[test]
fn trailing_zero_padding_is_a_warning() {
    let d = parse(&with(&ppc_bytes(), &[0, 0, 0, 0])).unwrap();
    assert_eq!(d.fields.len(), 45);
    let n = d
        .warnings
        .iter()
        .filter(|w| matches!(w, ParseWarning::TrailingZeros { .. }))
        .count();
    assert_eq!(n, 1);
    assert_eq!(d.warnings.len(), 1);
}

#[test]
fn reserved_item_type_is_a_warning() {
    let d = parse(&with(&ppc_bytes(), &[0x0c])).unwrap();
    assert_eq!(d.fields.len(), 45);
    assert!(
        d.warnings
            .iter()
            .any(|w| matches!(w, ParseWarning::ReservedItem { .. }))
    );
    let d = parse(&[0x05, 0x01, 0x0c, 0x09, 1, 0x75, 8, 0x95, 1, 0x81, 2]).unwrap();
    assert_eq!(d.fields.len(), 1);
    assert_eq!(d.warnings.len(), 1);
}

#[test]
fn unknown_main_tag_is_a_warning() {
    let d = parse(&[0x05, 0x01, 0x10, 0x09, 1, 0x75, 8, 0x95, 1, 0x81, 2]).unwrap();
    assert_eq!(d.fields.len(), 1);
    assert!(matches!(
        d.warnings.as_slice(),
        [ParseWarning::UnknownMainTag { tag: 1, at: 2 }]
    ));
}

#[test]
fn unknown_global_tag_is_an_error() {
    assert!(matches!(
        parse(&[0xF4]),
        Err(DescriptorError::UnknownTag { .. })
    ));
}

#[test]
fn missing_end_collection_is_a_warning() {
    let mut b = ppc_bytes();
    assert_eq!(b.pop(), Some(0xc0));
    let d = parse(&b).unwrap();
    assert_eq!(d.fields.len(), 45);
    assert!(
        d.warnings
            .iter()
            .any(|w| matches!(w, ParseWarning::UnclosedCollections { .. }))
    );
}

#[test]
fn array_item_with_usage_range() {
    // Page 1, Usage Min 1, Usage Max 3, size 8, count 1, logical 0..2, Array.
    let d = parse(&[
        0x05, 1, 0x19, 1, 0x29, 3, 0x75, 8, 0x95, 1, 0x15, 0, 0x25, 2, 0x81, 0,
    ])
    .unwrap();
    assert!(d.fields.is_empty());
    let [a] = d.arrays.as_slice() else {
        panic!("one array")
    };
    assert_eq!(
        a.usages,
        [UsageEntry::Range {
            lo: u(1, 1),
            hi: u(1, 3)
        }]
    );
    assert_eq!((a.bit_offset, a.bit_size, a.count), (0, 8, 1));
    assert_eq!((a.logical_min, a.logical_max, a.flags), (0, 2, 0));
    assert_eq!(a.usage_for_value(0), Some(u(1, 1)));
    assert_eq!(a.usage_for_value(2), Some(u(1, 3)));
    assert_eq!(a.usage_for_value(3), None);
    assert_eq!(a.usage_for_value(-1), None);
}

#[test]
fn array_item_with_explicit_usages_keeps_order() {
    let d = parse(&[
        0x05, 1, 0x09, 4, 0x09, 2, 0x09, 7, 0x75, 8, 0x95, 1, 0x15, 0, 0x25, 2, 0x81, 0,
    ])
    .unwrap();
    assert!(d.fields.is_empty());
    let [a] = d.arrays.as_slice() else {
        panic!("one array")
    };
    assert_eq!(
        a.usages,
        [
            UsageEntry::One(u(1, 4)),
            UsageEntry::One(u(1, 2)),
            UsageEntry::One(u(1, 7))
        ]
    );
    assert_eq!(a.usage_for_value(0), Some(u(1, 4)));
    assert_eq!(a.usage_for_value(2), Some(u(1, 7)));
}

#[test]
fn huge_range_on_array_is_stored_as_range() {
    let d = parse(&[
        0x05, 1, 0x19, 0, 0x2A, 0xFF, 0xFF, 0x75, 8, 0x95, 1, 0x81, 0,
    ])
    .unwrap();
    assert_eq!(d.arrays.len(), 1);
    assert_eq!(d.arrays[0].usages.len(), 1);
}

#[test]
fn huge_range_on_variable_is_cut_to_count() {
    let d = [
        0x05, 1, 0x19, 0, 0x2A, 0xFF, 0xFF, 0x75, 8, 0x95, 2, 0x81, 2,
    ];
    assert_eq!(var_ids(&d), [0, 1]);
}

#[test]
fn usage_ranges_resolve_in_order() {
    let d = [
        0x05, 1, 0x19, 1, 0x29, 2, 0x09, 9, 0x75, 8, 0x95, 3, 0x81, 2,
    ];
    assert_eq!(var_ids(&d), [1, 2, 9]);
    let d = [
        0x05, 1, 0x19, 1, 0x29, 2, 0x19, 5, 0x29, 6, 0x75, 8, 0x95, 4, 0x81, 2,
    ];
    assert_eq!(var_ids(&d), [1, 2, 5, 6]);
}

#[test]
fn bad_usage_range_is_a_warning() {
    // Max below Min, Max without Min, Min and Max on different pages: the
    // range adds no usages (Linux behaviour), the element becomes padding.
    let bad: [&[u8]; 3] = [
        &[0x05, 1, 0x19, 5, 0x29, 2, 0x75, 8, 0x95, 1, 0x81, 2],
        &[0x05, 1, 0x29, 2, 0x75, 8, 0x95, 1, 0x81, 2],
        &[
            0x05, 1, 0x19, 1, 0x05, 2, 0x29, 2, 0x75, 8, 0x95, 1, 0x81, 2,
        ],
    ];
    for d in bad {
        let r = parse(d).unwrap();
        assert!(r.fields.is_empty(), "{d:02x?}");
        assert!(
            r.warnings
                .iter()
                .any(|w| matches!(w, ParseWarning::BadUsageRange { .. })),
            "{d:02x?}"
        );
    }
}

#[test]
fn reserved_item_keeps_pending_usages() {
    let d = parse(&[0x05, 0x01, 0x09, 0x30, 0x0c, 0x75, 8, 0x95, 1, 0xb1, 0x02]).unwrap();
    assert_eq!(d.fields.len(), 1);
    assert_eq!(d.fields[0].usage.id, 0x30);
}

#[test]
fn zeros_before_a_real_byte_are_not_a_trailing_tail() {
    let mut d = vec![0u8; 65536];
    d.push(0xc0);
    let start = std::time::Instant::now();
    let r = parse(&d);
    assert!(start.elapsed() < std::time::Duration::from_secs(2));
    // Mid-descriptor zeros are unknown main tags, not the tail; the final
    // End Collection without a collection is the real error.
    assert!(r.is_err());
}

#[test]
fn extended_usage_and_range_carry_their_page() {
    // Global page 1, extended Usage 0x0084_0001.
    let d = parse(&[0x05, 1, 0x0B, 1, 0, 0x84, 0, 0x75, 8, 0x95, 1, 0x81, 2]).unwrap();
    assert_eq!(d.fields[0].usage, u(0x84, 1));
    let d = parse(&[
        0x05, 1, 0x1B, 1, 0, 0x84, 0, 0x2B, 3, 0, 0x84, 0, 0x75, 8, 0x95, 3, 0x81, 2,
    ])
    .unwrap();
    let got: Vec<Usage> = d.fields.iter().map(|f| f.usage).collect();
    assert_eq!(got, [u(0x84, 1), u(0x84, 2), u(0x84, 3)]);
}

#[test]
fn delimiter_keeps_first_branch_only() {
    let d = [
        0x05, 1, 0xA9, 1, 0x09, 1, 0xA9, 0, 0xA9, 1, 0x09, 2, 0xA9, 0, 0x75, 8, 0x95, 2, 0x81, 2,
    ];
    assert_eq!(var_ids(&d), [1, 1]);
}

#[test]
fn push_pop_restores_report_id() {
    let d = parse(&[
        0x05, 1, 0x85, 5, 0x75, 8, 0x95, 1, 0xA4, 0x85, 6, 0xB4, 0x09, 1, 0x81, 2,
    ])
    .unwrap();
    assert_eq!(d.fields[0].report_id, 5);
    assert_eq!(d.fields[0].bit_size, 8);
}

#[test]
fn logical_limits_signedness() {
    let d = parse(&[
        0x05, 1, 0x15, 0x81, 0x25, 0x7f, 0x75, 8, 0x95, 1, 0x09, 1, 0x81, 2,
    ])
    .unwrap();
    assert_eq!(
        (d.fields[0].logical_min, d.fields[0].logical_max),
        (-127, 127)
    );
    let d = parse(&[
        0x05, 1, 0x15, 0x00, 0x25, 0xff, 0x75, 8, 0x95, 1, 0x09, 1, 0x81, 2,
    ])
    .unwrap();
    assert_eq!((d.fields[0].logical_min, d.fields[0].logical_max), (0, 255));
}

#[test]
fn report_id_zero_is_rejected() {
    assert_eq!(parse(&[0x85, 0]), Err(DescriptorError::BadReportId(0)));
}

#[test]
fn interleaved_report_ids_keep_separate_offsets() {
    let d = parse(&[
        0x05, 1, 0x75, 8, 0x95, 1, 0x85, 1, 0x09, 1, 0x81, 2, 0x85, 2, 0x09, 2, 0x81, 2, 0x85, 1,
        0x09, 3, 0x81, 2,
    ])
    .unwrap();
    let off = |id: u16| {
        d.fields
            .iter()
            .find(|f| f.usage.id == id)
            .unwrap()
            .bit_offset
    };
    assert_eq!((off(1), off(2), off(3)), (0, 0, 8));
    assert_eq!(d.report_len_bytes(ReportKind::Input, 1), Some(2));
}

proptest! {
    #[test]
    fn random_bytes_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
        let _ = parse(&bytes);
    }

    #[test]
    fn mutated_ppc_never_panics(
        edits in proptest::collection::vec((any::<usize>(), any::<u8>()), 1..8),
        cut in any::<usize>(),
    ) {
        let mut b = ppc_bytes();
        for (i, v) in edits {
            let n = b.len();
            b[i % n] = v;
        }
        let n = b.len();
        b.truncate(cut % (n + 1));
        let _ = parse(&b);
    }
}
