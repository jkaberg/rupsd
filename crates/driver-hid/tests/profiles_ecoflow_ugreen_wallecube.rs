//! The EcoFlow, Ugreen US2000 and WalleCube W150 profiles load,
//! select only for their own identity, and carry the mappings, removals
//! and patches they need.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::collections::BTreeMap;

use rupsd_driver_hid::patch::{self, DescriptorPatch};
use rupsd_driver_hid::profiles::{EMBEDDED, HidIdentity, HidMatcher, driver_spec};
use rupsd_model::profile_db::{How, Origin, ProfileDb, select};
use rupsd_model::registry::Registry;
use rupsd_model::variables::{Layer, Pipeline};
use rupsd_types::{
    BootTime, CanonicalSnapshot, FieldPath, Flag, Power, RawField, RawSnapshot, RawValue, Scalar,
};

const NEW: &[&str] = &["ecoflow-hid", "ugreen-us2000", "wallecube-w150"];

const W150_SHA: &str = "592825018aaa910483dc5368dc4653eaaf142ff4374657ebfc9f0a4dc4c3b5a7";

fn db() -> ProfileDb {
    let src: Vec<_> = EMBEDDED
        .iter()
        .map(|(n, t)| (Origin::Embedded, *n, *t))
        .collect();
    ProfileDb::new(&[driver_spec()], &src)
}

fn pipeline(d: &ProfileDb, id: &str) -> Pipeline {
    let layers: Vec<Layer> = d
        .chain(id)
        .unwrap()
        .into_iter()
        .map(Layer::from_profile)
        .collect();
    Pipeline::load(&layers, Registry::builtin(), None).unwrap()
}

fn identity(vid: u16, pid: u16, strings: &[(&str, &str)], sha: Option<&str>) -> HidIdentity {
    HidIdentity {
        vid,
        pid,
        bcd_device: Some(0x0100),
        strings: strings
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect::<BTreeMap<_, _>>(),
        descriptor_sha256: sha.map(str::to_owned),
    }
}

fn pick(d: &ProfileDb, i: HidIdentity) -> (String, How) {
    let s = select(d, &HidMatcher::new(i), None);
    assert!(s.error.is_none(), "{:?}", s.error);
    (s.profile.unwrap().id.clone(), s.how)
}

fn chain_patches(d: &ProfileDb, id: &str) -> Vec<DescriptorPatch> {
    let chain = d.chain(id).unwrap();
    patch::from_driver_data(chain.iter().filter_map(|p| p.driver_data.as_ref())).unwrap()
}

fn chain_skip(d: &ProfileDb, id: &str) -> std::collections::BTreeSet<u8> {
    let chain = d.chain(id).unwrap();
    rupsd_driver_hid::skip::from_driver_data(chain.iter().filter_map(|p| p.driver_data.as_ref()))
        .unwrap()
}

fn commands(d: &ProfileDb, id: &str) -> Vec<String> {
    d.effective_commands(id)
        .unwrap()
        .into_iter()
        .map(|c| c.name)
        .collect()
}

/// A pipeline input of named values, as the driver hands them over.
fn raw(fields: &[(&str, RawValue, Option<f64>)]) -> RawSnapshot {
    RawSnapshot {
        fields: fields
            .iter()
            .map(|(p, v, s)| {
                let f = RawField {
                    value: v.clone(),
                    scaled: *s,
                    out_of_range: false,
                    read_at: BootTime(std::time::Duration::from_secs(1)),
                };
                (FieldPath((*p).into()), f)
            })
            .collect(),
    }
}

fn eval(p: &Pipeline, r: &RawSnapshot) -> CanonicalSnapshot {
    p.evaluate(r, "hid", BootTime(std::time::Duration::from_secs(1)))
}

fn number(s: &CanonicalSnapshot, k: &str) -> Option<f64> {
    s.values.get(k).map(|v| match &v.v {
        Scalar::Int(i) => *i as f64,
        Scalar::Float(f) => *f,
        other => panic!("{k}: {other:?}"),
    })
}

fn int(n: i64) -> (RawValue, Option<f64>) {
    (RawValue::Int(n), Some(n as f64))
}

fn flag(b: bool) -> (RawValue, Option<f64>) {
    (RawValue::Int(i64::from(b)), Some(f64::from(u8::from(b))))
}

#[test]
fn the_new_profiles_load_clean() {
    let d = db();
    assert!(d.errors().is_empty(), "{:?}", d.errors());
    for id in NEW {
        let p = d.profile(id).unwrap_or_else(|| panic!("{id} missing"));
        assert!(!p.is_abstract, "{id}");
        assert!(!d.is_broken(id), "{id}");
        pipeline(&d, id);
    }
}

#[test]
fn ecoflow_selects_on_its_manufacturer_only() {
    let d = db();
    for product in ["EF-UPS-RIVER 3 Plus", "EF-UPS-R3P", "EF-UPS-DELTA"] {
        let i = identity(
            0x3746,
            0xffff,
            &[("manufacturer", "EcoFlow"), ("product", product)],
            None,
        );
        assert_eq!(pick(&d, i), ("ecoflow-hid".into(), How::Matched));
    }
    let other = identity(0x3746, 0xffff, &[("manufacturer", "Other")], None);
    assert_eq!(pick(&d, other).0, "generic-pdc");
    let bare = identity(0x3746, 0xffff, &[], None);
    assert_eq!(pick(&d, bare).0, "generic-pdc");
    let pid = identity(0x3746, 0x0001, &[("manufacturer", "EcoFlow")], None);
    assert_eq!(pick(&d, pid).0, "generic-pdc");
}

#[test]
fn ecoflow_runtime_counts_minutes_and_drops_what_misleads() {
    let d = db();
    let p = pipeline(&d, "ecoflow-hid");
    for gone in [
        "battery.voltage",
        "battery.runtime.low",
        "ups.realpower.nominal",
        "ups.beeper.status",
    ] {
        assert!(p.spec(gone).is_none(), "{gone}");
    }
    for kept in [
        "battery.charge",
        "battery.charge.low",
        "battery.charge.warning",
        "battery.voltage.nominal",
    ] {
        assert!(p.spec(kept).is_some(), "{kept}");
    }
    let cmds = commands(&d, "ecoflow-hid");
    assert!(cmds.iter().all(|c| !c.starts_with("beeper.")), "{cmds:?}");

    let ps = "UPS.PowerSummary";
    let (rt, rts) = int(56);
    let (ch, chs) = int(40);
    let (ac, acs) = flag(false);
    let (lb, lbs) = flag(true);
    let (nr, nrs) = flag(true);
    let (dis, diss) = flag(true);
    let r = raw(&[
        (&format!("{ps}.RunTimeToEmpty"), rt, rts),
        (&format!("{ps}.RemainingCapacity"), ch, chs),
        (&format!("{ps}.PresentStatus.ACPresent"), ac, acs),
        (
            &format!("{ps}.PresentStatus.BelowRemainingCapacityLimit"),
            lb,
            lbs,
        ),
        (&format!("{ps}.PresentStatus.NeedReplacement"), nr, nrs),
        (&format!("{ps}.PresentStatus.Discharging"), dis, diss),
        (&format!("{ps}.Voltage"), RawValue::Int(1300), Some(13.0)),
    ]);
    let s = eval(&p, &r);
    assert_eq!(number(&s, "battery.runtime"), Some(3360.0));
    assert_eq!(number(&s, "battery.charge"), Some(40.0));
    assert!(number(&s, "battery.voltage").is_none());
    assert_eq!(s.status.power, Power::OnBattery);
    assert!(s.status.unknown.contains(Flag::LowBattery));
    assert!(!s.status.flags.contains(Flag::LowBattery));
    assert!(s.status.unknown.contains(Flag::ReplaceBattery));
    assert!(s.status.flags.contains(Flag::Discharging));
    // generic-pdc reads the same bits as set.
    let g = eval(&pipeline(&d, "generic-pdc"), &r);
    assert!(g.status.flags.contains(Flag::LowBattery));
    assert_eq!(number(&g, "battery.runtime"), Some(56.0));
}

#[test]
fn ugreen_selects_on_its_manufacturer() {
    let d = db();
    for product in ["US2000", "US2000 DC UPS", "US3000"] {
        let i = identity(
            0x2b89,
            0xffff,
            &[("manufacturer", "UGREEN"), ("product", product)],
            None,
        );
        assert_eq!(pick(&d, i), ("ugreen-us2000".into(), How::Matched));
    }
    for strings in [
        &[("manufacturer", "Other"), ("product", "US2000")][..],
        &[("product", "US2000")][..],
        &[][..],
    ] {
        let i = identity(0x2b89, 0xffff, strings, None);
        assert_eq!(pick(&d, i).0, "generic-pdc", "{strings:?}");
    }
}

#[test]
fn ugreen_keeps_charge_and_mains_and_drops_fixed_bytes() {
    let d = db();
    assert_eq!(
        chain_skip(&d, "ugreen-us2000"),
        [0xdd, 0xfe, 0xff].into_iter().collect()
    );
    let p = pipeline(&d, "ugreen-us2000");
    for gone in ["ups.load", "battery.charge.low", "output.voltage.nominal"] {
        assert!(p.spec(gone).is_none(), "{gone}");
    }
    for kept in ["battery.charge", "battery.runtime", "output.voltage"] {
        assert!(p.spec(kept).is_some(), "{kept}");
    }
    let cmds = commands(&d, "ugreen-us2000");
    assert!(cmds.iter().all(|c| !c.starts_with("test.")), "{cmds:?}");

    let ps = "UPS.PowerSummary";
    let ps_flag = |name: &str, b: bool| {
        let (v, s) = flag(b);
        (format!("{ps}.PresentStatus.{name}"), v, s)
    };
    let bits = [
        ps_flag("ACPresent", true),
        ps_flag("BelowRemainingCapacityLimit", false),
        ps_flag("Charging", false),
        ps_flag("Discharging", false),
        ps_flag("Overload", false),
        ps_flag("ShutdownImminent", false),
        ps_flag("NeedReplacement", false),
        ps_flag("InternalFailure", false),
    ];
    let snapshot = |ac: bool, runtime: i64| {
        let mut f: Vec<(String, RawValue, Option<f64>)> = bits.to_vec();
        f[0] = ps_flag("ACPresent", ac);
        let (v, s) = int(runtime);
        f.push((format!("{ps}.RunTimeToEmpty"), v, s));
        let (v, s) = int(100);
        f.push((format!("{ps}.RemainingCapacity"), v, s));
        let refs: Vec<(&str, RawValue, Option<f64>)> = f
            .iter()
            .map(|(p, v, s)| (p.as_str(), v.clone(), *s))
            .collect();
        raw(&refs)
    };
    // On mains the runtime field holds 65535: no estimate.
    let mains = eval(&p, &snapshot(true, 65535));
    assert_eq!(mains.status.power, Power::OnLine);
    assert!(number(&mains, "battery.runtime").is_none());
    assert_eq!(number(&mains, "battery.charge"), Some(100.0));
    for f in [
        Flag::LowBattery,
        Flag::Charging,
        Flag::Discharging,
        Flag::Overload,
        Flag::ShutdownImminent,
        Flag::ReplaceBattery,
        Flag::InternalFailure,
    ] {
        assert!(mains.status.unknown.contains(f), "{f:?}");
    }
    let battery = eval(&p, &snapshot(false, 900));
    assert_eq!(battery.status.power, Power::OnBattery);
    assert_eq!(number(&battery, "battery.runtime"), Some(900.0));
}

#[test]
fn w150_selects_on_strings_and_descriptor() {
    let d = db();
    let strings = [("manufacturer", "WalleCube"), ("product", "Smart UPS W150")];
    let w150 = identity(0x04d8, 0xd005, &strings, Some(W150_SHA));
    assert_eq!(pick(&d, w150), ("wallecube-w150".into(), How::Matched));
    // 04d8 is a general vendor id: another descriptor, other strings or
    // another PID run generic-pdc.
    let other_desc = identity(0x04d8, 0xd005, &strings, Some(&"0".repeat(64)));
    assert_eq!(pick(&d, other_desc).0, "generic-pdc");
    let other_strings = identity(
        0x04d8,
        0xd005,
        &[("manufacturer", "Mini-Box.Com"), ("product", "OPEN-UPS2")],
        Some(W150_SHA),
    );
    assert_eq!(pick(&d, other_strings).0, "generic-pdc");
    let other_pid = identity(0x04d8, 0xd004, &strings, Some(W150_SHA));
    assert_eq!(pick(&d, other_pid).0, "generic-pdc");
}

#[test]
fn w150_reads_its_voltages_in_millivolts() {
    let d = db();
    let patches = chain_patches(&d, "wallecube-w150");
    assert_eq!(patches.len(), 2, "{patches:?}");
    for path in [
        "UPS.PowerSummary.Input.Voltage",
        "UPS.PowerSummary.Output.Voltage",
    ] {
        let p = patches.iter().find(|p| p.path == path).unwrap();
        assert_eq!(p.report, 0x02);
        assert_eq!(p.set.unit_exponent, Some(4));
        assert!(!p.remove);
    }
    let p = pipeline(&d, "wallecube-w150");
    let r = raw(&[
        (
            "UPS.PowerSummary.Input.Voltage",
            RawValue::Int(12347),
            Some(12.347),
        ),
        (
            "UPS.PowerSummary.Output.Voltage",
            RawValue::Int(12184),
            Some(12.184),
        ),
    ]);
    // Shown to the registry's 0.1 V.
    let s = eval(&p, &r);
    assert_eq!(number(&s, "input.voltage"), Some(12.3));
    assert_eq!(number(&s, "output.voltage"), Some(12.2));
    let g = eval(&pipeline(&d, "generic-pdc"), &r);
    assert!(number(&g, "input.voltage").is_none());
    assert!(number(&g, "output.voltage").is_none());
}
