//! Acceptance tests for the device readout.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use core::time::Duration;

use rupsd_driver_hid::descriptor::{ReportKind, parse};
use rupsd_driver_hid::fixture::{ErrKind, HidFixture};
use rupsd_driver_hid::readout::{ReadErrorKind, Readout, read_all};
use rupsd_driver_hid::replay::{ReplayTransport, TransportError};
use rupsd_types::{BootTime, FieldPath, RawValue};

const APC: &str = "apc/051d-0002-xs1500m/replay.dump";
const PPC: &str = "powerwalker/06da-ffff-vi-1200-shl/replay.dump";
const AT: BootTime = BootTime(Duration::from_secs(42));

fn fixture(rel: &str) -> String {
    std::fs::read_to_string(format!(
        "{}/../../fixtures/{rel}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

fn run(fx: HidFixture) -> Readout {
    let desc = parse(&fx.descriptor).unwrap();
    read_all(&desc, &ReplayTransport::new(fx), &[], AT)
}

fn load(rel: &str) -> HidFixture {
    HidFixture::parse(&fixture(rel)).unwrap()
}

fn assert_complete(r: &Readout) {
    for f in &r.fields {
        let p = FieldPath(f.path.clone());
        assert!(r.catalogue.fields.contains(&p), "{} in catalogue", f.path);
        assert!(r.snapshot.fields.contains_key(&p), "{} in snapshot", f.path);
    }
    for a in &r.arrays {
        for (_, path) in &a.usages {
            let p = FieldPath(path.clone());
            assert!(r.catalogue.fields.contains(&p), "{path} in catalogue");
            assert!(r.snapshot.fields.contains_key(&p), "{path} in snapshot");
        }
    }
}

#[test]
fn ppc_readout_matches_nut_tree() {
    let r = run(load(PPC));
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert!(r.unknown_reports.is_empty());
    let mut n = 0;
    for line in fixture("powerwalker/06da-ffff-vi-1200-shl/nut-hid-tree.txt").lines() {
        let (path, rest) = line.split_once("Feature").unwrap();
        let num = |key: &str| {
            rest.split_once(key)
                .unwrap()
                .1
                .split_whitespace()
                .next()
                .unwrap()
        };
        let id = u8::from_str_radix(num("id=0x"), 16).unwrap();
        let off: u32 = num("off=").parse().unwrap();
        let size: u32 = num("size=").parse().unwrap();
        let want: f64 = num("value=").parse().unwrap();
        let path = path
            .trim()
            .replace("ffff", "ffff:")
            .replace("ffff::", "ffff:");
        let f = r
            .fields
            .iter()
            .find(|f| f.path == path && f.report_id == id && f.bit_offset == off)
            .unwrap_or_else(|| panic!("{path} missing"));
        assert_eq!(f.kind, ReportKind::Feature);
        assert_eq!(f.bit_size, size);
        assert!(
            (f.si - want).abs() <= 1e-9 * want.abs().max(1.0),
            "{path}: {} vs {want}",
            f.si
        );
        n += 1;
    }
    assert_eq!(n, 34);
    assert_complete(&r);
}

#[test]
fn apc_decodes_with_no_errors() {
    let r = run(load(APC));
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    // Feature 0x0c is `0c 64 e4 0c`: RemainingCapacity = 0x64 = 100.
    let f = r
        .fields
        .iter()
        .find(|f| {
            f.path == "UPS.PowerSummary.RemainingCapacity"
                && f.report_id == 0x0c
                && f.kind == ReportKind::Feature
        })
        .unwrap();
    assert_eq!(f.raw, 100);
    assert_complete(&r);
}

#[test]
fn recorded_err_is_per_report() {
    let mut fx = load(PPC);
    let full = run(fx.clone());
    let victim = full
        .fields
        .iter()
        .find(|f| f.kind == ReportKind::Feature)
        .unwrap()
        .report_id;
    fx.errors
        .insert((ReportKind::Feature, victim), ErrKind::Stall);
    let r = run(fx);
    assert_eq!(r.errors.len(), 1);
    let e = &r.errors[0];
    assert_eq!((e.kind, e.report_id), (ReportKind::Feature, victim));
    assert_eq!(e.error, ReadErrorKind::Transport(TransportError::Stall));
    assert!(r.fields.iter().all(|f| f.report_id != victim));
    let others = full.fields.iter().filter(|f| f.report_id != victim).count();
    assert_eq!(r.fields.len(), others);
}

#[test]
fn snapshot_carries_raw_ints_and_injected_time() {
    let r = run(load(APC));
    let f = &r.snapshot.fields[&FieldPath("UPS.PowerSummary.RemainingCapacity".into())];
    assert_eq!(f.value, RawValue::Int(100));
    assert_eq!(f.read_at, AT);
}

#[test]
fn snapshot_carries_scaled_si_values() {
    let r = run(load(PPC));
    let get = |p: &str| r.snapshot.fields[&FieldPath(p.into())].clone();
    let batt = get("UPS.PowerSummary.Voltage");
    assert_eq!(batt.value, RawValue::Int(271));
    assert!((batt.scaled.unwrap() - 27.1).abs() < 1e-9);
    assert!((get("UPS.PowerConverter.Output.Frequency").scaled.unwrap() - 49.6).abs() < 1e-9);
    assert!(!batt.out_of_range);
}

#[test]
fn short_report_is_a_report_error() {
    let mut fx = load(APC);
    fx.feature.insert(0x0c, vec![0x0c]);
    let r = run(fx);
    assert!(r.errors.iter().any(|e| e.report_id == 0x0c));
    assert!(r.fields.iter().any(|f| f.report_id != 0x0c));
}

const KSTAR: &str = "kstar/09d6-0001-ups-hi/replay.dump";
const RUNTIME: &str = "UPS.PowerSummary.RunTimeToEmpty";
const CAPACITY: &str = "UPS.PowerSummary.RemainingCapacity";

/// KSTAR with its Input 0x0f read beside Feature 0x0f, as kstar-hid asks.
fn kstar_beside(fx: HidFixture) -> Readout {
    let mut desc = parse(&fx.descriptor).unwrap();
    desc.read_input_beside(&[0x0f].into());
    read_all(&desc, &ReplayTransport::new(fx), &[], AT)
}

fn raw(r: &Readout, path: &str) -> Option<RawValue> {
    r.snapshot
        .fields
        .get(&FieldPath(path.into()))
        .map(|f| f.value.clone())
}

/// By default an id declared both ways is read as Feature only, so the
/// KSTAR's runtime (only on Input 0x0f) is not read. With the id listed
/// (`hid.input_reports`) the Input report is read after the Feature ones.
#[test]
fn input_beside_feature_is_read_only_when_asked() {
    use rupsd_driver_hid::readout::walk_plan;
    let fx = load(KSTAR);
    let mut desc = parse(&fx.descriptor).unwrap();
    assert!(!walk_plan(&desc).contains(&(ReportKind::Input, 0x0f)));
    assert_eq!(raw(&run(fx.clone()), RUNTIME), None);
    desc.read_input_beside(&[0x0f].into());
    let plan = walk_plan(&desc);
    assert!(plan.contains(&(ReportKind::Feature, 0x0f)), "{plan:?}");
    assert_eq!(plan.last(), Some(&(ReportKind::Input, 0x0f)), "{plan:?}");
    assert_eq!(raw(&kstar_beside(fx), RUNTIME), Some(RawValue::Int(7200)));
}

/// RemainingCapacity is on both reports of 0x0f: the Feature read comes
/// first and wins, whatever the Input report says.
#[test]
fn the_feature_copy_of_a_path_wins_over_the_input_one() {
    let mut fx = load(KSTAR);
    let input = fx.input.get_mut(&0x0f).unwrap();
    input[1..4].copy_from_slice(&[0x64, 0x00, 0x00]);
    let r = kstar_beside(fx);
    assert_eq!(raw(&r, CAPACITY), Some(RawValue::Int(1500)));
    assert_eq!(raw(&r, RUNTIME), Some(RawValue::Int(7200)));
}

/// Firmware that answers a GET_REPORT by id alone sends the Feature bytes
/// for Input 0x0f: runtime then reads 272 s instead of 7200 s. Too low,
/// so a runtime-based shutdown would come early, never late; this is why
/// the read is opt-in per profile.
#[test]
fn input_answered_with_the_feature_bytes_reads_a_low_runtime() {
    let mut fx = load(KSTAR);
    let feature = fx.feature[&0x0f].clone();
    fx.input.insert(0x0f, feature);
    assert_eq!(raw(&kstar_beside(fx), RUNTIME), Some(RawValue::Int(272)));
}
