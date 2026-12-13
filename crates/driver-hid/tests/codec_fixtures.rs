//! Acceptance tests for the report codec.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use proptest::prelude::*;
use rupsd_driver_hid::codec::{
    ArrayItem, CodecError, UnitInfo, decode, decode_array, encode_physical, extract_raw, insert_raw,
};
use rupsd_driver_hid::descriptor::{ArrayField, Field, ReportKind, Usage, UsageEntry, parse};

fn fixture(rel: &str) -> String {
    let path = format!("{}/../../fixtures/{rel}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(path).unwrap()
}

fn hex(s: &str) -> Vec<u8> {
    s.split_whitespace()
        .map(|b| u8::from_str_radix(b, 16).unwrap())
        .collect()
}

fn ppc_fields() -> Vec<Field> {
    let d = parse(&hex(&fixture(
        "powerwalker/06da-ffff-vi-1200-shl/report-descriptor.hex",
    )))
    .unwrap();
    d.fields
        .into_iter()
        .filter(|f| f.kind == ReportKind::Feature)
        .collect()
}

fn field(offset: u32, size: u32, lmin: i64, lmax: i64) -> Field {
    Field {
        kind: ReportKind::Feature,
        report_id: 0,
        bit_offset: offset,
        bit_size: size,
        usage: Usage { page: 0x84, id: 1 },
        logical_min: lmin,
        logical_max: lmax,
        physical_min: 0,
        physical_max: 0,
        physical_defaulted: false,
        unit: 0,
        unit_exponent: 0,
        flags: 0,
        collections: Vec::new(),
    }
}

#[test]
fn golden_ppc_matches_nut() {
    let fields = ppc_fields();
    let log = fixture("powerwalker/06da-ffff-vi-1200-shl/nut-debug3-excerpt.log");
    let mut reports: std::collections::HashMap<u8, Vec<u8>> = std::collections::HashMap::new();
    let mut checked = 0;
    for line in log.lines() {
        if let Some((_, bytes)) = line.split_once("Report[get]:") {
            let r = hex(bytes.split_once("=>").unwrap().1);
            if let Some(&id) = r.first() {
                reports.insert(id, r);
            }
        } else if line.contains("Type: Feature") && line.contains("Path: ") {
            let rest = line.split_once("Path: ").unwrap().1;
            let path = rest.split_once(',').unwrap().0;
            let num = |key: &str| -> &str {
                let s = rest.split_once(key).unwrap().1;
                s.split(',').next().unwrap().trim()
            };
            let id = u8::from_str_radix(num("ReportID: 0x"), 16).unwrap();
            let report = reports
                .get(&id)
                .unwrap_or_else(|| panic!("no report {id:#04x} before {path}"));
            let off: u32 = num("Offset: ").parse().unwrap();
            let want: f64 = rest
                .rsplit_once("Value: ")
                .unwrap()
                .1
                .trim()
                .parse()
                .unwrap();
            let f = fields
                .iter()
                .find(|f| f.report_id == id && f.bit_offset == off)
                .unwrap_or_else(|| panic!("no field for {path}"));
            assert_eq!(f.path().as_str().replace("ffff:", "ffff"), path);
            let got = decode(f, report).unwrap().si;
            let tol = 1e-9 * want.abs().max(1.0);
            assert!((got - want).abs() <= tol, "{path}: got {got}, want {want}");
            checked += 1;
        }
    }
    assert!(checked >= 80, "only {checked} values compared");
}

#[test]
fn signed_fields_sign_extend() {
    let f = field(0, 8, -128, 127);
    assert_eq!(extract_raw(&f, &[0xff]).unwrap(), -1);
    assert_eq!(extract_raw(&f, &[0x80]).unwrap(), -128);
    let u = field(0, 8, 0, 255);
    assert_eq!(extract_raw(&u, &[0xff]).unwrap(), 255);
    let w = field(0, 32, -1, 100);
    assert_eq!(extract_raw(&w, &[0xff; 4]).unwrap(), -1);
}

#[test]
fn odd_offsets_span_bytes() {
    // bits 3..13 of 0b1010_1101 0b0001_0111 little endian
    let f = field(3, 10, 0, 1023);
    let v = extract_raw(&f, &[0b1010_1101, 0b0001_0111]).unwrap();
    assert_eq!(v, i64::from(0b1_0111_1010_1101_u32 >> 3 & 0x3ff));
    let f = field(7, 2, 0, 3);
    assert_eq!(extract_raw(&f, &[0x80, 0x01]).unwrap(), 3);
}

#[test]
fn report_id_prefix() {
    let mut f = field(0, 8, 0, 255);
    f.report_id = 0x31;
    assert_eq!(extract_raw(&f, &[0x31, 0x07]).unwrap(), 7);
    assert_eq!(
        extract_raw(&f, &[0x32, 0x07]),
        Err(CodecError::ReportIdMismatch {
            want: 0x31,
            got: 0x32
        })
    );
    assert!(matches!(
        extract_raw(&f, &[0x31]),
        Err(CodecError::ShortReport { need: 2, have: 1 })
    ));
    assert!(extract_raw(&f, &[]).is_err());
}

#[test]
fn short_and_bad_width() {
    let f = field(8, 16, 0, 65535);
    assert!(matches!(
        extract_raw(&f, &[1, 2]),
        Err(CodecError::ShortReport { .. })
    ));
    assert_eq!(
        extract_raw(&field(0, 33, 0, 1), &[0; 8]),
        Err(CodecError::BadWidth(33))
    );
    assert_eq!(
        extract_raw(&field(0, 0, 0, 1), &[0; 8]),
        Err(CodecError::BadWidth(0))
    );
    assert!(extract_raw(&field(u32::MAX, 8, 0, 1), &[0; 8]).is_err());
}

#[test]
fn out_of_range_is_flagged_not_clamped() {
    let f = field(0, 8, 0, 100);
    let d = decode(&f, &[200]).unwrap();
    assert!(d.out_of_range);
    assert_eq!(d.raw, 200);
    assert!(!decode(&f, &[100]).unwrap().out_of_range);
}

#[test]
fn physical_range_maps_linearly() {
    let mut f = field(0, 8, 0, 100);
    f.physical_min = 0;
    f.physical_max = 1000;
    let d = decode(&f, &[50]).unwrap();
    assert!((d.physical - 500.0).abs() < 1e-9);
    f.physical_min = -50;
    f.physical_max = 50;
    assert!((decode(&f, &[25]).unwrap().physical - -25.0).abs() < 1e-9);
}

#[test]
fn exponent_and_si_scaling() {
    let mut f = field(0, 16, 0, 65535);
    f.unit_exponent = -1;
    f.unit = 0xf001; // Hz, SI linear
    let d = decode(&f, &[0xf0, 0x01]).unwrap();
    assert!(d.si_linear);
    assert!((d.si - 49.6).abs() < 1e-9);
    f.unit = 0x00f0_d121; // volts
    f.unit_exponent = 7;
    assert!((decode(&f, &[230, 0]).unwrap().si - 230.0).abs() < 1e-9);
    // Other unit system: exponent only.
    f.unit = 0x13;
    f.unit_exponent = 2;
    let d = decode(&f, &[3, 0]).unwrap();
    assert!(!d.si_linear);
    assert!((d.si - 300.0).abs() < 1e-9);
}

#[test]
fn insert_round_trip_and_neighbours() {
    let f = field(3, 10, 0, 1023);
    let mut buf = [0xff, 0xff, 0xff];
    insert_raw(&f, &mut buf, 0x155).unwrap();
    assert_eq!(extract_raw(&f, &buf).unwrap(), 0x155);
    // bits outside 3..13 untouched
    assert_eq!(buf[0] & 0b111, 0b111);
    assert_eq!(buf[1] >> 5, 0b111);
    assert_eq!(buf[2], 0xff);
    insert_raw(&f, &mut buf, 0).unwrap();
    assert_eq!(buf[0], 0b111);
    assert_eq!(buf[1], 0b1110_0000);

    let s = field(0, 8, -100, 100);
    let mut b = [0u8];
    insert_raw(&s, &mut b, -5).unwrap();
    assert_eq!(b, [0xfb]);
    assert_eq!(extract_raw(&s, &b).unwrap(), -5);

    let mut p = field(0, 8, 0, 255);
    p.report_id = 9;
    let mut b = [9u8, 0];
    insert_raw(&p, &mut b, 42).unwrap();
    assert_eq!(b, [9, 42]);
}

#[test]
fn insert_errors() {
    let f = field(0, 8, 0, 100);
    let mut b = [0u8; 2];
    assert!(matches!(
        insert_raw(&f, &mut b, 101),
        Err(CodecError::OutOfRange { .. })
    ));
    assert!(matches!(
        insert_raw(&f, &mut b, -1),
        Err(CodecError::OutOfRange { .. })
    ));
    let wide = field(0, 4, 0, 100);
    assert_eq!(
        insert_raw(&wide, &mut b, 20),
        Err(CodecError::DoesNotFit(20))
    );
    assert!(matches!(
        insert_raw(&field(8, 16, 0, 9), &mut b, 1),
        Err(CodecError::ShortReport { .. })
    ));
    assert_eq!(b, [0, 0]);
}

#[test]
fn encode_physical_inverts_and_refuses() {
    let mut f = field(0, 16, 0, 65535);
    f.unit = 0x00f0_d121;
    f.unit_exponent = 6; // 0.1 V steps
    assert_eq!(encode_physical(&f, 27.1).unwrap(), 271);
    assert!(matches!(
        encode_physical(&f, 27.15),
        Err(CodecError::NotRepresentable(_))
    ));
    assert!(encode_physical(&f, f64::NAN).is_err());
    let mut g = field(0, 8, 0, 100);
    g.physical_max = 1000;
    assert_eq!(encode_physical(&g, 500.0).unwrap(), 50);
}

fn array(lmin: i64, lmax: i64) -> ArrayField {
    ArrayField {
        kind: ReportKind::Input,
        report_id: 0,
        bit_offset: 0,
        bit_size: 8,
        count: 4,
        usages: vec![
            UsageEntry::One(Usage {
                page: 0x84,
                id: 0x10,
            }),
            UsageEntry::One(Usage {
                page: 0x84,
                id: 0x11,
            }),
            UsageEntry::One(Usage {
                page: 0x84,
                id: 0x12,
            }),
        ],
        logical_min: lmin,
        logical_max: lmax,
        flags: 0,
        collections: Vec::new(),
    }
}

fn u(id: u16) -> ArrayItem {
    ArrayItem::Usage(Usage { page: 0x84, id })
}

#[test]
fn array_min_zero_selects_first_usage() {
    let a = array(0, 2);
    let items = decode_array(&a, &[0, 1, 2, 3]).unwrap();
    assert_eq!(items, [u(0x10), u(0x11), u(0x12), ArrayItem::None]);
}

#[test]
fn array_min_one_zero_means_none() {
    let a = array(1, 3);
    let items = decode_array(&a, &[0, 1, 3, 4]).unwrap();
    assert_eq!(items, [ArrayItem::None, u(0x10), u(0x12), ArrayItem::None]);
}

#[test]
fn unit_info_decodes_nibbles() {
    let mut f = field(0, 8, 0, 255);
    f.unit = 0x00f0_d121;
    let v = decode(&f, &[1]).unwrap().unit;
    assert_eq!(
        v,
        UnitInfo {
            system: 1,
            length: 2,
            mass: 1,
            time: -3,
            temperature: 0,
            current: -1,
            luminous: 0
        }
    );
    f.unit = 0xf001;
    let h = decode(&f, &[1]).unwrap().unit;
    assert_eq!((h.system, h.time, h.length), (1, -1, 0));
}

#[test]
fn encode_tolerance_is_absolute_for_large_raw() {
    let f = field(0, 32, 0, 4_294_967_295);
    assert!(encode_physical(&f, 1e9 + 0.4).is_err());
    assert_eq!(encode_physical(&f, 4_294_967_295.0).unwrap(), 4_294_967_295);
    assert_eq!(encode_physical(&f, 2_147_483_647.0).unwrap(), 2_147_483_647);
    let s = field(0, 32, -2_147_483_648, 2_147_483_647);
    assert_eq!(encode_physical(&s, -1.0).unwrap(), -1);
    let mut e = field(0, 32, 0, 4_294_967_295);
    e.unit_exponent = -3;
    assert!(encode_physical(&e, 3_000_000.000_4).is_err());
    assert_eq!(encode_physical(&e, 3_000_000.0).unwrap(), 3_000_000_000);
}

proptest! {
    #[test]
    fn decode_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..40), pick in any::<usize>()) {
        let fields = ppc_fields();
        for f in &fields {
            let mut b = bytes.clone();
            if let Some(first) = b.first_mut()
                && pick % 2 == 0
            {
                *first = f.report_id;
            }
            let _ = decode(f, &b);
            let _ = insert_raw(f, &mut b, i64::try_from(pick).unwrap_or(0));
        }
    }
}
