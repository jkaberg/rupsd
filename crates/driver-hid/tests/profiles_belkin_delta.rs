//! The Belkin (050d) and Delta (05dd:041b) profiles: each loads, selects
//! for its identity and nothing else, and maps the paths it is meant to.
//! The mappings are checked through the variables pipeline on raw field
//! values as these units report them.

use std::collections::BTreeMap;
use std::time::Duration;

use rupsd_driver_hid::patch;
use rupsd_driver_hid::profiles::{EMBEDDED, HidIdentity, HidMatcher, driver_spec};
use rupsd_model::profile_db::{How, Origin, ProfileDb, select};
use rupsd_model::registry::Registry;
use rupsd_model::variables::{Layer, Pipeline};
use rupsd_types::{
    BootTime, CanonicalSnapshot, FieldPath, Flag, RawField, RawSnapshot, RawValue, Scalar,
};

const IDS: &[&str] = &["belkin-hid", "belkin-f6c550", "delta-hid"];

const BELKIN_PIDS: &[u16] = &[
    0x0375, 0x0750, 0x0751, 0x0900, 0x0910, 0x0912, 0x0980, 0x0f51, 0x1100,
];

fn db() -> ProfileDb {
    let src: Vec<_> = EMBEDDED
        .iter()
        .map(|(n, t)| (Origin::Embedded, *n, *t))
        .collect();
    ProfileDb::new(&[driver_spec()], &src)
}

fn pick(d: &ProfileDb, vid: u16, pid: u16) -> (String, How) {
    let i = HidIdentity::new(vid, pid, None, BTreeMap::new(), &[0x05, 0x84]);
    let s = select(d, &HidMatcher::new(i), None);
    assert!(s.error.is_none(), "{vid:04x}:{pid:04x}: {:?}", s.error);
    (s.profile.unwrap().id.clone(), s.how)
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

fn raw(fields: &[(&str, f64)]) -> RawSnapshot {
    RawSnapshot {
        fields: fields
            .iter()
            .map(|(p, v)| {
                let value = if v.fract() == 0.0 {
                    RawValue::Int(*v as i64)
                } else {
                    RawValue::Float(*v)
                };
                let f = RawField {
                    value,
                    scaled: Some(*v),
                    out_of_range: false,
                    read_at: BootTime(Duration::from_secs(1)),
                };
                (FieldPath((*p).to_owned()), f)
            })
            .collect(),
    }
}

fn eval(d: &ProfileDb, id: &str, fields: &[(&str, f64)]) -> CanonicalSnapshot {
    pipeline(d, id).evaluate(&raw(fields), "hid", BootTime(Duration::from_secs(1)))
}

fn number(s: &CanonicalSnapshot, k: &str) -> Option<f64> {
    s.values.get(k).map(|v| match &v.v {
        Scalar::Int(i) => *i as f64,
        Scalar::Float(f) => *f,
        other => panic!("{k}: {other:?}"),
    })
}

fn text(s: &CanonicalSnapshot, k: &str) -> Option<String> {
    s.values.get(k).map(|v| match &v.v {
        Scalar::Text(t) => t.to_string(),
        other => panic!("{k}: {other:?}"),
    })
}

fn close(s: &CanonicalSnapshot, k: &str, want: f64) {
    let got = number(s, k).unwrap_or_else(|| panic!("{k}: no value"));
    assert!((got - want).abs() < 1e-6, "{k}: {got} != {want}");
}

fn has(s: &CanonicalSnapshot, f: Flag) -> bool {
    assert!(!s.status.unknown.contains(f), "{f:?} unknown");
    s.status.flags.contains(f)
}

#[test]
fn the_profiles_load_without_patches() {
    let d = db();
    assert!(d.warnings().is_empty(), "{:?}", d.warnings());
    for id in IDS {
        let p = d.profile(id).unwrap_or_else(|| panic!("{id} missing"));
        assert!(!p.is_abstract, "{id}");
        pipeline(&d, id);
        let chain = d.chain(id).unwrap();
        let patches =
            patch::from_driver_data(chain.iter().filter_map(|p| p.driver_data.as_ref())).unwrap();
        assert!(patches.is_empty(), "{id}: {patches:?}");
        assert!(p.host.kernel_driver.is_none(), "{id}");
    }
    assert_eq!(
        d.profile("belkin-f6c550").unwrap().extends.as_deref(),
        Some("belkin-hid")
    );
}

#[test]
fn each_identity_selects_its_profile() {
    let d = db();
    for &pid in BELKIN_PIDS {
        assert_eq!(pick(&d, 0x050d, pid), ("belkin-hid".into(), How::Matched));
    }
    assert_eq!(
        pick(&d, 0x050d, 0x0551),
        ("belkin-f6c550".into(), How::Matched)
    );
    assert_eq!(pick(&d, 0x05dd, 0x041b), ("delta-hid".into(), How::Matched));
    // Neighbours stay where they were.
    assert_eq!(pick(&d, 0x050d, 0x0001).0, "generic-pdc");
    assert_ne!(pick(&d, 0x05dd, 0xa011).0, "delta-hid");
    assert_eq!(pick(&d, 0x4234, 0x0002).0, "generic-pdc");
}

/// An F6C800-class unit on mains: the vendor page holds the figures, the
/// standard PowerSummary fields beside them do not (capacity 0 at 75 %,
/// voltage 2 on a 24 V pack, a fixed runtime).
fn belkin_mains() -> Vec<(&'static str, f64)> {
    vec![
        ("UPS.0086:0010.0086:0039", 75.0),
        ("UPS.0086:0010.0086:0030", 261.0),
        ("UPS.0086:0026.0086:0044", 24.0),
        ("UPS.0086:0026.0086:0040", 120.0),
        ("UPS.0086:0026.0086:0042", 60.0),
        ("UPS.0086:0026.0086:0043", 800.0),
        ("UPS.0086:0026.0086:0053", 90.0),
        ("UPS.0086:0026.0086:0054", 136.0),
        ("UPS.0086:002a.0086:001a.0086:0030", 1174.0),
        ("UPS.0086:002a.0086:001a.0086:0032", 599.0),
        ("UPS.0086:002a.0086:001c.0086:0030", 1181.0),
        ("UPS.0086:002a.0086:001c.0086:0032", 599.0),
        ("UPS.0086:002a.0086:001c.0086:0035", 0.0),
        ("UPS.0086:0029.0086:007c", 0x41 as f64),
        ("UPS.0086:0027.0086:005a", 2.0),
        ("UPS.0086:0027.0086:0058", 1.0),
        ("UPS.0086:0028.0086:0021", 0x8000 as f64),
        ("UPS.0086:0028.0086:0022", 0x10 as f64),
        ("UPS.PowerSummary.RemainingCapacity", 0.0),
        ("UPS.PowerSummary.Voltage", 2.0),
        ("UPS.PowerSummary.ConfigVoltage", 1.0),
        ("UPS.PowerSummary.RunTimeToEmpty", 210.0),
        ("UPS.PowerSummary.RemainingCapacityLimit", 30.0),
    ]
}

fn with(mut f: Vec<(&'static str, f64)>, path: &str, v: f64) -> Vec<(&'static str, f64)> {
    let slot = f.iter_mut().find(|(p, _)| *p == path).unwrap();
    slot.1 = v;
    f
}

#[test]
fn belkin_reads_the_vendor_page() {
    let d = db();
    let s = eval(&d, "belkin-hid", &belkin_mains());
    close(&s, "battery.charge", 75.0);
    close(&s, "battery.charge.low", 30.0);
    close(&s, "battery.voltage", 26.1);
    close(&s, "battery.voltage.nominal", 24.0);
    close(&s, "input.voltage", 117.4);
    close(&s, "input.voltage.nominal", 120.0);
    close(&s, "input.frequency", 59.9);
    close(&s, "input.frequency.nominal", 60.0);
    close(&s, "input.transfer.low", 90.0);
    close(&s, "input.transfer.high", 136.0);
    close(&s, "output.voltage", 118.1);
    close(&s, "output.frequency", 59.9);
    close(&s, "ups.load", 0.0);
    close(&s, "ups.power.nominal", 800.0);
    assert_eq!(text(&s, "ups.type").as_deref(), Some("offline"));
    assert_eq!(text(&s, "ups.beeper.status").as_deref(), Some("enabled"));
    assert_eq!(text(&s, "ups.test.result").as_deref(), Some("passed"));
    // The fixed runtime figure is not an estimate.
    assert_eq!(number(&s, "battery.runtime"), None);
    assert!(has(&s, Flag::OnLine));
    assert!(!has(&s, Flag::OnBattery));
    assert!(has(&s, Flag::Charging));
    assert!(!has(&s, Flag::Discharging));
    assert!(!has(&s, Flag::LowBattery));
    assert!(!has(&s, Flag::ReplaceBattery));
    assert!(!has(&s, Flag::Overload));
    assert!(!has(&s, Flag::InternalFailure));
}

#[test]
fn belkin_status_words_drive_the_flags() {
    let d = db();
    let power = "UPS.0086:0028.0086:0021";
    let battery = "UPS.0086:0028.0086:0022";
    // Mains failed, discharging, low.
    let f = with(belkin_mains(), power, 0x8001 as f64);
    let f = with(f, battery, (0x20 | 0x04) as f64);
    let s = eval(&d, "belkin-hid", &f);
    assert!(!has(&s, Flag::OnLine));
    assert!(has(&s, Flag::OnBattery));
    assert!(has(&s, Flag::Discharging));
    assert!(!has(&s, Flag::Charging));
    assert!(has(&s, Flag::LowBattery));
    // Overload and replace battery.
    let f = with(belkin_mains(), power, 0x8010 as f64);
    let f = with(f, battery, 0x90 as f64);
    let s = eval(&d, "belkin-hid", &f);
    assert!(has(&s, Flag::OnLine));
    assert!(has(&s, Flag::Overload));
    assert!(has(&s, Flag::ReplaceBattery));
    assert!(!has(&s, Flag::InternalFailure));
    // A UPS fault.
    let f = with(belkin_mains(), power, 0x8080 as f64);
    assert!(has(&eval(&d, "belkin-hid", &f), Flag::InternalFailure));
}

/// Without the vendor status words, the standard PowerSummary bits are
/// read; their low-capacity bit outside PresentStatus is not.
#[test]
fn belkin_falls_back_to_the_standard_bits() {
    let d = db();
    let f = [
        ("UPS.PowerSummary.ACPresent", 0.0),
        ("UPS.PowerSummary.Charging", 0.0),
        ("UPS.PowerSummary.Discharging", 1.0),
        ("UPS.PowerSummary.BelowRemainingCapacityLimit", 1.0),
    ];
    let s = eval(&d, "belkin-hid", &f);
    assert!(has(&s, Flag::OnBattery));
    assert!(!has(&s, Flag::OnLine));
    assert!(has(&s, Flag::Discharging));
    assert!(s.status.unknown.contains(Flag::LowBattery));
}

#[test]
fn belkin_commands_write_the_vendor_controls() {
    use rupsd_types::command::ReadBack;
    let d = db();
    let p = d.profile("belkin-hid").unwrap();
    let cmds = p.command_mappings();
    let get = |n: &str| {
        cmds.iter()
            .find(|c| c.name == n)
            .unwrap_or_else(|| panic!("{n}"))
    };
    for (n, v) in [
        ("beeper.enable", 2),
        ("beeper.disable", 1),
        ("beeper.mute", 3),
    ] {
        assert_eq!(
            get(n).write,
            [
                "UPS.0086:0027.0086:005a",
                "UPS.PowerSummary.AudibleAlarmControl",
                "UPS.AudibleAlarmControl"
            ],
            "{n}"
        );
        assert_eq!(get(n).value, v, "{n}");
    }
    assert_eq!(get("beeper.mute").readback, ReadBack::Accept(vec![3, 2]));
    for n in ["test.battery.start.quick", "test.battery.stop"] {
        assert_eq!(
            get(n).write,
            [
                "UPS.0086:0027.0086:0058",
                "UPS.BatterySystem.Battery.Test",
                "UPS.Battery.Test"
            ],
            "{n}"
        );
    }
    assert_eq!(get("test.battery.start.quick").value, 1);
    assert_eq!(get("test.battery.stop").value, 3);
    assert_eq!(
        get("test.battery.stop").readback,
        ReadBack::Accept(vec![4, 0, 6, 1, 2, 3])
    );
}

/// The F6C550-AVR keeps its pack voltage in PowerSummary.Voltage, in
/// tenths, and has no battery voltage on the vendor page.
#[test]
fn f6c550_reads_the_pack_voltage_in_tenths() {
    let d = db();
    let f = [
        ("UPS.0086:0010.0086:0039", 100.0),
        ("UPS.0086:0026.0086:0044", 12.0),
        ("UPS.0086:002a.0086:001a.0086:0030", 1188.0),
        ("UPS.0086:002a.0086:001c.0086:0035", 43.0),
        ("UPS.0086:0026.0086:0043", 550.0),
        ("UPS.0086:0029.0086:007c", 1.0),
        ("UPS.0086:0028.0086:0021", 0xc000 as f64),
        ("UPS.0086:0028.0086:0022", 0x10 as f64),
        ("UPS.PowerSummary.Voltage", 136.0),
        ("UPS.PowerSummary.ConfigVoltage", 12.0),
        ("UPS.PowerSummary.RunTimeToEmpty", 120.0),
        ("UPS.PowerSummary.ACPresent", 1.0),
        ("UPS.PowerSummary.Charging", 1.0),
    ];
    let s = eval(&d, "belkin-f6c550", &f);
    close(&s, "battery.voltage", 13.6);
    close(&s, "battery.voltage.nominal", 12.0);
    close(&s, "battery.charge", 100.0);
    close(&s, "input.voltage", 118.8);
    close(&s, "ups.load", 43.0);
    close(&s, "ups.power.nominal", 550.0);
    assert_eq!(number(&s, "battery.runtime"), None);
    assert_eq!(text(&s, "ups.type").as_deref(), Some("offline"));
    assert!(has(&s, Flag::OnLine));
    assert!(has(&s, Flag::Charging));
    // A read past 20 V in tenths is no value; the family does not scale
    // PowerSummary.Voltage at all.
    let over: Vec<_> = f
        .iter()
        .map(|&(p, v)| {
            (
                p,
                if p == "UPS.PowerSummary.Voltage" {
                    250.0
                } else {
                    v
                },
            )
        })
        .collect();
    assert_eq!(
        number(&eval(&d, "belkin-f6c550", &over), "battery.voltage"),
        None
    );
    // The family reads it as generic-pdc does, whole volts.
    close(&eval(&d, "belkin-hid", &f), "battery.voltage", 136.0);
}

/// A Delta RT 3 kVA on mains.
fn delta_mains() -> Vec<(&'static str, f64)> {
    vec![
        ("UPS.PowerSummary.Input.Voltage", 228.0),
        ("UPS.PowerSummary.Input.ConfigVoltage", 230.0),
        ("UPS.PowerConverter.Input.Frequency", 50.0),
        ("UPS.PowerConverter.Output.LowVoltageTransfer", 100.0),
        ("UPS.PowerConverter.Output.HighVoltageTransfer", 280.0),
        ("UPS.PowerConverter.Output.Voltage", 230.0),
        ("UPS.PowerConverter.Output.Frequency", 50.0),
        ("UPS.Flow.ConfigVoltage", 230.0),
        ("UPS.Flow.ConfigFrequency", 50.0),
        ("UPS.Flow.ConfigApparentPower", 3000.0),
        ("UPS.BatterySystem.Battery.Voltage", 81.9),
        ("UPS.BatterySystem.Battery.ConfigVoltage", 72.0),
        ("UPS.BatterySystem.Temperature", 300.15),
        ("UPS.BatterySystem.Test", 1.0),
        ("UPS.OutletSystem.Outlet.PercentLoad", 12.0),
        ("UPS.OutletSystem.Outlet.ActivePower", 342.0),
        ("UPS.OutletSystem.Outlet.DelayBeforeShutdown", -1.0),
        ("UPS.OutletSystem.Outlet.DelayBeforeStartup", 0.0),
        ("UPS.PowerSummary.RemainingCapacity", 100.0),
        ("UPS.PowerSummary.RunTimeToEmpty", 3861.0),
        ("UPS.PowerSummary.PresentStatus.ACPresent", 1.0),
        ("UPS.PowerSummary.PresentStatus.Charging", 0.0),
        ("UPS.PowerSummary.PresentStatus.Discharging", 0.0),
        (
            "UPS.PowerSummary.PresentStatus.BelowRemainingCapacityLimit",
            0.0,
        ),
        ("UPS.PowerConverter.PresentStatus.Boost", 0.0),
        ("UPS.PowerConverter.PresentStatus.Buck", 1.0),
        ("UPS.PowerConverter.PresentStatus.Overload", 0.0),
        ("UPS.PowerConverter.PresentStatus.InternalFailure", 0.0),
    ]
}

#[test]
fn delta_reads_where_generic_does_not_look() {
    let d = db();
    let s = eval(&d, "delta-hid", &delta_mains());
    close(&s, "input.voltage", 228.0);
    close(&s, "input.voltage.nominal", 230.0);
    close(&s, "input.frequency", 50.0);
    close(&s, "input.transfer.low", 100.0);
    close(&s, "input.transfer.high", 280.0);
    close(&s, "output.voltage", 230.0);
    close(&s, "output.voltage.nominal", 230.0);
    close(&s, "output.frequency.nominal", 50.0);
    close(&s, "ups.power.nominal", 3000.0);
    close(&s, "battery.voltage", 81.9);
    close(&s, "battery.voltage.nominal", 72.0);
    close(&s, "battery.temperature", 27.0);
    close(&s, "ups.load", 12.0);
    close(&s, "ups.realpower", 342.0);
    close(&s, "battery.charge", 100.0);
    close(&s, "battery.runtime", 3861.0);
    close(&s, "ups.timer.start", 0.0);
    assert_eq!(number(&s, "ups.timer.shutdown"), None);
    assert_eq!(text(&s, "ups.test.result").as_deref(), Some("passed"));
    assert!(has(&s, Flag::OnLine));
    assert!(!has(&s, Flag::OnBattery));
    assert!(has(&s, Flag::Buck));
    assert!(!has(&s, Flag::Boost));
    assert!(!has(&s, Flag::Overload));
    assert!(!has(&s, Flag::InternalFailure));
    // generic-pdc on the same fields: none of the moved values, and no
    // status the profile reads differently.
    let g = eval(&d, "generic-pdc", &delta_mains());
    for k in [
        "input.voltage",
        "battery.voltage",
        "ups.load",
        "ups.power.nominal",
    ] {
        assert_eq!(number(&g, k), None, "{k}");
    }
    for f in [
        Flag::OnLine,
        Flag::OnBattery,
        Flag::Charging,
        Flag::LowBattery,
    ] {
        assert_eq!(
            g.status.flags.contains(f),
            s.status.flags.contains(f),
            "{f:?}"
        );
    }
}

#[test]
fn delta_commands_reach_the_battery_system_test() {
    let d = db();
    let p = d.profile("delta-hid").unwrap();
    let cmds = p.command_mappings();
    for n in ["test.battery.start.quick", "test.battery.stop"] {
        let c = cmds.iter().find(|c| c.name == n).unwrap();
        assert_eq!(
            c.write.last().map(String::as_str),
            Some("UPS.BatterySystem.Test")
        );
        assert_eq!(
            c.write.first().map(String::as_str),
            Some("UPS.BatterySystem.Battery.Test")
        );
    }
}

/// A model without the vendor fields reads what generic-pdc reads: every
/// standard path stays a fallback after the vendor one.
#[test]
fn belkin_without_vendor_fields_reads_as_generic() {
    let d = db();
    let f = [
        ("UPS.PowerSummary.RemainingCapacity", 64.0),
        ("UPS.PowerSummary.Voltage", 13.5),
        ("UPS.PowerSummary.ConfigVoltage", 12.0),
        ("UPS.Input.Voltage", 230.0),
        ("UPS.Input.ConfigVoltage", 230.0),
        ("UPS.Input.Frequency", 50.0),
        ("UPS.Input.LowVoltageTransfer", 170.0),
        ("UPS.Input.HighVoltageTransfer", 280.0),
        ("UPS.Output.Voltage", 229.0),
        ("UPS.Output.Frequency", 50.0),
        ("UPS.PowerSummary.PercentLoad", 20.0),
        ("UPS.Flow.[4].ConfigApparentPower", 1000.0),
        ("UPS.PowerSummary.AudibleAlarmControl", 2.0),
        ("UPS.Battery.Test", 6.0),
        ("UPS.PowerSummary.PresentStatus.ACPresent", 1.0),
        ("UPS.PowerSummary.PresentStatus.InternalFailure", 0.0),
    ];
    let s = eval(&d, "belkin-hid", &f);
    let g = eval(&d, "generic-pdc", &f);
    for k in [
        "battery.charge",
        "battery.voltage",
        "battery.voltage.nominal",
        "input.voltage",
        "input.voltage.nominal",
        "input.frequency",
        "input.transfer.low",
        "input.transfer.high",
        "output.voltage",
        "output.frequency",
        "ups.load",
        "ups.power.nominal",
    ] {
        let want = number(&g, k).unwrap_or_else(|| panic!("{k}: generic"));
        close(&s, k, want);
    }
    close(&s, "battery.charge", 64.0);
    assert_eq!(text(&s, "ups.beeper.status").as_deref(), Some("enabled"));
    assert_eq!(text(&s, "ups.test.result").as_deref(), Some("not_run"));
    assert!(has(&s, Flag::OnLine));
    assert!(!has(&s, Flag::InternalFailure));
}
