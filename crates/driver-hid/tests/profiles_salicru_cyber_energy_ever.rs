//! Salicru 2e66, Cyber Energy 0483:a430 and Ever 2e51:ffff. Each
//! profile loads, selects for its own identity only, and carries the paths
//! and patches it needs.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::collections::BTreeMap;

use rupsd_driver_hid::patch;
use rupsd_driver_hid::profiles::{EMBEDDED, HidIdentity, HidMatcher, driver_spec};
use rupsd_model::profile_db::{How, Origin, ProfileDb, select};
use serde_json::{Value, json};

fn db() -> ProfileDb {
    let src: Vec<_> = EMBEDDED
        .iter()
        .map(|(n, t)| (Origin::Embedded, *n, *t))
        .collect();
    let d = ProfileDb::new(&[driver_spec()], &src);
    assert!(d.errors().is_empty(), "{:?}", d.errors());
    d
}

fn id(vid: u16, pid: u16, strings: &[(&str, &str)]) -> HidIdentity {
    let s: BTreeMap<String, String> = strings
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    HidIdentity::new(vid, pid, None, s, &[0x05, 0x84])
}

fn pick(d: &ProfileDb, i: HidIdentity) -> (String, How) {
    let s = select(d, &HidMatcher::new(i), None);
    assert!(s.error.is_none(), "{:?}", s.error);
    (s.profile.unwrap().id.clone(), s.how)
}

/// `from` of variable `name` as the profile `id` itself states it.
fn own_from(d: &ProfileDb, id: &str, name: &str) -> Value {
    let p = d.chain(id).unwrap().into_iter().last().unwrap();
    assert_eq!(p.id, id);
    p.variables[name]["from"].clone()
}

fn own_flag_from(d: &ProfileDb, id: &str, name: &str) -> Value {
    let p = d.chain(id).unwrap().into_iter().last().unwrap();
    p.status_flags[name]["from"].clone()
}

fn chain_patches(d: &ProfileDb, id: &str) -> Vec<patch::DescriptorPatch> {
    let chain = d.chain(id).unwrap();
    patch::from_driver_data(chain.iter().filter_map(|p| p.driver_data.as_ref())).unwrap()
}

#[test]
fn salicru_hid_selects_the_hid_pdc_pids_only() {
    let d = db();
    for (pid, product) in [(0x0300, " 850"), (0x0302, "2000")] {
        let i = id(0x2e66, pid, &[("manufacturer", "1"), ("product", product)]);
        assert_eq!(
            pick(&d, i),
            ("salicru-hid".into(), How::Matched),
            "{pid:04x}"
        );
    }
    // The vendor-protocol PIDs, the TWIN PRO2 and the PIDs with no known
    // model stay on generic-pdc.
    for pid in [0x0101, 0x0102, 0x0201, 0x0202, 0x0203] {
        let i = id(0x2e66, pid, &[("manufacturer", "Salicru")]);
        assert_eq!(pick(&d, i).0, "generic-pdc", "{pid:04x}");
    }
}

#[test]
fn salicru_hid_reads_the_output_collection_first() {
    let d = db();
    assert_eq!(
        own_from(&d, "salicru-hid", "ups.load"),
        json!([
            "UPS.Output.PercentLoad",
            "UPS.PowerSummary.PercentLoad",
            "UPS.PowerConverter.PercentLoad"
        ])
    );
    assert_eq!(
        own_from(&d, "salicru-hid", "ups.realpower.nominal"),
        json!([
            "UPS.Output.ConfigActivePower",
            "UPS.PowerConverter.ConfigActivePower",
            "UPS.Flow.[4].ConfigActivePower"
        ])
    );
    assert_eq!(
        own_from(&d, "salicru-hid", "ups.test.result"),
        json!([
            "UPS.Output.Test",
            "UPS.BatterySystem.Battery.Test",
            "UPS.Battery.Test"
        ])
    );
    assert_eq!(
        own_flag_from(&d, "salicru-hid", "overload")[0],
        json!("UPS.Output.Overload")
    );
    assert_eq!(
        own_flag_from(&d, "salicru-hid", "boost")[0],
        json!("UPS.Output.Boost")
    );
    let p = d.chain("salicru-hid").unwrap().into_iter().last().unwrap();
    assert_eq!(p.variables["ups.mfr"]["value"], json!("Salicru"));
    // The flags that decide a shutdown stay generic-pdc's.
    for flag in ["on_line", "on_battery", "low_battery", "shutdown_imminent"] {
        assert!(!p.status_flags.contains_key(flag), "{flag}");
    }
    for var in [
        "battery.charge",
        "battery.runtime",
        "battery.voltage",
        "input.voltage",
        "output.voltage",
    ] {
        assert!(!p.variables.contains_key(var), "{var}");
    }
    assert!(chain_patches(&d, "salicru-hid").is_empty());
}

const CYBER_ENERGY_MODELS: [(&str, &str); 3] = [
    ("Innova TBE 2000", "innova-tbe-2000"),
    (
        "Smart Power Pro II Euro 1200",
        "ippon-smart-power-pro-ii-1200",
    ),
    ("1000", "salicru-sps-1000-home-plus"),
];

#[test]
fn cyber_energy_models_need_vid_pid_and_product() {
    let d = db();
    let mfr = ("manufacturer", "UPS Manufacturer");
    for (product, want) in CYBER_ENERGY_MODELS {
        let i = id(0x0483, 0xa430, &[mfr, ("product", product)]);
        assert_eq!(pick(&d, i), (want.into(), How::Matched), "{product}");
        // The product string alone with the VID:PID is enough.
        let i = id(0x0483, 0xa430, &[("product", product)]);
        assert_eq!(pick(&d, i).0, want, "{product}");
        // The same string on another PID of the shared chip vendor id.
        for pid in [0xa113, 0x5740] {
            let i = id(0x0483, pid, &[mfr, ("product", product)]);
            assert_eq!(pick(&d, i).0, "generic-pdc", "{product} {pid:04x}");
        }
    }
    // An unknown product, or none: the family is abstract, generic-pdc.
    for i in [
        id(0x0483, 0xa430, &[mfr, ("product", "Other 1500")]),
        id(0x0483, 0xa430, &[mfr]),
        id(0x0483, 0xa430, &[]),
    ] {
        assert_eq!(pick(&d, i), ("generic-pdc".into(), How::Generic));
    }
}

#[test]
fn cyber_energy_takes_the_cyberpower_paths_without_its_patches() {
    let d = db();
    assert!(chain_patches(&d, "cyberpower-hid").len() >= 8);
    for (_, model) in CYBER_ENERGY_MODELS {
        assert!(chain_patches(&d, model).is_empty(), "{model}");
        let chain: Vec<_> = d
            .chain(model)
            .unwrap()
            .into_iter()
            .map(|p| p.id.clone())
            .collect();
        assert_eq!(
            chain,
            ["generic-pdc", "cyberpower-hid", "cyber-energy-hid", model].map(String::from)
        );
        let p = d.chain(model).unwrap().into_iter().last().unwrap();
        assert!(
            p.variables.is_empty() && p.status_flags.is_empty(),
            "{model}"
        );
        assert!(p.driver_data.is_none(), "{model}");
    }
    let p = d
        .chain("cyber-energy-hid")
        .unwrap()
        .into_iter()
        .last()
        .unwrap();
    assert!(p.is_abstract);
    assert_eq!(
        p.variables["input.voltage.nominal"]["valid"],
        json!({"min": 100, "max": 480})
    );
    assert!(p.status_flags.is_empty());
}

#[test]
fn ever_hid_covers_ffff_and_not_the_shared_chip_id() {
    let d = db();
    for pid in [0x0000, 0xffff] {
        let i = id(0x2e51, pid, &[("manufacturer", "EVER")]);
        assert_eq!(pick(&d, i), ("ever-hid".into(), How::Matched), "{pid:04x}");
    }
    // 0001 sends tenths where it declares volts: no profile yet.
    assert_eq!(pick(&d, id(0x2e51, 0x0001, &[])).0, "generic-pdc");
    // 0483:a113 has no known strings to match on.
    assert_eq!(
        pick(&d, id(0x0483, 0xa113, &[("manufacturer", "EVER")])).0,
        "generic-pdc"
    );
}

/// Profile `id`'s chain evaluated on raw fields given as path and value
/// (the driver's scaled value equals the logical one here).
fn eval(d: &ProfileDb, id: &str, fields: &[(&str, f64)]) -> rupsd_types::CanonicalSnapshot {
    use rupsd_model::registry::Registry;
    use rupsd_model::variables::{Layer, Pipeline};
    use rupsd_types::{BootTime, FieldPath, RawField, RawSnapshot, RawValue};
    let layers: Vec<Layer> = d
        .chain(id)
        .unwrap()
        .into_iter()
        .map(Layer::from_profile)
        .collect();
    let pipe = Pipeline::load(&layers, Registry::builtin(), None).unwrap();
    let at = BootTime(std::time::Duration::from_secs(1));
    let raw = RawSnapshot {
        fields: fields
            .iter()
            .map(|(p, v)| {
                let field = RawField {
                    value: RawValue::Int(*v as i64),
                    scaled: Some(*v),
                    out_of_range: false,
                    read_at: at,
                };
                (FieldPath((*p).to_owned()), field)
            })
            .collect(),
    };
    pipe.evaluate(&raw, "hid", at)
}

fn num(s: &rupsd_types::CanonicalSnapshot, k: &str) -> Option<f64> {
    use rupsd_types::Scalar;
    s.values.get(k).map(|v| match &v.v {
        Scalar::Int(i) => *i as f64,
        Scalar::Float(f) => *f,
        other => panic!("{k}: {other:?}"),
    })
}

/// A standard layout on 2e51:ffff reads under ever-hid what generic-pdc
/// reads.
#[test]
fn ever_hid_keeps_generic_paths_on_a_standard_layout() {
    let d = db();
    let fields = [
        ("UPS.Input.Voltage", 229.0),
        ("UPS.Input.Frequency", 50.0),
        ("UPS.Input.LowVoltageTransfer", 170.0),
        ("UPS.Input.HighVoltageTransfer", 280.0),
        ("UPS.Input.ConfigVoltage", 230.0),
        ("UPS.Input.ConfigFrequency", 50.0),
        ("UPS.Output.ConfigVoltage", 230.0),
        ("UPS.Output.ConfigFrequency", 50.0),
        ("UPS.Flow.[4].ConfigApparentPower", 1500.0),
        ("UPS.PowerConverter.ConfigActivePower", 900.0),
    ];
    let names = [
        "input.voltage",
        "input.frequency",
        "input.transfer.low",
        "input.transfer.high",
        "input.voltage.nominal",
        "input.frequency.nominal",
        "output.voltage.nominal",
        "output.frequency.nominal",
        "ups.power.nominal",
        "ups.realpower.nominal",
    ];
    let generic = eval(&d, "generic-pdc", &fields);
    let ever = eval(&d, "ever-hid", &fields);
    for (k, (_, v)) in names.iter().zip(fields) {
        assert_eq!(num(&generic, k), Some(v), "generic {k}");
        assert_eq!(num(&ever, k), Some(v), "ever {k}");
    }
    // The indexed PowerConverter and Flow paths too.
    let fields = [
        ("UPS.PowerConverter.Input.[1].Voltage", 231.0),
        ("UPS.Flow.[1].ConfigVoltage", 230.0),
        ("UPS.Flow.[4].ConfigActivePower", 600.0),
    ];
    let ever = eval(&d, "ever-hid", &fields);
    assert_eq!(num(&ever, "input.voltage"), Some(231.0));
    assert_eq!(num(&ever, "input.voltage.nominal"), Some(230.0));
    assert_eq!(num(&ever, "ups.realpower.nominal"), Some(600.0));
}

#[test]
fn cyber_energy_input_nominal_of_zero_is_no_value() {
    let d = db();
    for (_, model) in CYBER_ENERGY_MODELS {
        let s = eval(&d, model, &[("UPS.Input.ConfigVoltage", 0.0)]);
        assert_eq!(num(&s, "input.voltage.nominal"), None, "{model}");
        let s = eval(&d, model, &[("UPS.Input.ConfigVoltage", 230.0)]);
        assert_eq!(num(&s, "input.voltage.nominal"), Some(230.0), "{model}");
    }
    // generic-pdc reads the 0.
    let s = eval(&d, "generic-pdc", &[("UPS.Input.ConfigVoltage", 0.0)]);
    assert_eq!(num(&s, "input.voltage.nominal"), Some(0.0));
}

#[test]
fn salicru_reads_output_first_and_falls_back_to_generic_paths() {
    let d = db();
    let s = eval(
        &d,
        "salicru-hid",
        &[
            ("UPS.Output.PercentLoad", 20.0),
            ("UPS.PowerSummary.PercentLoad", 7.0),
            ("UPS.Output.ConfigActivePower", 1400.0),
        ],
    );
    assert_eq!(num(&s, "ups.load"), Some(20.0));
    assert_eq!(num(&s, "ups.realpower.nominal"), Some(1400.0));
    // No UPS.Output: generic-pdc's paths.
    let fields = [
        ("UPS.PowerSummary.PercentLoad", 21.0),
        ("UPS.Flow.[4].ConfigActivePower", 1800.0),
    ];
    let s = eval(&d, "salicru-hid", &fields);
    let g = eval(&d, "generic-pdc", &fields);
    for k in ["ups.load", "ups.realpower.nominal"] {
        assert_eq!(num(&s, k), num(&g, k), "{k}");
    }
    assert_eq!(num(&s, "ups.load"), Some(21.0));
    let fields = [("UPS.PowerConverter.PercentLoad", 9.0)];
    assert_eq!(
        num(&eval(&d, "salicru-hid", &fields), "ups.load"),
        Some(9.0)
    );
}
