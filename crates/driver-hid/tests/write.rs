//! The write path: encoder table, then the five commands against
//! the real PowerWalker descriptor on a fake transport. No device is opened.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use rupsd_driver_hid::codec::{CodecError, extract_raw};
use rupsd_driver_hid::descriptor::{Field, ReportDescriptor, ReportKind, Usage, parse};
use rupsd_driver_hid::fake::{FakeTransport, Written};
use rupsd_driver_hid::fixture::HidFixture;
use rupsd_driver_hid::profiles::{EMBEDDED, driver_spec};
use rupsd_driver_hid::replay::TransportError;
use rupsd_driver_hid::transport::{Paced, PacedConfig};
use rupsd_driver_hid::write::{Offered, Value, WriteError, encode_field, offered, write_command};
use rupsd_model::profile::{COMMAND_NAMES, CommandMapping, ReadBack};
use rupsd_model::profile_db::{Origin, ProfileDb};

const ROOT: &str = env!("CARGO_MANIFEST_DIR");

fn field(report_id: u8, offset: u32, size: u32, lmin: i64, lmax: i64) -> Field {
    Field {
        kind: ReportKind::Feature,
        report_id,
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
        flags: 2,
        collections: Vec::new(),
    }
}

#[test]
fn encoder_table() {
    // (field, current report, raw value, expected report)
    let cases: Vec<(Field, Vec<u8>, i64, Vec<u8>)> = vec![
        (field(0, 0, 1, 0, 1), vec![0x00], 1, vec![0x01]),
        (field(0, 7, 1, 0, 1), vec![0x00], 1, vec![0x80]),
        (field(0, 7, 1, 0, 1), vec![0xff], 0, vec![0x7f]),
        // shared byte: only the target nibble changes
        (field(0, 4, 4, 0, 15), vec![0x0f], 0xa, vec![0xaf]),
        (field(0, 0, 4, 0, 15), vec![0xf0], 0x3, vec![0xf3]),
        (
            field(0, 8, 8, 0, 255),
            vec![0x11, 0x00],
            255,
            vec![0x11, 0xff],
        ),
        // spans a byte boundary, offset 3, 12 bits
        (
            field(0, 3, 12, 0, 0xfff),
            vec![0, 0, 0],
            0xabc,
            vec![0xe0, 0x55, 0x00],
        ),
        (
            field(0, 0, 16, 0, 0xffff),
            vec![0, 0],
            0x1234,
            vec![0x34, 0x12],
        ),
        (
            field(0, 0, 32, 0, 0xffff_ffff),
            vec![0; 4],
            0xdead_beef,
            vec![0xef, 0xbe, 0xad, 0xde],
        ),
        // signed
        (field(0, 0, 8, -128, 127), vec![0x00], -1, vec![0xff]),
        (field(0, 0, 8, -128, 127), vec![0x00], -128, vec![0x80]),
        (field(0, 2, 4, -8, 7), vec![0xff], -3, vec![0xf7]),
        (
            field(0, 0, 32, i64::from(i32::MIN), i64::from(i32::MAX)),
            vec![0; 4],
            -2,
            vec![0xfe, 0xff, 0xff, 0xff],
        ),
        // with a report id byte: the id stays, offset counts after it
        (field(7, 0, 8, 0, 255), vec![7, 0], 5, vec![7, 5]),
        (field(7, 8, 8, 0, 255), vec![7, 1, 0], 9, vec![7, 1, 9]),
    ];
    for (f, cur, raw, want) in cases {
        let got = encode_field(&f, &cur, Value::Raw(raw)).unwrap();
        assert_eq!(got, want, "{f:?} raw {raw}");
    }
}

#[test]
fn encoder_every_size_keeps_neighbours() {
    for size in 1..=32u32 {
        let offset = size % 8;
        let lmax = if size == 32 {
            0xffff_ffff
        } else {
            (1i64 << size) - 1
        };
        let f = field(0, offset, size, 0, lmax);
        let bytes = usize::try_from((offset + size).div_ceil(8)).unwrap();
        for fill in [0x00u8, 0xff] {
            let cur = vec![fill; bytes];
            for raw in [0, 1, lmax, lmax / 2] {
                let out = encode_field(&f, &cur, Value::Raw(raw)).unwrap();
                assert_eq!(extract_raw(&f, &out).unwrap(), raw, "size {size}");
                // bits outside the field are untouched
                let mut masked_in = cur.clone();
                let mut masked_out = out.clone();
                for i in 0..size {
                    let pos = offset + i;
                    let (b, bit) = (usize::try_from(pos / 8).unwrap(), pos % 8);
                    masked_in[b] &= !(1 << bit);
                    masked_out[b] &= !(1 << bit);
                }
                assert_eq!(masked_in, masked_out, "size {size} fill {fill:#x}");
            }
        }
    }
}

#[test]
fn encoder_refuses_out_of_range_and_bad_widths() {
    let f = field(0, 0, 8, 0, 5);
    for raw in [6, 255, -1, 300] {
        let e = encode_field(&f, &[0], Value::Raw(raw)).unwrap_err();
        assert!(
            matches!(e, WriteError::Encode(CodecError::OutOfRange { .. })),
            "{raw}: {e:?}"
        );
    }
    let s = field(0, 0, 8, -10, 10);
    assert!(encode_field(&s, &[0], Value::Raw(11)).is_err());
    assert!(encode_field(&s, &[0], Value::Raw(-11)).is_err());
    // too wide, too short
    assert!(encode_field(&field(0, 0, 33, 0, 1), &[0; 5], Value::Raw(1)).is_err());
    assert!(encode_field(&field(0, 0, 16, 0, 0xffff), &[0], Value::Raw(1)).is_err());
    // report id mismatch
    assert!(encode_field(&field(7, 0, 8, 0, 255), &[8, 0], Value::Raw(1)).is_err());
}

#[test]
fn encoder_applies_the_unit_exponent() {
    let mut f = field(0, 0, 16, 0, 1000);
    f.unit_exponent = -1;
    assert_eq!(
        encode_field(&f, &[0, 0], Value::Si(25.0)).unwrap(),
        vec![250, 0]
    );
    f.unit_exponent = 1;
    assert_eq!(
        encode_field(&f, &[0, 0], Value::Si(250.0)).unwrap(),
        vec![25, 0]
    );
    // not a whole raw step, and out of range
    assert!(encode_field(&f, &[0, 0], Value::Si(251.0)).is_err());
    assert!(encode_field(&f, &[0, 0], Value::Si(1e6)).is_err());
}

// --- the five commands on the PowerWalker descriptor ---------------------

fn fixture() -> HidFixture {
    let t = std::fs::read_to_string(format!(
        "{ROOT}/../../fixtures/powerwalker/06da-ffff-vi-1200-shl/replay.dump"
    ))
    .unwrap();
    HidFixture::parse(&t).unwrap()
}

fn db() -> ProfileDb {
    let src: Vec<_> = EMBEDDED
        .iter()
        .map(|(n, t)| (Origin::Embedded, *n, *t))
        .collect();
    ProfileDb::new(&[driver_spec()], &src)
}

fn rig() -> (ReportDescriptor, FakeTransport) {
    let fx = fixture();
    let desc = parse(&fx.descriptor).unwrap();
    (desc, FakeTransport::new(fx.descriptor, fx.feature))
}

fn mappings(profile: &str) -> Vec<CommandMapping> {
    let d = db();
    assert!(d.errors().is_empty(), "{:?}", d.errors());
    d.effective_commands(profile).unwrap()
}

fn w(id: u8, data: &[u8]) -> Written {
    Written {
        kind: ReportKind::Feature,
        id,
        data: data.to_vec(),
    }
}

#[tokio::test]
async fn five_commands_write_exact_bytes() {
    for profile in ["powerwalker-vi-1200-shl", "generic-pdc"] {
        let m = mappings(profile);
        let want: [(&str, Written); 5] = [
            ("beeper.enable", w(0x13, &[0x13, 0x02])),
            ("beeper.disable", w(0x13, &[0x13, 0x01])),
            ("beeper.mute", w(0x13, &[0x13, 0x03])),
            ("test.battery.start.quick", w(0x24, &[0x24, 0x01])),
            ("test.battery.stop", w(0x24, &[0x24, 0x03])),
        ];
        assert_eq!(
            want.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
            COMMAND_NAMES
        );
        for (name, expect) in want {
            let (desc, t) = rig();
            // the read-back sees the device's own answer; make it match
            write_command(&desc, &t, &m, name)
                .await
                .unwrap_or_else(|e| {
                    // test commands: the device may report a state, not the
                    // written value; here the fake applies writes verbatim
                    panic!("{profile} {name}: {e}")
                });
            assert_eq!(t.writes(), vec![expect], "{profile} {name}");
        }
    }
}

#[tokio::test]
async fn offered_lists_the_names_the_descriptor_carries() {
    let (desc, _) = rig();
    for profile in ["powerwalker-vi-1200-shl", "generic-pdc"] {
        let o = offered(&desc, &mappings(profile));
        let want: Vec<Offered> = COMMAND_NAMES
            .iter()
            .map(|n| Offered {
                name: (*n).to_owned(),
            })
            .collect();
        let mut got = o.clone();
        got.sort_by_key(|x| COMMAND_NAMES.iter().position(|n| *n == x.name));
        assert_eq!(got, want, "{profile}");
    }
}

#[tokio::test]
async fn a_usage_the_descriptor_lacks_is_not_offered() {
    let (desc, t) = rig();
    let m = vec![CommandMapping {
        name: "beeper.mute".into(),
        write: vec!["UPS.NoSuch.Usage".into()],
        value: 3,
        readback: ReadBack::Written,
    }];
    assert!(offered(&desc, &m).is_empty());
    let e = write_command(&desc, &t, &m, "beeper.mute")
        .await
        .unwrap_err();
    assert!(matches!(e, WriteError::NoSuchUsage(_)), "{e:?}");
    assert!(t.writes().is_empty());
}

#[tokio::test]
async fn unmapped_command_is_unknown() {
    let (desc, t) = rig();
    let e = write_command(&desc, &t, &[], "beeper.mute")
        .await
        .unwrap_err();
    assert_eq!(e, WriteError::UnknownCommand("beeper.mute".into()));
    let m = mappings("generic-pdc");
    let e = write_command(&desc, &t, &m, "load.off.delay")
        .await
        .unwrap_err();
    assert!(matches!(e, WriteError::UnknownCommand(_)));
    assert!(t.writes().is_empty());
}

fn map_to(path: &str, value: i64) -> Vec<CommandMapping> {
    vec![CommandMapping {
        name: "beeper.mute".into(),
        write: vec![path.into()],
        value,
        readback: ReadBack::Written,
    }]
}

#[tokio::test]
async fn value_outside_the_logical_range_is_refused_before_any_write() {
    let (desc, t) = rig();
    let m = map_to("UPS.PowerSummary.AudibleAlarmControl", 300);
    let e = write_command(&desc, &t, &m, "beeper.mute")
        .await
        .unwrap_err();
    assert!(
        matches!(e, WriteError::Encode(CodecError::OutOfRange { .. })),
        "{e:?}"
    );
    assert!(t.writes().is_empty());
}

#[tokio::test]
async fn constant_and_input_only_usages_are_not_writable() {
    let (desc, t) = rig();
    let constant = desc
        .fields
        .iter()
        .find(|f| f.kind == ReportKind::Feature && f.is_constant())
        .expect("a constant feature field");
    for f in [constant] {
        let path = f.path().as_str().to_owned();
        let e = write_command(&desc, &t, &map_to(&path, 1), "beeper.mute")
            .await
            .unwrap_err();
        assert!(matches!(e, WriteError::NotWritable(..)), "{path}: {e:?}");
        assert!(offered(&desc, &map_to(&path, 1)).is_empty(), "{path}");
    }
    assert!(t.writes().is_empty());

    // A field that is only in an Input report (this descriptor has none).
    let bytes = [
        0x05, 0x84, 0x09, 0x04, 0xa1, 0x01, 0x85, 0x05, 0x09, 0x5a, 0x75, 0x08, 0x95, 0x01, 0x15,
        0x00, 0x26, 0xff, 0x00, 0x81, 0x02, 0xc0,
    ];
    let desc = parse(&bytes).unwrap();
    let t = FakeTransport::new(bytes.to_vec(), Default::default());
    let path = desc.fields[0].path().as_str().to_owned();
    let e = write_command(&desc, &t, &map_to(&path, 1), "beeper.mute")
        .await
        .unwrap_err();
    assert!(matches!(e, WriteError::NotWritable(..)), "{e:?}");
    assert!(offered(&desc, &map_to(&path, 1)).is_empty());
    assert!(t.writes().is_empty());
}

#[tokio::test]
async fn a_report_that_cannot_be_read_back_is_not_written() {
    // Output report: HID has no GET_REPORT we can trust for it.
    let bytes = [
        0x05, 0x84, 0x09, 0x04, 0xa1, 0x01, 0x85, 0x05, 0x09, 0x5a, 0x75, 0x08, 0x95, 0x01, 0x15,
        0x00, 0x26, 0xff, 0x00, 0x91, 0x02, 0xc0,
    ];
    let desc = parse(&bytes).unwrap();
    let path = desc.fields[0].path().as_str().to_owned();
    let t = FakeTransport::new(bytes.to_vec(), Default::default());
    let e = write_command(&desc, &t, &map_to(&path, 1), "beeper.mute")
        .await
        .unwrap_err();
    assert_eq!(e, WriteError::Unreadable(5));
    assert!(t.writes().is_empty());

    // Feature report the device will not return.
    let fx = fixture();
    let desc = parse(&fx.descriptor).unwrap();
    let t = FakeTransport::new(fx.descriptor, Default::default());
    let m = map_to("UPS.PowerSummary.AudibleAlarmControl", 1);
    let e = write_command(&desc, &t, &m, "beeper.mute")
        .await
        .unwrap_err();
    assert_eq!(e, WriteError::Unreadable(0x13));
    assert!(t.writes().is_empty());
}

#[tokio::test(start_paused = true)]
async fn read_back_mismatch_is_reported_after_the_write() {
    let fx = fixture();
    let desc = parse(&fx.descriptor).unwrap();
    let t = FakeTransport::new(fx.descriptor, fx.feature).ignoring_writes();
    let m = map_to("UPS.PowerSummary.AudibleAlarmControl", 1);
    let e = write_command(&desc, &t, &m, "beeper.mute")
        .await
        .unwrap_err();
    assert_eq!(e, WriteError::Mismatch { wrote: 1, read: 2 });
    assert_eq!(t.writes(), vec![w(0x13, &[0x13, 0x01])]);
}

/// Seen on the PowerWalker: the beeper write is acted on a moment after
/// SET_REPORT, so the first read-back still shows the old value. The
/// read-back looks again before it calls the outcome unknown.
#[tokio::test(start_paused = true)]
async fn a_device_that_applies_a_write_late_is_read_back_again() {
    let fx = fixture();
    let desc = parse(&fx.descriptor).unwrap();
    let t = FakeTransport::new(fx.descriptor, fx.feature).applying_late(2);
    let m = map_to("UPS.PowerSummary.AudibleAlarmControl", 1);
    write_command(&desc, &t, &m, "beeper.mute").await.unwrap();
    assert_eq!(t.writes(), vec![w(0x13, &[0x13, 0x01])]);
}

#[tokio::test]
async fn transport_errors_map_through() {
    let fx = fixture();
    let desc = parse(&fx.descriptor).unwrap();
    let t = FakeTransport::new(fx.descriptor, fx.feature).failing_set(TransportError::Stall);
    let m = map_to("UPS.PowerSummary.AudibleAlarmControl", 1);
    let e = write_command(&desc, &t, &m, "beeper.mute")
        .await
        .unwrap_err();
    assert_eq!(e, WriteError::Transport(TransportError::Stall));
    let de: rupsd_types::DriverError = e.into();
    assert!(de.detail.contains("stall"), "{}", de.detail);
}

fn named(name: &str, path: &str, value: i64, readback: ReadBack) -> Vec<CommandMapping> {
    vec![CommandMapping {
        name: name.into(),
        write: vec![path.into()],
        value,
        readback,
    }]
}

const TEST: &str = "UPS.BatterySystem.Battery.Test";
const BEEP: &str = "UPS.PowerSummary.AudibleAlarmControl";

fn rig_with(f: impl FnOnce(FakeTransport) -> FakeTransport) -> (ReportDescriptor, FakeTransport) {
    let fx = fixture();
    let desc = parse(&fx.descriptor).unwrap();
    (desc, f(FakeTransport::new(fx.descriptor, fx.feature)))
}

#[tokio::test(start_paused = true)]
async fn test_commands_accept_a_result_code_as_read_back() {
    let m = mappings("powerwalker-vi-1200-shl");
    for (name, shown, ok) in [
        ("test.battery.start.quick", 5u8, true),
        ("test.battery.start.quick", 6, false),
        ("test.battery.stop", 4, true),
        ("test.battery.stop", 6, true),
        ("test.battery.stop", 5, false),
    ] {
        let (desc, t) = rig_with(|t| t.reading_back(0x24, vec![0x24, shown]));
        let r = write_command(&desc, &t, &m, name).await;
        assert_eq!(r.is_ok(), ok, "{name} reads {shown}: {r:?}");
        // the write itself always went out once
        assert_eq!(t.writes().len(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn a_beeper_write_must_read_back_the_written_value() {
    let m = mappings("powerwalker-vi-1200-shl");
    let (desc, t) = rig_with(|t| t.reading_back(0x13, vec![0x13, 0x03]));
    let e = write_command(&desc, &t, &m, "beeper.disable")
        .await
        .unwrap_err();
    assert_eq!(e, WriteError::Mismatch { wrote: 1, read: 3 });
}

#[tokio::test]
async fn read_back_can_be_switched_off() {
    let (desc, t) = rig_with(|t| t.reading_back(0x13, vec![0x13, 0x03]));
    let m = named("beeper.disable", BEEP, 1, ReadBack::Off);
    write_command(&desc, &t, &m, "beeper.disable")
        .await
        .unwrap();
}

fn shared_descriptor(second_constant: bool) -> Vec<u8> {
    // report 5: AudibleAlarmControl (8 bits) then either
    // DelayBeforeShutdown (16 bits, writable) or 8 constant padding bits
    let mut d = vec![
        0x05, 0x84, 0x09, 0x04, 0xa1, 0x01, 0x85, 0x05, 0x09, 0x5a, 0x75, 0x08, 0x95, 0x01, 0x15,
        0x00, 0x26, 0xff, 0x00, 0xb1, 0x02,
    ];
    if second_constant {
        d.extend([0x75, 0x08, 0xb1, 0x03]);
    } else {
        d.extend([
            0x09, 0x57, 0x75, 0x10, 0x27, 0xff, 0xff, 0x00, 0x00, 0xb1, 0x02,
        ]);
    }
    d.push(0xc0);
    d
}

#[tokio::test]
async fn a_report_with_another_writable_field_is_refused() {
    let bytes = shared_descriptor(false);
    let desc = parse(&bytes).unwrap();
    let path = desc.fields[0].path().as_str().to_owned();
    let t = FakeTransport::new(bytes, [(5, vec![5, 0, 0x20, 0x00])].into());
    let m = named("beeper.mute", &path, 3, ReadBack::Written);
    let e = write_command(&desc, &t, &m, "beeper.mute")
        .await
        .unwrap_err();
    assert_eq!(e, WriteError::SharedReport(5));
    assert!(t.writes().is_empty());
    assert!(offered(&desc, &m).is_empty());
}

#[tokio::test]
async fn constant_padding_in_the_report_is_fine() {
    let bytes = shared_descriptor(true);
    let desc = parse(&bytes).unwrap();
    let path = desc.fields[0].path().as_str().to_owned();
    let t = FakeTransport::new(bytes, [(5, vec![5, 0, 0])].into());
    let m = named("beeper.mute", &path, 3, ReadBack::Written);
    write_command(&desc, &t, &m, "beeper.mute").await.unwrap();
    assert_eq!(t.writes(), vec![w(5, &[5, 3, 0])]);
}

#[tokio::test]
async fn a_short_read_is_an_error_and_nothing_is_sent() {
    let fx = fixture();
    let desc = parse(&fx.descriptor).unwrap();
    let t = FakeTransport::new(fx.descriptor, [(0x13, vec![0x13])].into());
    let m = named("beeper.mute", BEEP, 3, ReadBack::Written);
    let e = write_command(&desc, &t, &m, "beeper.mute")
        .await
        .unwrap_err();
    assert_eq!(
        e,
        WriteError::ShortReport {
            id: 0x13,
            have: 1,
            want: 2
        }
    );
    assert!(t.writes().is_empty());
    assert_eq!(t.set_attempts(), 0);
    let _ = TEST;
}

mod budget {
    use super::*;
    use rupsd_driver_hid::write::write_command_within;
    use rupsd_types::command::Sent;
    use std::time::Duration;

    const S: fn(u64) -> Duration = Duration::from_secs;

    fn slow(get: u64, set: u64) -> (ReportDescriptor, FakeTransport) {
        rig_with(|t| t.slow(S(get), S(set)))
    }

    #[tokio::test(start_paused = true)]
    async fn a_budget_used_up_before_the_set_sends_nothing() {
        let m = mappings("powerwalker-vi-1200-shl");
        // The first read eats the budget: the SET never goes out.
        let (desc, t) = slow(5, 1);
        let f = write_command_within(&desc, &t, &m, "beeper.mute", Some(S(3)))
            .await
            .unwrap_err();
        assert_eq!(f.sent, Sent::No, "{f:?}");
        assert!(t.writes().is_empty());
        // No time at all: not even a read.
        let (desc, t) = slow(0, 0);
        let f = write_command_within(&desc, &t, &m, "beeper.mute", Some(S(0)))
            .await
            .unwrap_err();
        assert_eq!(f.sent, Sent::No);
        assert_eq!(t.set_attempts(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_budget_used_up_by_the_set_skips_the_read_back_and_is_unknown() {
        let m = mappings("powerwalker-vi-1200-shl");
        let (desc, t) = slow(1, 5);
        let start = tokio::time::Instant::now();
        let f = write_command_within(&desc, &t, &m, "beeper.mute", Some(S(3)))
            .await
            .unwrap_err();
        assert_eq!(f.sent, Sent::Maybe, "{f:?}");
        assert_eq!(t.writes().len(), 1, "the SET went out");
        // GET 1 s + SET 5 s, and no second GET.
        assert_eq!(start.elapsed(), S(6));
    }

    #[tokio::test(start_paused = true)]
    async fn within_budget_it_finishes_and_a_set_timeout_or_mismatch_is_unknown() {
        let m = mappings("powerwalker-vi-1200-shl");
        let (desc, t) = slow(1, 1);
        write_command_within(&desc, &t, &m, "beeper.mute", Some(S(30)))
            .await
            .unwrap();
        let (desc, t) = rig_with(|t| t.failing_set(TransportError::Timeout));
        let f = write_command_within(&desc, &t, &m, "beeper.mute", None)
            .await
            .unwrap_err();
        assert_eq!(f.sent, Sent::Maybe, "a timed out SET may have landed");
        let (desc, t) = rig_with(|t| t.failing_set(TransportError::Stall));
        let f = write_command_within(&desc, &t, &m, "beeper.mute", None)
            .await
            .unwrap_err();
        assert_eq!(f.sent, Sent::No, "a stalled SET was refused");
        let (desc, t) = rig_with(FakeTransport::ignoring_writes);
        let f = write_command_within(&desc, &t, &m, "beeper.disable", None)
            .await
            .unwrap_err();
        assert!(matches!(f.error, WriteError::Mismatch { .. }), "{f:?}");
        assert_eq!(f.sent, Sent::Maybe, "the read-back disagreed after a SET");
        // An unknown command never touches the device.
        let (desc, t) = rig();
        let f = write_command_within(&desc, &t, &m, "nope", None)
            .await
            .unwrap_err();
        assert_eq!(f.sent, Sent::No);
    }

    const MS: fn(u64) -> Duration = Duration::from_millis;

    /// Seen live: the PowerWalker took over 750 ms to apply
    /// `beeper.enable`. A device whose 8th read-back already shows the
    /// write is done (`beeper.disable` here: the fixture's beeper is
    /// enabled).
    #[tokio::test(start_paused = true)]
    async fn a_device_that_applies_on_the_8th_read_is_done() {
        let m = mappings("powerwalker-vi-1200-shl");
        let (desc, t) = rig_with(|t| t.applying_late(8));
        write_command_within(&desc, &t, &m, "beeper.disable", Some(S(20)))
            .await
            .unwrap();
        assert_eq!(t.writes().len(), 1);
    }

    /// The window is the first read and ten more: the 11th read is the
    /// last one looked at.
    #[tokio::test(start_paused = true)]
    async fn the_11th_read_is_in_the_window_and_the_12th_is_not() {
        let m = mappings("powerwalker-vi-1200-shl");
        let (desc, t) = rig_with(|t| t.applying_late(11));
        write_command_within(&desc, &t, &m, "beeper.disable", None)
            .await
            .unwrap();
        let (desc, t) = rig_with(|t| t.applying_late(12));
        let f = write_command_within(&desc, &t, &m, "beeper.disable", None)
            .await
            .unwrap_err();
        assert!(matches!(f.error, WriteError::Mismatch { .. }), "{f:?}");
        assert_eq!(f.sent, Sent::Maybe);
    }

    /// A device that never applies is unknown after the whole window,
    /// and no later.
    #[tokio::test(start_paused = true)]
    async fn a_device_that_never_applies_is_unknown_within_the_window() {
        let m = mappings("powerwalker-vi-1200-shl");
        let (desc, t) = rig_with(FakeTransport::ignoring_writes);
        let start = tokio::time::Instant::now();
        let f = write_command_within(&desc, &t, &m, "beeper.disable", Some(S(20)))
            .await
            .unwrap_err();
        assert!(matches!(f.error, WriteError::Mismatch { .. }), "{f:?}");
        assert_eq!(f.sent, Sent::Maybe);
        // Ten pauses of 250 ms between eleven reads.
        assert_eq!(start.elapsed(), MS(2500));
    }

    /// A budget shorter than the window ends the read-back at the budget.
    #[tokio::test(start_paused = true)]
    async fn a_budget_shorter_than_the_window_stops_the_read_back() {
        let m = mappings("powerwalker-vi-1200-shl");
        let (desc, t) = rig_with(FakeTransport::ignoring_writes);
        let start = tokio::time::Instant::now();
        let f = write_command_within(&desc, &t, &m, "beeper.disable", Some(MS(1250)))
            .await
            .unwrap_err();
        assert!(matches!(f.error, WriteError::Mismatch { .. }), "{f:?}");
        assert_eq!(f.sent, Sent::Maybe);
        assert_eq!(start.elapsed(), MS(1250));
    }

    /// The last pause is cut to what is left: the read-back never runs
    /// past the budget.
    #[tokio::test(start_paused = true)]
    async fn the_last_pause_is_cut_to_the_budget() {
        let m = mappings("powerwalker-vi-1200-shl");
        let (desc, t) = rig_with(FakeTransport::ignoring_writes);
        let start = tokio::time::Instant::now();
        let f = write_command_within(&desc, &t, &m, "beeper.disable", Some(MS(1100)))
            .await
            .unwrap_err();
        assert!(matches!(f.error, WriteError::Mismatch { .. }), "{f:?}");
        assert_eq!(f.sent, Sent::Maybe);
        assert_eq!(start.elapsed(), MS(1100));
    }
}

#[tokio::test]
async fn a_write_is_sent_at_most_once_even_on_timeout() {
    let (desc, t) = rig_with(|t| t.failing_set(TransportError::Timeout));
    let paced = Paced::new(
        t,
        PacedConfig {
            retries: 3,
            ..PacedConfig::default()
        },
    );
    let m = mappings("powerwalker-vi-1200-shl");
    let e = write_command(&desc, &paced, &m, "test.battery.start.quick")
        .await
        .unwrap_err();
    assert_eq!(e, WriteError::Transport(TransportError::Timeout));
    assert_eq!(paced.inner().set_attempts(), 1);
}

/// Seen on the PowerWalker: with no alarm sounding, mute leaves the
/// control at enabled (2). The profiles accept that read-back, so a mute
/// that did what it could is `ok`, not `outcome_unknown`.
#[tokio::test]
async fn a_mute_with_no_alarm_sounding_is_done() {
    for profile in ["powerwalker-vi-1200-shl", "generic-pdc"] {
        let m = mappings(profile);
        let fx = fixture();
        let desc = parse(&fx.descriptor).unwrap();
        let t = FakeTransport::new(fx.descriptor, fx.feature).ignoring_writes();
        write_command(&desc, &t, &m, "beeper.mute")
            .await
            .unwrap_or_else(|e| panic!("{profile}: {e:?}"));
    }
}
