//! Acceptance tests for descriptor patches.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use rupsd_driver_hid::codec::decode;
use rupsd_driver_hid::descriptor::{ReportDescriptor, parse};
use rupsd_driver_hid::patch::{DescriptorPatch, PatchOutcome, apply, descriptor_sha256, merge};
use serde_json::json;

fn ppc_bytes() -> Vec<u8> {
    let path = format!(
        "{}/../../fixtures/powerwalker/06da-ffff-vi-1200-shl/report-descriptor.hex",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(path)
        .unwrap()
        .split_whitespace()
        .map(|b| u8::from_str_radix(b, 16).unwrap())
        .collect()
}

fn patch(v: serde_json::Value) -> DescriptorPatch {
    serde_json::from_value(v).unwrap()
}

/// One 16-bit Feature Voltage field, logical 0..255, physical 0/0, no unit.
fn synthetic_bytes() -> Vec<u8> {
    vec![
        0x05, 0x84, 0x09, 0x04, 0xA1, 0x01, 0x09, 0x30, 0x15, 0x00, 0x26, 0xFF, 0x00, 0x75, 0x10,
        0x95, 0x01, 0xB1, 0x02, 0xC0,
    ]
}

fn synthetic() -> ReportDescriptor {
    parse(&synthetic_bytes()).unwrap()
}

#[test]
fn widening_logical_max_brings_value_in_range() {
    let mut d = synthetic();
    let report = [0x00, 0x01];
    assert!(decode(&d.fields[0], &report).unwrap().out_of_range);
    let p = patch(json!({
        "path": d.fields[0].path().as_str(), "report": 0,
        "set": { "logical_max": 65535 }
    }));
    assert_eq!(
        apply(&mut d, &[p]),
        vec![PatchOutcome::Applied { matched: 1 }]
    );
    assert!(!decode(&d.fields[0], &report).unwrap().out_of_range);
}

#[test]
fn ppc_patch_changes_only_the_target_field() {
    let orig = parse(&ppc_bytes()).unwrap();
    let mut d = orig.clone();
    let p = patch(json!({
        "path": "UPS.PowerConverter.Input.[1].Voltage", "report": "0x31",
        "set": { "unit_exponent": 0 }
    }));
    let before: Vec<i8> = orig
        .fields
        .iter()
        .filter(|f| f.report_id == 0x31)
        .map(|f| f.unit_exponent)
        .collect();
    assert!(
        before.iter().any(|e| *e != 0),
        "pick an exponent that changes"
    );
    let out = apply(&mut d, &[p]);
    assert!(matches!(out[0], PatchOutcome::Applied { matched } if matched >= 1));
    let mut changed = 0;
    for (a, b) in orig.fields.iter().zip(&d.fields) {
        if a == b {
            continue;
        }
        changed += 1;
        assert_eq!(a.report_id, 0x31);
        assert_eq!(a.path().as_str(), "UPS.PowerConverter.Input.[1].Voltage");
        assert_eq!(b.unit_exponent, 0);
        let mut a2 = a.clone();
        a2.unit_exponent = 0;
        assert_eq!(&a2, b);
    }
    assert!(changed >= 1);
    assert_eq!(orig.arrays, d.arrays);
}

#[test]
fn unmatched_and_rejected_leave_descriptor_unchanged() {
    let mut d = synthetic();
    let orig = d.clone();
    let path = d.fields[0].path().as_str().to_owned();
    let unmatched = patch(json!({"path": "UPS.Nope", "report": 0, "set": {"logical_max": 9}}));
    let wrong_id = patch(json!({"path": path, "report": 9, "set": {"logical_max": 9}}));
    let bad = patch(json!({"path": path, "report": 0, "set": {"logical_min": 300}}));
    let out = apply(&mut d, &[unmatched, wrong_id, bad]);
    assert_eq!(out[0], PatchOutcome::Unmatched);
    assert_eq!(out[1], PatchOutcome::Unmatched);
    assert!(matches!(out[2], PatchOutcome::Rejected(_)));
    assert_eq!(d, orig);
}

#[test]
fn parses_a_path_patch() {
    let p = patch(json!({
        "path": "UPS.PowerConverter.Input.[1].Voltage",
        "report": 0x31,
        "set": { "logical_max": 65535, "unit_exponent": 0 }
    }));
    assert_eq!(p.report, 0x31);
    assert_eq!(p.set.logical_max, Some(65535));
    assert_eq!(p.set.unit_exponent, Some(0));
    for (k, v) in [("reason", json!("r")), ("evidence", json!(["e"]))] {
        let e = parse_err(json!({"path": "A", "report": "0x31", "set": {"unit": 1}, k: v}));
        assert!(
            e.contains(&format!("descriptor patch A report 0x31.{k}: removed")),
            "{e}"
        );
    }
    let hex = patch(json!({"path": "A", "report": "0x31", "set": {"unit": 1}}));
    assert_eq!(hex.report, 0x31);
}

fn parse_err(v: serde_json::Value) -> String {
    serde_json::from_value::<DescriptorPatch>(v)
        .unwrap_err()
        .to_string()
}

#[test]
fn rejects_bad_shapes() {
    let e = parse_err(json!({"path": "A", "report": 1, "set": {"unit": 1}, "when": "x"}));
    assert!(e.contains("Next") && e.contains("when"), "{e}");
    assert!(
        parse_err(json!({"path": "A", "report": 1, "set": {"unit": 1}, "remove": true}))
            .contains("remove")
    );
    assert!(parse_err(json!({"path": "A", "report": 1, "set": {}})).contains("at least one"));
    assert!(parse_err(json!({"path": "A", "report": 1})).contains("set"));
    assert!(
        parse_err(json!({"path": "A", "report": 1, "set": {"report_size": 8}}))
            .contains("report_size")
    );
    assert!(parse_err(json!({"path": "A", "report": 300, "set": {"unit": 1}})).contains("report"));
    assert!(parse_err(json!({"path": "A", "report": 1, "set": {"unit": 1}, "x": 1})).contains("x"));
}

#[test]
fn merge_replaces_whole_entries_and_removes() {
    let a = patch(json!({"path": "A", "report": 1, "set": {"logical_max": 10}}));
    let b = patch(json!({"path": "B", "report": 1, "set": {"logical_max": 20}}));
    let a_hi = patch(json!({"path": "A", "report": 1, "set": {"unit_exponent": 1}}));
    let b_rm = patch(json!({"path": "B", "report": 1, "remove": true}));
    let c = patch(json!({"path": "A", "report": 2, "set": {"logical_max": 5}}));

    let m = merge(&[a.clone(), b.clone()], &[a_hi.clone(), c.clone()]);
    assert_eq!(m, vec![a_hi.clone(), b.clone(), c.clone()]);
    assert_eq!(m[0].set.logical_max, None);

    let m = merge(&[a.clone(), b], std::slice::from_ref(&b_rm));
    assert_eq!(m, vec![a]);
    assert!(merge(&[], &[b_rm]).is_empty());
}

#[test]
fn sha256_of_ppc_descriptor() {
    let bytes = ppc_bytes();
    assert_eq!(bytes.len(), 495);
    assert_eq!(
        descriptor_sha256(&bytes),
        "2199a4b38981297669691b6f0ce1b662bbfb72bdbd0173329520d144b46db733"
    );
}

fn voltage_patch(set: serde_json::Value) -> DescriptorPatch {
    let d = synthetic();
    patch(json!({"path": d.fields[0].path().as_str(), "report": 0, "set": set}))
}

#[test]
fn defaulted_physical_follows_widened_logical() {
    let mut d = synthetic();
    let p = voltage_patch(json!({"logical_max": 65535, "unit_exponent": 0}));
    assert_eq!(
        apply(&mut d, &[p]),
        vec![PatchOutcome::Applied { matched: 1 }]
    );
    let v = decode(&d.fields[0], &[0xfc, 0x08]).unwrap();
    assert_eq!(v.raw, 2300);
    assert!((v.physical - 2300.0).abs() < 1e-9, "{}", v.physical);
    assert!((v.si - 2300.0).abs() < 1e-9, "{}", v.si);
}

#[test]
fn explicit_physical_patch_is_kept() {
    let mut d = synthetic();
    let p = voltage_patch(json!({"logical_max": 65535, "physical_min": 0, "physical_max": 100}));
    apply(&mut d, &[p]);
    assert_eq!(d.fields[0].physical_max, 100);
    // A later logical patch must not drag the explicit physical range along.
    let q = voltage_patch(json!({"logical_max": 1000}));
    apply(&mut d, &[q]);
    assert_eq!(d.fields[0].physical_max, 100);
}

#[test]
fn logical_range_must_fit_bit_size() {
    let mut d = synthetic();
    let orig = d.clone();
    let bad = voltage_patch(json!({"logical_min": -1, "logical_max": 100000}));
    let too_big = voltage_patch(json!({"logical_max": 65536}));
    let out = apply(&mut d, &[bad, too_big]);
    assert!(matches!(out[0], PatchOutcome::Rejected(_)));
    assert!(matches!(out[1], PatchOutcome::Rejected(_)));
    assert_eq!(d, orig);
    let ok = voltage_patch(json!({"logical_min": 0, "logical_max": 65535}));
    assert_eq!(
        apply(&mut d, &[ok]),
        vec![PatchOutcome::Applied { matched: 1 }]
    );
    let signed = voltage_patch(json!({"logical_min": -32768, "logical_max": 32767}));
    assert_eq!(
        apply(&mut d, &[signed]),
        vec![PatchOutcome::Applied { matched: 1 }]
    );
}

#[test]
fn unit_exponent_out_of_range_rejected_in_patch_only() {
    let e = parse_err(json!({"path": "A", "report": 1, "set": {"unit_exponent": 100}}));
    assert!(e.contains("unit_exponent"), "{e}");
    // A descriptor with an odd full-width exponent still parses (tolerance).
    let d = [
        0x05, 0x84, 0x09, 0x30, 0x55, 0x40, 0x75, 8, 0x95, 1, 0xb1, 0x02,
    ];
    assert!(rupsd_driver_hid::descriptor::parse(&d).is_ok());
}
