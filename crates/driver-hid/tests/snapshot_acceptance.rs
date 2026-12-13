//! Acceptance: fixtures run through
//! selection, readout and the variables pipeline end to end.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::collections::BTreeMap;
use std::time::Duration;

use rupsd_driver_hid::descriptor::parse;
use rupsd_driver_hid::fixture::HidFixture;
use rupsd_driver_hid::profiles::{EMBEDDED, HidIdentity, HidMatcher, driver_spec};
use rupsd_driver_hid::readout::read_all;
use rupsd_driver_hid::replay::ReplayTransport;
use rupsd_model::profile_db::{How, Origin, ProfileDb, SelectionError, select};
use rupsd_model::registry::Registry;
use rupsd_model::settings::{KeyRegistry, UserConfig};
use rupsd_model::variables::{Layer, Pipeline};
use rupsd_types::{BootTime, CanonicalSnapshot, Provenance, Scalar};

const ROOT: &str = env!("CARGO_MANIFEST_DIR");

fn base(dir: &str) -> String {
    format!("{ROOT}/../../{dir}")
}

fn fixture(dir: &str) -> HidFixture {
    let t = std::fs::read_to_string(format!("{}/replay.dump", base(dir))).unwrap();
    HidFixture::parse(&t).unwrap()
}

fn db_with(origin: Origin, extra: &[(&str, &str)]) -> ProfileDb {
    let mut src: Vec<_> = EMBEDDED
        .iter()
        .map(|(n, t)| (Origin::Embedded, *n, *t))
        .collect();
    src.extend(extra.iter().map(|(n, t)| (origin, *n, *t)));
    ProfileDb::new(&[driver_spec()], &src)
}

/// Select the profile for `fx` and run the fixture through its pipeline.
fn snapshot_of(db: &ProfileDb, fx: HidFixture, pin: Option<&str>) -> (String, CanonicalSnapshot) {
    let ident = HidIdentity::from_fixture(&fx).unwrap();
    let sel = select(db, &HidMatcher::new(ident), pin);
    assert!(sel.error.is_none(), "{:?}", sel.error);
    let id = sel.profile.unwrap().id.clone();
    let layers: Vec<Layer> = db
        .chain(&id)
        .unwrap()
        .into_iter()
        .map(Layer::from_profile)
        .collect();
    let pipe = Pipeline::load(&layers, Registry::builtin(), None).unwrap();
    let desc = parse(&fx.descriptor).unwrap();
    let at = BootTime(Duration::from_secs(1));
    let r = read_all(&desc, &ReplayTransport::new(fx), &[], at);
    (id, pipe.evaluate(&r.snapshot, "hid", at))
}

fn num(s: &Scalar) -> f64 {
    match s {
        Scalar::Int(i) => *i as f64,
        Scalar::Float(f) => *f,
        other => panic!("not numeric: {other:?}"),
    }
}

/// HID path to NUT variable, for the variables NUT shows in its data tree.
/// NUT reads the values from the same reports, so the expected value is the
/// one in `nut-hid-tree.txt` for that path; NUT applies no scaling to these
/// (all are already in volts, hertz, percent and seconds), so the tolerance
/// only absorbs float noise from the descriptor's unit exponents.
///
/// The path -> name map follows NUT's `mge-hid`/`usbhid-ups` tables, not the
/// `generic-pdc` ones, so it is the NUT tree that is the oracle here.
const NUT_MAP: &[(&str, &str)] = &[
    ("battery.charge", "UPS.PowerSummary.RemainingCapacity"),
    ("battery.runtime", "UPS.PowerSummary.RunTimeToEmpty"),
    ("battery.voltage", "UPS.PowerSummary.Voltage"),
    ("input.voltage", "UPS.PowerConverter.Input.[1].Voltage"),
    ("output.voltage", "UPS.PowerConverter.Output.Voltage"),
    ("output.frequency", "UPS.PowerConverter.Output.Frequency"),
    ("ups.load", "UPS.PowerSummary.PercentLoad"),
    ("output.voltage.nominal", "UPS.Flow.[4].ConfigVoltage"),
    ("output.frequency.nominal", "UPS.Flow.[4].ConfigFrequency"),
];

/// `path -> value` from the NUT HID tree dump.
fn nut_tree() -> BTreeMap<String, f64> {
    let t = std::fs::read_to_string(base(
        "fixtures/powerwalker/06da-ffff-vi-1200-shl/nut-hid-tree.txt",
    ))
    .unwrap();
    t.lines()
        .filter_map(|l| {
            let path = l.split_whitespace().next()?;
            let v = l.rsplit("value=").next()?.trim().parse::<f64>().ok()?;
            Some((path.to_string(), v))
        })
        .collect()
}

/// The pin the PowerWalker VI 1200 SHL runs with.
const PIN: Option<&str> = Some("powerwalker-vi-1200-shl");

#[test]
fn ppc_snapshot_matches_the_nut_tree() {
    let db = db_with(Origin::Embedded, &[]);
    // The model profile has no match block (the fingerprint is shared):
    // the operator pins it.
    let (id, snap) = snapshot_of(
        &db,
        fixture("fixtures/powerwalker/06da-ffff-vi-1200-shl"),
        PIN,
    );
    assert_eq!(id, "powerwalker-vi-1200-shl");
    let tree = nut_tree();
    for (var, path) in NUT_MAP {
        let want = tree[*path];
        let got = snap
            .values
            .get(*var)
            .unwrap_or_else(|| panic!("snapshot lacks {var}"));
        assert!(
            (num(&got.v) - want).abs() < 1e-6,
            "{var}: got {:?}, NUT {want}",
            got.v
        );
    }
    // The device reports ups.power.nominal = 5 VA; the profile overrides it,
    // so it is deliberately not compared with NUT's 5.
    assert_eq!(tree["UPS.Flow.[4].ConfigApparentPower"], 5.0);
    // NUT: Charging + ACPresent + Good, not discharging -> "OL CHRG".
    assert_eq!(
        snap.values["ups.status"].v,
        Scalar::Text("OL CHRG".into()),
        "{:?}",
        snap.values["ups.status"]
    );
    // NUT's decoding as our token.
    assert_eq!(
        snap.values["ups.test.result"].v,
        Scalar::Text("not_run".into())
    );
    assert_eq!(
        snap.values["ups.beeper.status"].v,
        Scalar::Text("enabled".into())
    );
    // No float noise: voltages and power sit on the registry decimals.
    for var in ["output.voltage", "ups.realpower"] {
        let x = num(&snap.values[var].v);
        let k = if var == "ups.realpower" { 1.0 } else { 10.0 };
        assert_eq!(x, (x * k).round() / k, "{var}: {x}");
    }
    // `battery.type` is a string-index variable: it needs string-descriptor
    // decoding, which is a later phase, so it is not asserted here.
    // NUT's tables do not map these on this device, and neither do we.
    for absent in [
        "battery.voltage.nominal",
        "input.voltage.nominal",
        "input.frequency",
    ] {
        assert!(!snap.values.contains_key(absent), "{absent} is present");
    }
}

#[test]
fn ppc_provenance() {
    let db = db_with(Origin::Embedded, &[]);
    let (_, snap) = snapshot_of(
        &db,
        fixture("fixtures/powerwalker/06da-ffff-vi-1200-shl"),
        PIN,
    );
    let real = &snap.values["ups.realpower.nominal"];
    assert_eq!(num(&real.v), 720.0);
    assert_eq!(real.provenance, Provenance::Configured);
    let nominal = &snap.values["ups.power.nominal"];
    assert_eq!(num(&nominal.v), 1200.0);
    assert_eq!(nominal.provenance, Provenance::Overridden);
    for (var, _) in NUT_MAP {
        assert_eq!(snap.values[*var].provenance, Provenance::Measured, "{var}");
    }
    assert!(snap.values.len() > NUT_MAP.len());
}

#[test]
fn apc_snapshot_is_plausible() {
    let db = db_with(Origin::Embedded, &[]);
    let (id, snap) = snapshot_of(&db, fixture("fixtures/apc/051d-0002-xs1500m"), None);
    assert_eq!(id, "apc-hid");
    let charge = num(&snap.values["battery.charge"].v);
    assert!((0.0..=100.0).contains(&charge), "{charge}");
    assert!(num(&snap.values["battery.runtime"].v) > 0.0);
    assert!(snap.values.contains_key("ups.status"));
}

fn tie_profile(id: &str, key: &str) -> String {
    format!(
        "schema: 1\nprofile_version: 1\nid: {id}\ndriver: hid\nmatch:\n  hid:\n    \
         usb: {{ vid: 0x1111, pid: 0x2222 }}\n    strings: {{ {key}: x }}\n"
    )
}

#[test]
fn equal_specificity_ties_only_the_affected_device() {
    let (ta, tb) = (
        tie_profile("tie-a", "manufacturer"),
        tie_profile("tie-b", "product"),
    );
    let db = db_with(
        Origin::ProfilesD,
        &[("tie-a.yaml", &ta), ("tie-b.yaml", &tb)],
    );
    assert!(db.errors().is_empty(), "{:?}", db.errors());

    let strings = [("manufacturer", "x"), ("product", "x")]
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    let tied = HidIdentity {
        vid: 0x1111,
        pid: 0x2222,
        bcd_device: None,
        strings,
        descriptor_sha256: None,
    };
    let sel = select(&db, &HidMatcher::new(tied), None);
    assert_eq!(sel.how, How::Generic);
    assert_eq!(sel.profile.unwrap().id, "generic-pdc");
    let Some(SelectionError::Tie { a, b }) = sel.error else {
        panic!("expected a tie");
    };
    let mut names = [a, b];
    names.sort();
    assert_eq!(names, ["tie-a", "tie-b"]);

    // A second device in the same database is unaffected.
    let ppc =
        HidIdentity::from_fixture(&fixture("fixtures/powerwalker/06da-ffff-vi-1200-shl")).unwrap();
    let sel = select(&db, &HidMatcher::new(ppc), None);
    assert!(sel.error.is_none(), "{:?}", sel.error);
    assert_eq!(sel.how, How::Matched);
    assert_eq!(sel.profile.unwrap().id, "ppc-offline-ups");
}

/// Bound checking itself is proved in `rupsd-model` settings tests
/// (`bounds_and_types_everywhere`); this is the end-to-end case through the
/// real key registry and a `rupsd.yaml` text.
#[test]
fn yaml_value_outside_the_bounds_is_a_load_error_naming_the_bound() {
    let cfg = "schema: 1\ndevice_defaults:\n  lifecycle.reopen_after_failures: 99\n";
    let reg = KeyRegistry::core();
    let parsed = UserConfig::from_yaml(cfg, "rupsd.yaml");
    let msg = match parsed {
        Err(e) => e.to_string(),
        Ok(u) => {
            let e = rupsd_model::settings::resolve_host(&reg, &u, "rupsd.yaml").unwrap_err();
            e.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        }
    };
    assert!(
        msg.contains("reopen_after_failures") && msg.contains("above the maximum 20"),
        "{msg}"
    );
}

/// A profiles.d profile whose `pre_match` value is outside the key's bound
/// is a load error naming the bound; the device runs on the generic profile
/// (an invalid profile falls back to generic).
#[test]
fn profiles_d_pre_match_outside_its_bound_names_the_bound() {
    use rupsd_model::settings::{DeviceInputs, resolve_device, resolve_host};
    let bad = "schema: 1\nprofile_version: 1\nid: bad-bound\ndriver: hid\nmatch:\n  hid:\n    \
               usb: { vid: 0x1111, pid: 0x2222 }\npre_match:\n  lifecycle.reopen_after_failures: \
               { value: 99 }\n";
    let db = db_with(Origin::ProfilesD, &[("bad-bound.yaml", bad)]);
    assert!(db.errors().is_empty(), "{:?}", db.errors());
    let reg = KeyRegistry::core();
    let user = UserConfig::from_yaml("schema: 1\n", "rupsd.yaml").unwrap();
    let host = resolve_host(&reg, &user, "rupsd.yaml").unwrap();
    let run = |id: &str| {
        let chain = db.chain(id).unwrap();
        resolve_device(
            &reg,
            &host,
            &DeviceInputs {
                name: "d",
                driver: "hid",
                chain: &chain,
                user: &user,
                user_source: "rupsd.yaml",
            },
        )
    };
    let errs = run("bad-bound").unwrap_err();
    let msg: Vec<String> = errs.iter().map(ToString::to_string).collect();
    let msg = msg.join("\n");
    assert!(
        msg.contains("reopen_after_failures")
            && msg.contains("above the maximum 20")
            && msg.contains("bad-bound"),
        "{msg}"
    );
    // The fallback: the generic profile resolves cleanly.
    assert!(run("generic-pdc").is_ok());
}
