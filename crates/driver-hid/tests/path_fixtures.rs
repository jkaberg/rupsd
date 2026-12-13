//! Acceptance tests for HID path naming.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::collections::BTreeSet;

use proptest::prelude::*;
use rupsd_driver_hid::descriptor::{
    ArrayField, ReportDescriptor, ReportKind, Usage, UsageEntry, parse,
};
use rupsd_driver_hid::fixture::HidFixture;
use rupsd_driver_hid::path::PathIndex;

fn fixture(rel: &str) -> String {
    let path = format!("{}/../../fixtures/{rel}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(path).unwrap()
}

fn hex(s: &str) -> Vec<u8> {
    s.split_whitespace()
        .map(|b| u8::from_str_radix(b, 16).unwrap())
        .collect()
}

fn ppc() -> ReportDescriptor {
    parse(&hex(&fixture(
        "powerwalker/06da-ffff-vi-1200-shl/report-descriptor.hex",
    )))
    .unwrap()
}

fn apc() -> ReportDescriptor {
    let f = HidFixture::parse(&fixture("apc/051d-0002-xs1500m/replay.dump")).unwrap();
    parse(&f.descriptor).unwrap()
}

/// (path, id, off, size) per NUT tree line, vendor form mapped to ours.
fn nut_lines() -> Vec<(String, u8, u32, u32)> {
    fixture("powerwalker/06da-ffff-vi-1200-shl/nut-hid-tree.txt")
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let (path, rest) = l.split_once(char::is_whitespace).unwrap();
            let num = |key: &str| {
                let at = rest.find(key).unwrap() + key.len();
                rest[at..].split_whitespace().next().unwrap().to_owned()
            };
            let id = u8::from_str_radix(num("id=0x").as_str(), 16).unwrap();
            let off = num("off=").parse().unwrap();
            let size = num("size=").parse().unwrap();
            (map_vendor(path), id, off, size)
        })
        .collect()
}

/// `ffff0041` segment -> `ffff:0041`.
fn map_vendor(path: &str) -> String {
    path.split('.')
        .map(|s| {
            if s.len() == 8 && s.bytes().all(|b| b.is_ascii_hexdigit()) && s.starts_with("ffff") {
                format!("{}:{}", &s[..4], &s[4..])
            } else {
                s.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

#[test]
fn ppc_feature_paths_match_nut() {
    let d = ppc();
    let nut = nut_lines();
    assert_eq!(nut.len(), 34);
    let feats: Vec<_> = d
        .fields
        .iter()
        .filter(|f| f.kind == ReportKind::Feature)
        .collect();
    assert_eq!(feats.len(), 34);
    for (path, id, off, size) in &nut {
        let hits: Vec<_> = feats.iter().filter(|f| f.path().as_str() == path).collect();
        assert_eq!(hits.len(), 1, "{path}");
        let f = hits[0];
        assert_eq!(
            (f.report_id, f.bit_offset, f.bit_size),
            (*id, *off, *size),
            "{path}"
        );
    }
    let ours: BTreeSet<String> = feats.iter().map(|f| f.path().to_string()).collect();
    let theirs: BTreeSet<String> = nut.into_iter().map(|t| t.0).collect();
    assert_eq!(ours, theirs);
}

#[test]
fn ppc_vendor_collection_indexes() {
    let d = ppc();
    let idx = PathIndex::new(&d);
    assert!(!idx.fields("UPS.Flow.[4].ConfigVoltage").is_empty());
    assert!(
        !idx.fields("UPS.PowerConverter.Input.[1].Voltage")
            .is_empty()
    );
}

#[test]
fn ppc_index_lookup_returns_all_copies() {
    let d = ppc();
    let idx = PathIndex::new(&d);
    let total: usize = idx
        .field_paths()
        .map(|p| idx.fields(p.as_str()).len())
        .sum();
    assert_eq!(total, d.fields.len());
    assert!(idx.fields("No.Such.Path").is_empty());
    // Input and Feature copies share a path.
    let multi = idx.field_paths().any(|p| idx.fields(p.as_str()).len() > 1);
    assert!(multi);
}

#[test]
fn apc_every_field_has_sane_path() {
    let d = apc();
    assert!(!d.fields.is_empty());
    for f in &d.fields {
        let p = f.path();
        assert!(!p.as_str().is_empty());
        assert!(!p.as_str().split('.').any(str::is_empty), "{p}");
    }
    for a in &d.arrays {
        assert!(!a.path().as_str().split('.').any(str::is_empty));
        for (_, p) in a.usage_paths() {
            assert!(!p.as_str().split('.').any(str::is_empty));
        }
    }
    let idx = PathIndex::new(&d);
    for name in [
        "UPS.PowerSummary.RemainingCapacity",
        "UPS.PowerSummary.iProduct",
        "UPS.PowerSummary.iSerialNumber",
        "UPS.PowerSummary.iDeviceChemistry",
        "UPS.Battery.ManufacturerDate",
    ] {
        assert!(!idx.fields(name).is_empty(), "{name}");
    }
}

#[test]
fn apc_collection_without_usage_is_zero_segment() {
    let d = apc();
    let idx = PathIndex::new(&d);
    let hits = idx.fields("UPS.0000:0000.ff00:0055");
    assert!(!hits.is_empty());
    assert!(hits.iter().any(|f| f.report_id == 0x80));
}

#[test]
fn one_path_can_hold_both_voltage_out_of_range_usages() {
    // UPS > PowerSummary > { 0x84:0x63, 0x85:0xd8 }, both Feature.
    let bytes = hex("05 84 09 04 A1 01 09 24 A1 02 \
         09 63 15 00 25 01 75 01 95 01 B1 02 \
         05 85 09 D8 B1 02 C0 C0");
    let d = parse(&bytes).unwrap();
    let idx = PathIndex::new(&d);
    let hits = idx.fields("UPS.PowerSummary.VoltageOutOfRange");
    let usages: Vec<(u16, u16)> = hits.iter().map(|f| (f.usage.page, f.usage.id)).collect();
    assert_eq!(usages, [(0x84, 0x63), (0x85, 0xd8)]);
}

#[test]
fn usage_paths_is_lazy() {
    let a = ArrayField {
        kind: ReportKind::Input,
        report_id: 1,
        bit_offset: 0,
        bit_size: 16,
        count: 1,
        usages: vec![UsageEntry::Range {
            lo: Usage { page: 0x84, id: 0 },
            hi: Usage {
                page: 0x84,
                id: 0xffff,
            },
        }],
        logical_min: 0,
        logical_max: 0xffff,
        flags: 0,
        collections: vec![],
    };
    let t = std::time::Instant::now();
    assert_eq!(a.usage_paths().take(3).count(), 3);
    assert!(t.elapsed() < std::time::Duration::from_millis(500));
}

fn walk_paths(d: &ReportDescriptor) {
    for f in &d.fields {
        let _ = f.path();
    }
    for a in &d.arrays {
        let _ = a.path();
        for _ in a.usage_paths().take(64) {}
    }
}

proptest! {
    #[test]
    fn random_bytes_paths_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
        if let Ok(d) = parse(&bytes) {
            walk_paths(&d);
        }
    }

    #[test]
    fn mutated_ppc_paths_never_panic(
        edits in proptest::collection::vec((any::<usize>(), any::<u8>()), 1..8),
    ) {
        let mut b = hex(&fixture("powerwalker/06da-ffff-vi-1200-shl/report-descriptor.hex"));
        for (i, v) in edits {
            let n = b.len();
            b[i % n] = v;
        }
        if let Ok(d) = parse(&b) {
            walk_paths(&d);
        }
    }
}
