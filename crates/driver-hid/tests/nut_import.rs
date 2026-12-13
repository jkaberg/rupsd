//! The NUT `usbhid-ups` debug-log importer: excerpts of real logs,
//! golden imports of the committed logs, and a cross-check of NUT's
//! decoded values against the driver's own descriptor parser and codec.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use proptest::prelude::*;
use rupsd_driver_hid::codec::decode;
use rupsd_driver_hid::descriptor::{DescriptorError, ReportKind, parse};
use rupsd_driver_hid::fixture::{
    FixtureErrorKind, HidFixture, NutImportOptions, NutValue, import_nut_log,
};

fn root(rel: &str) -> String {
    format!("{}/../../fixtures/{rel}", env!("CARGO_MANIFEST_DIR"))
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(root(rel)).unwrap()
}

fn import(text: &str) -> (HidFixture, Vec<String>) {
    let r = import_nut_log(text, NutImportOptions::default()).unwrap();
    (r.fixture, r.warnings)
}

fn nut(kind: ReportKind, id: u8, offset: u32, size: u32, value: &str, path: &str) -> NutValue {
    NutValue {
        kind,
        report_id: id,
        offset,
        size,
        value: value.into(),
        path: path.into(),
    }
}

// Linux, NUT 2.8.4: timestamp, tab, `[D3]` tag (serial redacted).
const LINUX: &str = "\
   0.003698\t[D2] Checking device 2 of 3 (051D/0002)
   0.010551\t[D2] - VendorID: 051d
   0.010559\t[D2] - ProductID: 0002
   0.010562\t[D2] - Manufacturer: American Power Conversion
   0.010563\t[D2] - Product: Back-UPS BX2200MI
   0.010565\t[D2] - Serial Number: REDACTEDXXXX
   0.010567\t[D2] - Bus: 001
   0.010569\t[D2] - Bus Port: 005
   0.010571\t[D2] - Device: 002
   0.010573\t[D2] - Device release number: 0001
   0.010574\t[D2] Trying to match device
   0.010709\t[D2] Device matches
   0.011501\t[D3] HID descriptor, method 1: (9 bytes) => 34 03 41 00 6d 00 65 00 72
   0.042532\t[D4] Entering libusb_get_report
   0.043882\t[D3] Report[get]: (3 bytes) => 0f 67 06
   0.043917\t[D1] Path: UPS.PowerSummary.RunTimeToEmpty, Type: Feature, ReportID: 0x0f, Offset: 0, Size: 16, Value: 1639
";

#[test]
fn linux_tab_and_tag_prefix() {
    let (f, w) = import(LINUX);
    assert_eq!(f.usb, Some((0x051d, 0x0002)));
    assert_eq!(f.bcd_device, Some(0x0001));
    assert_eq!(f.strings["manufacturer"], "American Power Conversion");
    assert_eq!(f.strings["product"], "Back-UPS BX2200MI");
    assert!(
        f.descriptor.is_empty(),
        "the 9-byte HID descriptor is not it"
    );
    assert_eq!(f.feature[&0x0f], vec![0x0f, 0x67, 0x06]);
    assert_eq!(
        f.nut,
        vec![nut(
            ReportKind::Feature,
            0x0f,
            0,
            16,
            "1639",
            "UPS.PowerSummary.RunTimeToEmpty"
        )]
    );
    assert!(w.iter().any(|w| w.contains("descriptor")), "{w:?}");
    assert_eq!(
        f.comments,
        vec!["# imported from a NUT usbhid-ups debug log, see SOURCE.md".to_owned()]
    );
}

#[test]
fn serial_dropped_unless_kept() {
    let (f, _) = import(LINUX);
    assert!(!f.strings.contains_key("serial"));
    let kept = import_nut_log(LINUX, NutImportOptions { keep_serial: true }).unwrap();
    assert_eq!(kept.fixture.strings["serial"], "REDACTEDXXXX");
}

// Windows, NUT 2.8.5: CRLF, spaces before `[D3:apc2200]`, VID:PID only
// from the WinHID open line.
const WINDOWS: &str = "PS REDACTED> .\\bin\\usbhid-ups.exe -a apc2200 -DDDD\r
   0.106382     [D3:apc2200] nut_winhid_get_report: ReportID=0x20 ReportSize=3 query_size=8 feature_len=8\r
   0.107257     [D3:apc2200] nut_winhid_get_report: truncating ReportID=0x20 from 8 to 3 bytes to match synthesized descriptor\r
   0.107313     [D3:apc2200] Report[get]: (3 bytes) => 20 21 2a\r
   0.107549     [D1:apc2200] Path: UPS.Battery.ManufacturerDate, Type: Input, ReportID: 0x20, Offset: 0, Size: 16, Value: 10785\r
   0.172760     [D2:apc2200] nut_winhid_open: accepted HID device '\\\\?\\hid#vid_051d&pid_0002#REDACTEDXXXXXXXX#{4d1e55b2-f16f-11cf-88cb-001111000030}' (051d/0002)\r
";

#[test]
fn windows_spaces_crlf_and_winhid_open() {
    let (f, _) = import(WINDOWS);
    assert_eq!(f.usb, Some((0x051d, 0x0002)));
    assert_eq!(f.feature[&0x20], vec![0x20, 0x21, 0x2a]);
    assert_eq!(
        f.nut,
        vec![nut(
            ReportKind::Input,
            0x20,
            0,
            16,
            "10785",
            "UPS.Battery.ManufacturerDate"
        )]
    );
}

// Windows dev snapshot: tab separator, early `[D1:usbhid-ups]` tags.
const WINDOWS_DEV: &str = "   0.000152\t[D1:usbhid-ups] upsdrv_makevartable...\r
   0.018154\t[D3:apc2200] nut_winhid_get_report: ReportID=0x0c ReportSize=2 query_size=8 feature_len=8\r
   0.019106\t[D3:apc2200] Report[get]: (2 bytes) => 0c 64\r
   0.019121\t[D1:apc2200] Path: UPS.PowerSummary.RemainingCapacity, Type: Input, ReportID: 0x0c, Offset: 0, Size: 8, Value: 100\r
";

#[test]
fn windows_dev_tab_and_long_tag() {
    let (f, _) = import(WINDOWS_DEV);
    assert_eq!(f.feature[&0x0c], vec![0x0c, 0x64]);
    assert_eq!(f.nut.len(), 1);
    assert_eq!(f.nut[0].value, "100");
}

// CyberPower, NUT 2.7.4: timestamp only, no tags, CRLF, prose first line,
// several device blocks before the matching one.
const CPS: &str = "Now I see it.  \r
\r
   0.003586\tChecking device (0BDA/9210) (002/002)\r
   0.003796\t- VendorID: 0bda\r
   0.003829\t- ProductID: 9210\r
   0.003851\t- Manufacturer: unknown\r
   0.003872\t- Product: unknown\r
   0.003894\t- Serial Number: unknown\r
   0.003937\t- Device release number: 2001\r
   0.003989\tDevice does not match - skipping\r
   0.004537\tChecking device (0764/0501) (001/003)\r
   0.011208\t- VendorID: 0764\r
   0.011252\t- ProductID: 0501\r
   0.011274\t- Manufacturer: CPS\r
   0.011300\t- Product: CP1500AVRLCDa\r
   0.011322\t- Serial Number: REDACTEDXXXX\r
   0.011344\t- Bus: 001\r
   0.011365\t- Device release number: 0200\r
   0.011400\tTrying to match device\r
   0.011679\tDevice matches\r
   0.021222\tReport[get]: (2 bytes) => 01 01\r
   0.021273\tPath: UPS.PowerSummary.iProduct, Type: Feature, ReportID: 0x01, Offset: 0, Size: 8, Value: 1\r
";

#[test]
fn timestamp_only_and_matching_device_block() {
    let (f, _) = import(CPS);
    assert_eq!(f.usb, Some((0x0764, 0x0501)));
    assert_eq!(f.bcd_device, Some(0x0200));
    assert_eq!(f.strings["manufacturer"], "CPS");
    assert_eq!(f.strings["product"], "CP1500AVRLCDa");
    assert_eq!(f.feature[&1], vec![1, 1]);
    assert_eq!(f.nut.len(), 1);
}

#[test]
fn journald_syslog_prefix_and_fences() {
    // The journald and syslog prefixes, in front of real
    // payloads of the Linux log; issue pastes add code fences.
    let text = "```\n\
Sep 05 18:56:44 REDACTED nut-driver@ups1[609]:    0.043882\t[D3] Report[get]: (3 bytes) => 0f 67 06\n\
\n\
usbhid-ups[123]:    0.043917\t[D1] Path: UPS.PowerSummary.RunTimeToEmpty, Type: Feature, ReportID: 0x0f, Offset: 0, Size: 16, Value: 1639\n\
```\n";
    let (f, w) = import(text);
    assert_eq!(f.feature[&0x0f], vec![0x0f, 0x67, 0x06]);
    assert_eq!(f.nut.len(), 1, "{w:?}");
}

#[test]
fn wrapped_descriptor_from_the_cyberpower_log() {
    let log = read("cyberpower/0764-0501-cp1500avrlcda/nut-debug.log");
    let start = log.find("   0.018526").unwrap();
    let end = log.find("Using subdriver").unwrap();
    let (f, _) = import(&log[start..end]);
    assert_eq!(f.descriptor.len(), 510);
    assert_eq!(&f.descriptor[..4], &[0x05, 0x84, 0x09, 0x04]);
    assert_eq!(&f.descriptor[506..], &[0xa2, 0x01, 0xc0, 0xc0]);
    assert!(parse(&f.descriptor).is_ok());
}

// rsyslog writes the tab after NUT's timestamp as `#011` (the
// EC850LCD log): the device block, the wrapped descriptor and one value.
const EC850: &str = "\
Apr 26 08:43:04 host rc.nut:    0.002281#011[D2:XXXXXX] Checking device 4 of 8 (0764/0501)
Apr 26 08:43:04 host rc.nut:    0.005137#011[D2:XXXXXX] - VendorID: 0764
Apr 26 08:43:04 host rc.nut:    0.005146#011[D2:XXXXXX] - ProductID: 0501
Apr 26 08:43:04 host rc.nut:    0.005151#011[D2:XXXXXX] - Manufacturer: CPS
Apr 26 08:43:04 host rc.nut:    0.005157#011[D2:XXXXXX] - Product: EC850LCD
Apr 26 08:43:04 host rc.nut:    0.005162#011[D2:XXXXXX] - Serial Number: unknown
Apr 26 08:43:04 host rc.nut:    0.005162#011[D2:XXXXXX] - Bus: 001
Apr 26 08:43:04 host rc.nut:    0.005163#011[D2:XXXXXX] - Bus Port: 003
Apr 26 08:43:04 host rc.nut:    0.005164#011[D2:XXXXXX] - Device: 015
Apr 26 08:43:04 host rc.nut:    0.005165#011[D2:XXXXXX] - Device release number: 0001
Apr 26 08:43:04 host rc.nut:    0.005165#011[D2:XXXXXX] Trying to match device
Apr 26 08:43:04 host rc.nut:    0.005166#011[D2:XXXXXX] match_function_subdriver (non-SHUT mode): matching a device...
Apr 26 08:43:04 host rc.nut:    0.005168#011[D3:XXXXXX] match_function_regex: matching a device...
Apr 26 08:43:04 host rc.nut:    0.005169#011[D2:XXXXXX] Device matches
Apr 26 08:43:04 host rc.nut:    0.024137#011[D3:XXXXXX] Report Descriptor: (496 bytes) => 05 84 09 04 a1 01 09 24 a1 00 85 01 09 fe
Apr 26 08:43:04 host rc.nut:    0.024139#011[D3:XXXXXX]  75 08 95 01 15 00 26 ff 00 b1 22 85 02 09 ff b1 22 85 29 06 01 ff 09 9e b1
Apr 26 08:43:04 host rc.nut:    0.024142#011[D3:XXXXXX]  22 09 9e 81 23 75 08 26 ff 00 85 03 05 85 09 89 b1 22 85 04 09 8f b1 22 85
Apr 26 08:43:04 host rc.nut:    0.024144#011[D3:XXXXXX]  05 09 8b b1 22 85 06 09 2c b1 22 85 07 75 08 95 06 25 64 09 83 09 8d 09 8e
Apr 26 08:43:04 host rc.nut:    0.024146#011[D3:XXXXXX]  09 8c 09 29 09 67 b1 22 85 08 75 08 95 01 65 00 09 66 81 23 09 66 b1 a2 09
Apr 26 08:43:04 host rc.nut:    0.024148#011[D3:XXXXXX]  68 75 10 27 ff ff 00 00 66 01 10 81 23 09 68 b1 a2 09 2a 26 58 02 81 23 09
Apr 26 08:43:04 host rc.nut:    0.024150#011[D3:XXXXXX]  2a b1 a2 85 09 75 08 26 ff 00 05 84 09 40 67 21 d1 f0 00 55 06 b1 22 85 0a
Apr 26 08:43:04 host rc.nut:    0.024152#011[D3:XXXXXX]  09 30 b1 a2 65 00 55 00 09 02 a1 02 85 0b 75 01 95 06 25 01 05 85 09 d0 09
Apr 26 08:43:04 host rc.nut:    0.024155#011[D3:XXXXXX]  44 09 45 09 42 09 46 09 43 81 23 09 d0 09 44 09 45 09 42 09 46 09 43 b1 a2
Apr 26 08:43:04 host rc.nut:    0.024157#011[D3:XXXXXX]  75 02 95 01 81 01 b1 01 c0 85 0c 05 84 09 5a 75 08 15 01 25 03 b1 a2 09 5a
Apr 26 08:43:04 host rc.nut:    0.024159#011[D3:XXXXXX]  81 23 85 0d 09 fd 15 00 26 ff 00 b1 22 c0 05 84 09 1a a1 00 85 0e 05 84 09
Apr 26 08:43:04 host rc.nut:    0.024162#011[D3:XXXXXX]  40 75 10 15 00 26 e6 00 67 21 d1 f0 00 55 07 b1 22 85 0f 09 30 b1 a2 09 30
Apr 26 08:43:04 host rc.nut:    0.024164#011[D3:XXXXXX]  81 23 85 10 09 53 16 5b 00 26 64 00 b1 22 09 53 81 23 09 54 16 87 00 26 90
Apr 26 08:43:04 host rc.nut:    0.024167#011[D3:XXXXXX]  00 b1 22 09 54 81 23 c0 09 1c a1 00 85 12 09 30 15 00 26 2c 01 b1 a2 65 00
Apr 26 08:43:04 host rc.nut:    0.024169#011[D3:XXXXXX]  55 00 75 08 85 13 09 35 b1 a2 75 01 25 01 09 65 b1 a2 75 07 b1 01 75 08 85
Apr 26 08:43:04 host rc.nut:    0.024172#011[D3:XXXXXX]  14 09 58 25 06 b1 a2 09 58 81 23 85 15 09 57 75 10 15 ff 26 ff 7f 35 c4 47
Apr 26 08:43:04 host rc.nut:    0.024174#011[D3:XXXXXX]  c4 ff 1d 00 66 01 10 b1 a2 85 16 09 56 b1 a2 35 00 45 00 85 18 75 10 09 44
Apr 26 08:43:04 host rc.nut:    0.024175#011[D3:XXXXXX]  26 c2 01 66 21 d1 55 07 b1 a2 65 00 55 00 15 00 06 01 ff 85 2a 75 01 25 01
Apr 26 08:43:04 host rc.nut:    0.024177#011[D3:XXXXXX]  09 44 b1 22 09 44 81 23 75 07 b1 01 81 01 c0 06 01 ff 09 ba a1 02 65 00 55
Apr 26 08:43:04 host rc.nut:    0.024178#011[D3:XXXXXX]  00 15 00 85 2b 75 10 27 ff ff 00 00 09 bb b1 22 75 08 26 ff 00 09 bc b1 22
Apr 26 08:43:04 host rc.nut:    0.024179#011[D3:XXXXXX]  09 bd b2 a2 01 c0 c0
Apr 26 08:43:04 host rc.nut:    0.024219#011Using subdriver: CyberPower HID 0.83
Apr 26 08:43:04 host rc.nut:    0.033153#011[D3:XXXXXX] Report[get]: (3 bytes) => 12 77 00
Apr 26 08:43:04 host rc.nut:    0.033184#011[D1:XXXXXX] Path: UPS.Output.Voltage, Type: Feature, ReportID: 0x12, Offset: 0, Size: 16, Value: 119
";

#[test]
fn hash_011_inside_a_payload_is_left_alone() {
    // Only a timestamp directly followed by `#011` is a prefix: the same
    // text in a value stays.
    let text = "\
   0.010551\t[D2] - VendorID: 0764
   0.010559\t[D2] - ProductID: 0501
   0.010563\t[D2] - Product: UPS #011 rack
   0.010565\t[D2] - Manufacturer: 0.5#011CPS
   0.010709\t[D2] Device matches
";
    let (f, _) = import(text);
    assert_eq!(f.usb, Some((0x0764, 0x0501)));
    assert_eq!(f.strings["product"], "UPS #011 rack");
    assert_eq!(f.strings["manufacturer"], "0.5#011CPS");
}

#[test]
fn rsyslog_escaped_tab_wrapped_descriptor_and_identity() {
    let (f, w) = import(EC850);
    assert_eq!(f.usb, Some((0x0764, 0x0501)), "{w:?}");
    assert_eq!(f.bcd_device, Some(0x0001));
    assert_eq!(f.strings["manufacturer"], "CPS");
    assert_eq!(f.strings["product"], "EC850LCD");
    assert!(!f.strings.contains_key("serial"), "{:?}", f.strings);
    assert_eq!(f.descriptor.len(), 496);
    assert_eq!(&f.descriptor[..4], &[0x05, 0x84, 0x09, 0x04]);
    assert_eq!(&f.descriptor[490..], &[0xbd, 0xb2, 0xa2, 0x01, 0xc0, 0xc0]);
    assert!(parse(&f.descriptor).is_ok());
    assert_eq!(f.feature[&0x12], vec![0x12, 0x77, 0x00]);
    assert_eq!(
        f.nut,
        vec![nut(
            ReportKind::Feature,
            0x12,
            0,
            16,
            "119",
            "UPS.Output.Voltage"
        )],
        "{w:?}"
    );
}

#[test]
fn short_descriptor_names_declared_and_read() {
    let text = "   0.035269\t[D3] Report Descriptor: (745 bytes) => 05 84 09 04 a1 01 09 24 a1 00 85 01 09 fe
   0.035279\t[D3]  79 02 75 08 95 01 15 00 26 ff 00 b1 22 85 02 09 ff 79 03 b1 22 85 03 05 85
   0.035288\t[D3]  09 89 79 04 b1 22 85 04 09 8f 79 01 b1 22 85 05 09 8b b1 22 85 0a 05 84 09
   0.035784\t[D2] Report Descriptor Fixed
";
    let e = import_nut_log(text, NutImportOptions::default()).unwrap_err();
    assert_eq!(
        e.kind,
        FixtureErrorKind::ShortDescriptor {
            declared: 745,
            read: 64
        }
    );
    assert!(e.to_string().contains("745") && e.to_string().contains("64"));
}

#[test]
fn report_byte_count_must_match() {
    // The Linux line with its last byte cut off.
    let text = "   0.043882\t[D3] Report[get]: (3 bytes) => 0f 67
   0.043917\t[D1] Path: UPS.PowerSummary.RunTimeToEmpty, Type: Feature, ReportID: 0x0f, Offset: 0, Size: 16, Value: 1639
";
    let e = import_nut_log(text, NutImportOptions::default()).unwrap_err();
    assert_eq!(
        e.kind,
        FixtureErrorKind::ReportLength {
            declared: 3,
            found: 2
        }
    );
}

#[test]
fn paths_pair_with_the_report_before_them() {
    // Linux log: a short reply logged as Report[err], then NUT's cached copy.
    let text = "   0.050085\t[D2] refresh_report_buffer: expected 5 bytes, but got 3 instead
   0.050107\t[D3] Report[err]: (3 bytes) => 16 0c 00
   0.050118\t[D1] Path: UPS.PowerSummary.PresentStatus.Charging, Type: Input, ReportID: 0x16, Offset: 0, Size: 1, Value: 0
   0.050124\t[D3] Report[buf]: (5 bytes) => 16 0c 00 00 00
   0.050132\t[D1] Path: UPS.PowerSummary.PresentStatus.Charging, Type: Feature, ReportID: 0x16, Offset: 0, Size: 1, Value: 0
   0.050137\t[D3] Report[buf]: (5 bytes) => 16 0c 00 00 00
   0.041247\t[D3] Report[buf]: (2 bytes) => 0c 64
   0.041259\t[D4] Entering libusb_get_report
   0.050367\t[D1:ups] Path: UPS.BatterySystem.Battery.Current, Type: Feature, ReportID: 0x1f, Offset: 0, Size: 16, Value: 0.8
";
    let (f, w) = import(text);
    // The 3 bytes the device sent, not NUT's zero-padded 5.
    assert_eq!(f.feature[&0x16], vec![0x16, 0x0c, 0]);
    let charging = "UPS.PowerSummary.PresentStatus.Charging";
    assert_eq!(
        f.nut,
        vec![
            nut(ReportKind::Input, 0x16, 0, 1, "0", charging),
            nut(ReportKind::Feature, 0x16, 0, 1, "0", charging),
        ]
    );
    assert!(
        f.errors.is_empty(),
        "Report[err] does not say stall or timeout"
    );
    assert!(w.iter().any(|w| w.contains("1 short reads")), "{w:?}");
    assert!(
        w.iter()
            .any(|w| w.contains("2 Report[buf] lines of zero-padded")),
        "{w:?}"
    );
    assert!(
        w.iter().any(|w| w.contains("1 Path lines without")),
        "{w:?}"
    );
}

#[test]
fn path_lines_without_a_value_are_counted_apart() {
    // NUT cannot read the 63-byte vendor report 0x28 and logs
    // the path with no `Value:`. A valueless Output line is still an
    // Output line, and a line that is cut short is still not understood.
    let text = "   0.084412     [D1] Can't retrieve Report 28: Value too large for defined data type
   0.084428     [D1] Path: UPS.ff01001d.ff01001b.ff010040, Type: Feature, ReportID: 0x28, Offset: 0, Size: 8
   0.084679     [D1] Path: UPS.ff01001d.ff01001b.ff010016, Type: Input, ReportID: 0x28, Offset: 0, Size: 8
   0.084905     [D1] Path: UPS.ff01001d.ff01001b.ff010018, Type: Feature, ReportID: 0x28, Offset: 8
   0.085722     [D1] Path: UPS.ff01001d.ff01001b.ff010015, Type: Output, ReportID: 0x29, Offset: 0, Size: 8
";
    let (f, w) = import(text);
    assert!(f.nut.is_empty());
    assert!(
        w.iter()
            .any(|w| w == "2 Path lines without a value (NUT could not read the report) skipped"),
        "{w:?}"
    );
    assert!(
        w.iter()
            .any(|w| w == "1 Path lines not understood, skipped"),
        "{w:?}"
    );
    assert!(
        w.iter().any(|w| w == "1 Path lines of type Output dropped"),
        "{w:?}"
    );
}

#[test]
fn paths_decoded_from_padding_are_dropped() {
    // Linux log: report e3 answers with its id byte only.
    let text = "   0.068716	[D2] refresh_report_buffer: expected 8 bytes, but got 1 instead
   0.068737	[D3] Report[err]: (1 bytes) => e3
   0.068749	[D1] Path: UPS.ffff00ff.ffff00ef, Type: Input, ReportID: 0xe3, Offset: 0, Size: 8, Value: 0
   0.068756	[D3] Report[buf]: (8 bytes) => e3 00 00 00 00 00 00 00
   0.068764	[D1] Path: UPS.ffff00ff.ffff00ef, Type: Feature, ReportID: 0xe3, Offset: 0, Size: 8, Value: 0
";
    let (f, w) = import(text);
    assert_eq!(f.feature[&0xe3], vec![0xe3]);
    assert!(f.nut.is_empty(), "{:?}", f.nut);
    assert!(
        w.iter()
            .any(|w| w.contains("2 Path lines decoded from NUT's zero padding")),
        "{w:?}"
    );
    // Replay serves the short report as recorded.
    let t = rupsd_driver_hid::replay::ReplayTransport::new(f);
    assert_eq!(
        t.get_report(ReportKind::Feature, 0xe3, 8).unwrap(),
        vec![0xe3]
    );
}

#[test]
fn buf_after_an_interrupt_refill_is_input() {
    // Windows log: a long interrupt read, then NUT's copy of its prefix.
    let log = read("apc/051d-0002-bx2200mi/nut-debug-windows.log");
    let lines: Vec<&str> = log.lines().collect();
    let at = lines
        .iter()
        .position(|l| l.contains("file_report_buffer: expected 2 bytes, but got 512"))
        .unwrap();
    let end = lines[at..]
        .iter()
        .position(|l| l.contains("Report[buf]: (2 bytes) => 0c 64"))
        .unwrap();
    let text = lines[at..=at + end + 1].join("\n");
    let (f, w) = import(&text);
    assert!(f.feature.is_empty(), "{:?}", f.feature);
    assert_eq!(f.input[&0x0c], vec![0x0c, 0x64]);
    assert!(w.iter().any(|w| w.contains("long or unexplained")), "{w:?}");
}

/// The KSTAR log reads report 0x0f both ways: polled as a 31-byte Feature
/// report and from the interrupt pipe as a 6-byte Input report. Both are
/// kept, and each `Path:` line lands on the snapshot of its own kind: the
/// Input values NUT decoded from the Feature bytes (197137, 272) are
/// dropped, the ones from the interrupt read (1500, 7200 s) kept.
#[test]
fn one_id_read_both_ways_keeps_feat_and_input() {
    let (f, w) = import(&read("kstar/09d6-0001-ups-hi/nut-debug.log"));
    assert_eq!(f.feature[&0x0f].len(), 31);
    assert_eq!(f.feature[&0x0f][..3], [0x0f, 0x11, 0x02]);
    assert_eq!(f.input[&0x0f], vec![0x0f, 0xdc, 0x05, 0x00, 0x20, 0x1c]);
    let input: Vec<&NutValue> = f
        .nut
        .iter()
        .filter(|n| n.kind == ReportKind::Input && n.report_id == 0x0f)
        .collect();
    assert_eq!(
        input,
        vec![
            &nut(
                ReportKind::Input,
                0x0f,
                0,
                24,
                "1500",
                "UPS.PowerSummary.RemainingCapacity"
            ),
            &nut(
                ReportKind::Input,
                0x0f,
                24,
                16,
                "7200",
                "UPS.PowerSummary.RunTimeToEmpty"
            ),
        ]
    );
    assert!(
        f.nut
            .iter()
            .any(|n| n.kind == ReportKind::Feature && n.report_id == 0x0f),
        "Feature values of 0x0f kept"
    );
    assert!(
        w.iter().any(|w| w.contains("other than the kept snapshot")),
        "{w:?}"
    );
    // Replay serves each kind its own bytes.
    let t = rupsd_driver_hid::replay::ReplayTransport::new(f);
    assert_eq!(t.get_report(ReportKind::Input, 0x0f, 31).unwrap().len(), 6);
    assert_eq!(
        t.get_report(ReportKind::Feature, 0x0f, 31).unwrap().len(),
        31
    );
}

#[test]
fn bold_markers_before_the_prefix() {
    let text = "**   0.011208\t- VendorID: 0764\n   0.011252\t- ProductID: 0501**\n";
    let (f, _) = import(text);
    assert_eq!(f.usb, Some((0x0764, 0x0501)));
}

#[test]
fn eaton_paths_without_reports_are_dropped() {
    let log = read("eaton/0463-ffff-9px/nut-debug.log");
    let (f, w) = import(&log);
    assert_eq!(f.usb, Some((0x0463, 0xffff)));
    assert_eq!(f.bcd_device, Some(0x0202));
    assert!(f.descriptor.is_empty());
    assert!(f.feature.is_empty() && f.input.is_empty());
    assert!(f.nut.is_empty());
    assert!(w.iter().any(|w| w.contains("185 Path lines")), "{w:?}");
}

/// The 1156-byte descriptor a lithium 9PX returned when asked for its
/// second descriptor index: the start of a longer one, cut inside its last
/// item. Only these log lines are kept; that log is not a fixture.
const CUT_9PX: &str = "\
   0.442287\t[D3] Report Descriptor: (1156 bytes) => 05 84 09 04 a1 01 09 10 a1 00 09 12 a1\n\
   0.442405\t[D3]  00 09 5a 85 28 75 08 95 01 15 00 26 ff 00 65 00 55 00 b1 82 09 13 85 20 b1\n\
   0.442476\t[D3]  03 06 ff ff 09 90 85 21 b1 83 05 84 09 31 85 1f 75 10 16 01 80 26 ff 7f 67\n\
   0.442518\t[D3]  01 00 10 00 55 0f b1 83 05 85 09 83 85 23 75 20 15 00 27 ff ff ff 7f 67 01\n\
   0.442574\t[D3]  10 10 00 55 00 b1 83 06 ff ff 09 37 85 1f 75 10 27 ff ff 00 00 67 01 00 01\n\
   0.442616\t[D3]  00 b1 83 09 35 67 21 d1 f0 00 55 04 b1 83 09 38 67 01 00 01 00 55 00 b1 83\n\
   0.442655\t[D3]  09 36 67 21 d1 f0 00 55 04 b1 83 05 84 09 02 a1 02 09 73 85 25 75 08 26 ff\n\
   0.442694\t[D3]  00 65 00 55 00 b1 83 09 73 81 83 06 ff ff 09 ca b1 83 09 ca 81 83 05 84 09\n\
   0.442731\t[D3]  62 b1 83 09 62 81 83 09 60 85 27 b1 83 09 60 81 83 06 ff ff 09 4a 85 25 b1\n\
   0.442769\t[D3]  83 09 4a 81 83 09 c9 b1 83 09 c9 81 83 09 e9 b1 83 09 e9 81 83 09 84 b1 83\n\
   0.442806\t[D3]  09 84 81 83 09 83 b1 83 09 83 81 83 05 85 09 41 b1 83 09 41 81 83 06 ff ff\n\
   0.442844\t[D3]  09 74 b1 83 09 74 81 83 09 75 b1 83 09 75 81 83 c0 09 ec 85 26 b1 83 05 84\n\
   0.442882\t[D3]  09 58 85 24 b1 82 06 ff ff 09 40 85 26 b1 83 05 84 09 30 85 1f 75 10 27 ff\n\
   0.442931\t[D3]  ff 00 00 67 21 d1 f0 00 55 06 b1 83 c0 09 12 a1 81 06 ff ff 09 e3 85 96 75\n\
   0.442969\t[D3]  08 26 ff 00 65 00 55 00 b1 83 09 df b1 03 05 85 09 6b 85 97 75 10 27 ff ff\n\
   0.443008\t[D3]  00 00 b1 83 09 83 85 96 75 20 27 ff ff ff 7f 67 01 10 10 00 b1 83 05 84 09\n\
   0.443058\t[D3]  ff 85 15 75 08 26 ff 00 65 00 b1 03 06 ff ff 09 f1 b1 03 05 84 09 02 a1 02\n\
   0.443095\t[D3]  09 73 85 97 b1 83 05 85 09 4b b1 83 09 4b 81 83 05 84 09 60 b1 83 09 60 81\n\
   0.443144\t[D3]  83 06 ff ff 09 e9 b1 83 09 e9 81 83 c0 05 85 09 66 b1 83 06 ff ff 09 39 b1\n\
   0.443181\t[D3]  83 09 40 85 96 b1 83 c0 05 84 09 12 a1 82 06 ff ff 09 e3 b1 83 09 df b1 03\n\
   0.443229\t[D3]  05 85 09 6b 85 97 75 10 27 ff ff 00 00 b1 83 09 83 85 96 75 20 27 ff ff ff\n\
   0.443267\t[D3]  7f 67 01 10 10 00 b1 83 05 84 09 ff 85 15 75 08 26 ff 00 65 00 b1 03 06 ff\n\
   0.443305\t[D3]  ff 09 f1 b1 03 05 84 09 02 a1 02 09 73 85 97 b1 83 05 85 09 4b b1 83 09 4b\n\
   0.443342\t[D3]  81 83 05 84 09 60 b1 83 09 60 81 83 06 ff ff 09 e9 b1 83 09 e9 81 83 c0 05\n\
   0.443389\t[D3]  85 09 66 b1 83 06 ff ff 09 39 b1 83 09 40 85 96 b1 83 c0 05 84 09 12 a1 83\n\
   0.443427\t[D3]  06 ff ff 09 e3 b1 83 09 df b1 03 05 85 09 6b 85 97 75 10 27 ff ff 00 00 b1\n\
   0.443463\t[D3]  83 09 83 85 96 75 20 27 ff ff ff 7f 67 01 10 10 00 b1 83 05 84 09 ff 85 15\n\
   0.443502\t[D3]  75 08 26 ff 00 65 00 b1 03 06 ff ff 09 f1 b1 03 05 84 09 02 a1 02 09 73 85\n\
   0.443576\t[D3]  97 b1 83 05 85 09 4b b1 83 09 4b 81 83 05 84 09 60 b1 83 09 60 81 83 06 ff\n\
   0.443618\t[D3]  ff 09 e9 b1 83 09 e9 81 83 c0 05 85 09 66 b1 83 06 ff ff 09 39 b1 83 09 40\n\
   0.443654\t[D3]  85 96 b1 83 c0 05 84 09 12 a1 84 06 ff ff 09 e3 b1 83 09 df b1 03 05 85 09\n\
   0.443691\t[D3]  6b 85 97 75 10 27 ff ff 00 00 b1 83 09 83 85 96 75 20 27 ff ff ff 7f 67 01\n\
   0.443727\t[D3]  10 10 00 b1 83 05 84 09 ff 85 15 75 08 26 ff 00 65 00 b1 03 06 ff ff 09 f1\n\
   0.443765\t[D3]  b1 03 05 84 09 02 a1 02 09 73 85 97 b1 83 05 85 09 4b b1 83 09 4b 81 83 05\n\
   0.443802\t[D3]  84 09 60 b1 83 09 60 81 83 06 ff ff 09 e9 b1 83 09 e9 81 83 c0 05 85 09 66\n\
   0.443839\t[D3]  b1 83 06 ff ff 09 39 b1 83 09 40 85 96 b1 83 c0 05 84 09 12 a1 85 06 ff ff\n\
   0.443888\t[D3]  09 e3 b1 83 09 df b1 03 05 85 09 6b 85 97 75 10 27 ff ff 00 00 b1 83 09 83\n\
   0.443926\t[D3]  85 96 75 20 27 ff ff ff 7f 67 01 10 10 00 b1 83 05 84 09 ff 85 15 75 08 26\n\
   0.443964\t[D3]  ff 00 65 00 b1 03 06 ff ff 09 f1 b1 03 05 84 09 02 a1 02 09 73 85 97 b1 83\n\
   0.444001\t[D3]  05 85 09 4b b1 83 09 4b 81 83 05 84 09 60 b1 83 09 60 81 83 06 ff ff 09 e9\n\
   0.444038\t[D3]  b1 83 09 e9 81 83 c0 05 85 09 66 b1 83 06 ff ff 09 39 b1 83 09 40 85 96 b1\n\
   0.444076\t[D3]  83 c0 05 84 09 11 85 20 b1 03 09 14 a1 00 09 15 b1 03 06 ff ff 09 6b 85 26\n\
   0.444113\t[D3]  b1 83 05 84 09 02 a1 02 06 ff ff 09 79 85 27 b1 83 09 79 81 83 05 84 09 62\n\
   0.444150\t[D3]  b1 83 09 62 81 83 09 6d b1 83 09 6d 81 83 06 ff ff 09 74 b1 83 09 74 81 83\n\
   0.444199\t[D3]  09 75 b1 83 09 75 81 83 c0 09 e9 85 26 b1 83 c0 c0 09 e0 85 ff 95 ff 27 ff\n\
   0.444236\t[D3]  ff ff 7f b1 82 09 e0 85 fe 95 0a b1 82 05 84 09 1e a1 81 09 42 85 14 95 01\n\
   0.444276\t[D3]  26 ff 00 66 01 f0 b1 83 09 40 67 21 d1 f0 00 55 07 b1\n";

#[test]
fn a_cut_descriptor_is_a_clear_error() {
    let (f, w) = import(CUT_9PX);
    assert_eq!(f.usb, None);
    assert_eq!(f.descriptor.len(), 1156);
    assert!(
        w.iter()
            .any(|w| w.contains("does not parse") && w.contains("byte 1155")),
        "{w:?}"
    );
    let e = parse(&f.descriptor).unwrap_err();
    assert_eq!(e, DescriptorError::Truncated(1155));
}

#[test]
fn powerwalker_excerpt_without_descriptor() {
    let log = read("powerwalker/06da-ffff-vi-1200-shl/nut-debug3-excerpt.log");
    let (f, w) = import(&log);
    assert!(f.descriptor.is_empty());
    assert_eq!(f.feature[&0x74], vec![0x74, 0x05, 0x00]);
    let p = f
        .nut
        .iter()
        .find(|n| n.path == "UPS.Flow.[4].ConfigApparentPower")
        .unwrap();
    assert_eq!(p.value, "5");
    assert!(w.iter().any(|w| w.contains("descriptor")), "{w:?}");
}

#[test]
fn nut_lines_round_trip() {
    let (f, _) = import(&read("cyberpower/0764-0501-cp1500avrlcda/nut-debug.log"));
    assert!(!f.nut.is_empty());
    let text = f.write().unwrap();
    assert!(text.contains("\nNUT Feature 01 0 8 1 UPS.PowerSummary.iProduct\n"));
    assert_eq!(HidFixture::parse(&text).unwrap(), f);
}

#[test]
fn nut_line_parsing() {
    let head = "rupsd-dump v1\ndriver hid\n";
    let f = HidFixture::parse(&format!(
        "{head}NUT Feature 0f 0 16 242 UPS.Input.Voltage\nNUT Input 42 0 16 49.6 UPS.X\n\
         NUT Output 01 0 8 1 UPS.Y\nNUT Logical 01 x\n"
    ))
    .unwrap();
    assert_eq!(
        f.nut,
        vec![
            nut(ReportKind::Feature, 0x0f, 0, 16, "242", "UPS.Input.Voltage"),
            nut(ReportKind::Input, 0x42, 0, 16, "49.6", "UPS.X"),
        ]
    );
    assert_eq!(f.nut[1].value_f64(), Some(49.6));
    assert_eq!(
        f.unknown_lines,
        vec![
            "NUT Output 01 0 8 1 UPS.Y".to_owned(),
            "NUT Logical 01 x".to_owned()
        ]
    );
    for bad in [
        "NUT Feature 0f 0 16 nan UPS.A",
        "NUT Feature 0f 0 16 242",
        "NUT Feature zz 0 16 242 UPS.A",
        "NUT Feature 0f x 16 242 UPS.A",
    ] {
        let e = HidFixture::parse(&format!("{head}{bad}\n")).unwrap_err();
        assert_eq!(e.kind, FixtureErrorKind::Malformed("NUT"), "{bad}");
    }
}

#[test]
fn input_size_is_capped() {
    let big = "a".repeat(rupsd_driver_hid::fixture::MAX_TEXT_BYTES + 1);
    let e = import_nut_log(&big, NutImportOptions::default()).unwrap_err();
    assert_eq!(e.kind, FixtureErrorKind::TooLarge);
    let huge = "Report Descriptor: (70000 bytes) => 05 84\n";
    let e = import_nut_log(huge, NutImportOptions::default()).unwrap_err();
    assert!(matches!(e.kind, FixtureErrorKind::Limit(_)), "{e:?}");
}

/// Pasted `lsusb -v` output carries a `Report Descriptor:` line of its
/// own with no hex on it: skipped with a warning. A NUT descriptor line
/// that is malformed, or a foreign one with hex on it, stays an error.
#[test]
fn a_foreign_descriptor_line_without_hex_is_skipped() {
    let text = "          Report Descriptor: (length is -7)\n\
                Report Descriptor: (2 bytes) => 05 84\n";
    let (fx, warnings) = import(text);
    assert_eq!(fx.descriptor, [0x05, 0x84]);
    assert!(
        warnings
            .iter()
            .any(|w| w.starts_with("1 ") && w.contains("Report Descriptor")),
        "{warnings:?}"
    );
    for bad in [
        "Report Descriptor: (2 bytes) 05 84\n",
        "Report Descriptor: (2 bytes) =>\n",
        "Report Descriptor: (two bytes) => 05 84\n",
        "Report Descriptor: (length is 2) 05 84\n",
    ] {
        let e = import_nut_log(bad, NutImportOptions::default()).unwrap_err();
        assert!(
            matches!(
                e.kind,
                FixtureErrorKind::Malformed("Report Descriptor")
                    | FixtureErrorKind::ShortDescriptor { .. }
            ),
            "{bad}: {e:?}"
        );
    }
}

#[test]
fn a_later_different_descriptor_is_an_error() {
    let text = "Report Descriptor: (2 bytes) => 05 84\nReport Descriptor: (2 bytes) => 05 84\n\
                Report Descriptor: (2 bytes) => 05 85\n";
    let e = import_nut_log(text, NutImportOptions::default()).unwrap_err();
    assert_eq!(e.kind, FixtureErrorKind::DescriptorConflict);
    assert_eq!(e.line, 3);
}

/// Golden imports: the committed dump equals what the importer makes of
/// the committed log.
const GOLDEN: &[(&str, &str)] = &[
    (
        "apc/051d-0002-bx2200mi/nut-debug.log",
        "apc/051d-0002-bx2200mi/replay.dump",
    ),
    (
        "apc/051d-0002-bx2200mi/nut-debug-windows.log",
        "apc/051d-0002-bx2200mi/replay-windows.dump",
    ),
    (
        "apc/051d-0002-es650y/nut-debug.log",
        "apc/051d-0002-es650y/replay.dump",
    ),
    (
        "apc/051d-0002-es850g2/nut-debug.log",
        "apc/051d-0002-es850g2/replay.dump",
    ),
    (
        "apc/051d-0002-smart-ups-1000/nut-debug.log",
        "apc/051d-0002-smart-ups-1000/replay.dump",
    ),
    (
        "apc/051d-0002-xs1400u/nut-debug.log",
        "apc/051d-0002-xs1400u/replay.dump",
    ),
    (
        "apc/051d-0002-xs1500m/nut-debug.log",
        "apc/051d-0002-xs1500m/replay.dump",
    ),
    (
        "apc/051d-0003-smart-ups-3000/nut-debug.log",
        "apc/051d-0003-smart-ups-3000/replay.dump",
    ),
    (
        "cyberpower/0764-0501-cp1500avrlcda/nut-debug.log",
        "cyberpower/0764-0501-cp1500avrlcda/replay.dump",
    ),
    (
        "cyberpower/0764-0501-cp1500c/nut-debug.log",
        "cyberpower/0764-0501-cp1500c/replay.dump",
    ),
    (
        "cyberpower/0764-0501-cp1500pfclcd/nut-debug.log",
        "cyberpower/0764-0501-cp1500pfclcd/replay.dump",
    ),
    (
        "cyberpower/0764-0501-cp900epfclcd/nut-debug.log",
        "cyberpower/0764-0501-cp900epfclcd/replay.dump",
    ),
    (
        "cyberpower/0764-0501-ec850lcd/nut-debug.log",
        "cyberpower/0764-0501-ec850lcd/replay.dump",
    ),
    (
        "cyberpower/0764-0501-stseries/nut-debug.log",
        "cyberpower/0764-0501-stseries/replay.dump",
    ),
    (
        "cyberpower/0764-0501-vp1600elcd/nut-debug.log",
        "cyberpower/0764-0501-vp1600elcd/replay.dump",
    ),
    (
        "cyberpower/0764-0601-or2200lcdrt2u/nut-debug.log",
        "cyberpower/0764-0601-or2200lcdrt2u/replay.dump",
    ),
    (
        "cyberpower/0764-0601-or600erm1u/nut-debug.log",
        "cyberpower/0764-0601-or600erm1u/replay.dump",
    ),
    (
        "cyberpower/0764-0601-pr3000elcdsl/nut-debug.log",
        "cyberpower/0764-0601-pr3000elcdsl/replay.dump",
    ),
    (
        "eaton/0463-ffff-3s/nut-debug.log",
        "eaton/0463-ffff-3s/replay.dump",
    ),
    (
        "eaton/0463-ffff-5sc-1538/nut-debug.log",
        "eaton/0463-ffff-5sc-1538/replay.dump",
    ),
    (
        "eaton/0463-ffff-5sc-1583/nut-debug.log",
        "eaton/0463-ffff-5sc-1583/replay.dump",
    ),
    (
        "eaton/0463-ffff-9e/nut-debug.log",
        "eaton/0463-ffff-9e/replay.dump",
    ),
    (
        "eaton/0463-ffff-9px-lithium/nut-debug.log",
        "eaton/0463-ffff-9px-lithium/replay.dump",
    ),
    (
        "eaton/0463-ffff-ellipse-eco/nut-debug.log",
        "eaton/0463-ffff-ellipse-eco/replay.dump",
    ),
    (
        "ibm/04b3-0001-1000va-tower/nut-debug.log",
        "ibm/04b3-0001-1000va-tower/replay.dump",
    ),
    (
        "kstar/09d6-0001-ups-hi/nut-debug.log",
        "kstar/09d6-0001-ups-hi/replay.dump",
    ),
    (
        "idowell/075d-0300-goldenmate-1500-1000w/nut-debug.log",
        "idowell/075d-0300-goldenmate-1500-1000w/replay.dump",
    ),
    (
        "idowell/075d-0300-goldenmate-1500-1200w/nut-debug.log",
        "idowell/075d-0300-goldenmate-1500-1200w/replay.dump",
    ),
    (
        "legrand/1cb0-0032-keor-sp-800/nut-debug.log",
        "legrand/1cb0-0032-keor-sp-800/replay.dump",
    ),
    (
        "legrand/1cb0-0032-keor-sp-800/nut-debug-powerfail.log",
        "legrand/1cb0-0032-keor-sp-800/powerfail.dump",
    ),
    (
        "liebert/10af-0000-gxt4/nut-debug.log",
        "liebert/10af-0000-gxt4/replay.dump",
    ),
    (
        "liebert/10af-0008-gxt3/nut-debug.log",
        "liebert/10af-0008-gxt3/replay.dump",
    ),
    (
        "liebert/10af-0001-psa/nut-debug.log",
        "liebert/10af-0001-psa/replay.dump",
    ),
    (
        "liebert/10af-0002-psi5/nut-debug.log",
        "liebert/10af-0002-psi5/replay.dump",
    ),
    (
        "liebert/10af-0002-psi5/nut-debug-2.log",
        "liebert/10af-0002-psi5/replay-2.dump",
    ),
    (
        "vertiv/10af-0002-edge-li/nut-debug.log",
        "vertiv/10af-0002-edge-li/replay.dump",
    ),
    (
        "vertiv/10af-1000-gxt5/nut-debug.log",
        "vertiv/10af-1000-gxt5/replay.dump",
    ),
    (
        "vertiv/10af-1000-gxt5/nut-debug-2.log",
        "vertiv/10af-1000-gxt5/replay-2.dump",
    ),
    (
        "minuteman/05dd-a011-ed2000rm2u/nut-debug.log",
        "minuteman/05dd-a011-ed2000rm2u/replay.dump",
    ),
    (
        "powerwalker/0764-0601-vi2200rle/nut-debug.log",
        "powerwalker/0764-0601-vi2200rle/replay.dump",
    ),
    (
        "powerwalker/0764-0601-vi500r1u/nut-debug.log",
        "powerwalker/0764-0601-vi500r1u/replay.dump",
    ),
    (
        "powerwalker/06da-ffff-vfi-2000-rt/nut-debug.log",
        "powerwalker/06da-ffff-vfi-2000-rt/replay.dump",
    ),
    (
        "powerwalker/06da-ffff-vi-3000-rt/nut-debug.log",
        "powerwalker/06da-ffff-vi-3000-rt/replay.dump",
    ),
    (
        "powerwalker/06da-ffff-vi-3000-rt/nut-debug-standby.log",
        "powerwalker/06da-ffff-vi-3000-rt/replay-standby.dump",
    ),
    (
        "salicru/06da-ffff-soho-plus-500/nut-debug.log",
        "salicru/06da-ffff-soho-plus-500/replay.dump",
    ),
];

/// Fixtures kept as dumps without their logs: no golden import, but the
/// NUT lines they carry are checked like the golden ones. A dump without
/// NUT lines (a USB capture) checks nothing.
const DUMP_ONLY: &[&str] = &[
    "ever/2e51-0000-eco-pro-avr-cds/replay.dump",
    "powercom/0d9f-0004-bnt-800ap/replay.dump",
    "powercom/0d9f-0004-bnt-800ap/run2.dump",
    "powercom/0d9f-0004-bnt-800ap/run3.dump",
    "powercom/0d9f-0004-bnt-800ap/run4.dump",
    "powercom/0d9f-0004-rpt-800ap/replay.dump",
    "powercom/0d9f-0004-rpt-800ap/run2.dump",
    "powercom/0d9f-0004-spt-1000-ii/replay.dump",
    "powercom/0d9f-0004-spt-1000-ii/run2.dump",
    "tripplite/09ae-3028-smart1500psglcd/replay.dump",
];

#[test]
fn golden_imports() {
    for (log, dump) in GOLDEN {
        let (mut f, _) = import(&read(log));
        assert!(!f.descriptor.is_empty(), "{log}");
        // Only the Windows BX2200MI dump adds header comments after the
        // importer's (its status warning); everything else must be equal.
        if *dump == "apc/051d-0002-bx2200mi/replay-windows.dump" {
            let kept = HidFixture::parse(&read(dump)).unwrap().comments;
            assert!(kept.starts_with(&f.comments), "{dump}: {kept:?}");
            assert!(kept.len() > f.comments.len(), "{dump}: warning gone");
            f.comments = kept;
        }
        assert_eq!(f.write().unwrap(), read(dump), "{log} vs {dump}");
        assert!(!f.strings.contains_key("serial"), "{dump}");
    }
}

/// How a NUT value that differs from the codec's is pinned, so an
/// allowance cannot hide a different fault on the same path.
#[derive(Clone, Copy)]
enum Shape {
    /// NUT logs the field's logical maximum for a raw value outside the
    /// logical range; the codec keeps the raw value and flags it.
    LogicalMax,
    /// NUT clamps an out-of-range raw value to the nearer logical bound and
    /// scales that.
    Clamp,
    /// NUT keeps only the low `n` bits of an out-of-range raw value and
    /// scales that.
    Mask(u32),
    /// A vendor (ff01) field NUT decodes its own way; nothing maps it.
    Reason,
    /// A 32-bit field declared -1..2147483647 that sends all ones: the
    /// codec reads -1, an older NUT logs 0.
    AllOnesZero,
}

/// NUT lines whose value really differs from what the device's own
/// descriptor gives, allowed by fixture and path with the shape and the
/// reason.
const ALLOWED: &[(&str, &str, Shape, &str)] = &[
    (
        "powercom/0d9f-0004-",
        "UPS.Battery.ConfigVoltage",
        Shape::Clamp,
        "declared 3072..12288 while the unit sends the 220 V mains rating; NUT \
         logs the minimum 3072",
    ),
    (
        "powercom/0d9f-0004-",
        "UPS.Battery.Voltage",
        Shape::Clamp,
        "declared 2304..9216, sent as volts and tenths bytes (1562 to 2072); \
         NUT logs the minimum 2304",
    ),
    (
        "powercom/0d9f-0004-",
        "UPS.Battery.Initialized",
        Shape::Mask(2),
        "declared 0..3, raw 13; NUT logs 1, the low 2 bits",
    ),
    (
        "powercom/0d9f-0004-",
        "UPS.PowerSummary.DelayBeforeStartup",
        Shape::Mask(17),
        "32 bit declared 0..99999 holding ASCII digits; NUT logs the low 17 bits",
    ),
    (
        "powercom/0d9f-0004-",
        "UPS.Battery.DelayBeforeStartup",
        Shape::Mask(17),
        "as PowerSummary.DelayBeforeStartup",
    ),
    (
        "powercom/0d9f-0004-",
        "UPS.Output.DelayBeforeStartup",
        Shape::Mask(17),
        "as PowerSummary.DelayBeforeStartup",
    ),
    (
        "apc/051d-0002-xs1400u/",
        "UPS.Input.Voltage",
        Shape::Mask(7),
        "declared 75..140 on a 230 V unit; raw 226, NUT 2.7.4 logs 98, the \
         low 7 bits; apc-hid patches the range",
    ),
    (
        "apc/051d-0002-xs1400u/",
        "UPS.Input.ConfigVoltage",
        Shape::Mask(7),
        "declared 75..140 on a 230 V unit; raw 230, NUT 2.7.4 logs 102",
    ),
    (
        "apc/051d-0002-xs1400u/",
        "UPS.ff860001.ff860026",
        Shape::Clamp,
        "vendor field (unmapped) above its declared maximum",
    ),
    (
        "apc/051d-0002-es850g2/",
        "UPS.ff860001.ff860026",
        Shape::Clamp,
        "vendor field (unmapped) below its declared minimum 16",
    ),
    (
        "cyberpower/0764-0501-cp1500avrlcda/",
        "UPS.Output.Voltage",
        Shape::LogicalMax,
        "the firmware declares logical 136..142 for Output.Voltage (the transfer \
         range leaks into it); raw 118 lies outside, NUT 2.7.4 logs the logical \
         maximum 142 while the codec keeps 118 and flags it out of range",
    ),
    (
        "cyberpower/0764-0501-ec850lcd/",
        "UPS.Output.ConfigActivePower",
        Shape::LogicalMax,
        "the firmware declares logical -1..450 for ConfigActivePower while the \
         unit sends its nameplate 510 W; NUT 2.8.3 skipped its fix \
         on this layout and logs the logical maximum 450",
    ),
    (
        "cyberpower/0764-0601-or2200lcdrt2u/",
        "UPS.Output.ConfigActivePower",
        Shape::Mask(10),
        "declared 0..900 while the unit sends 1320 W; NUT logs 296, the low 10 \
         bits",
    ),
    (
        "cyberpower/0764-0601-or600erm1u/",
        "UPS.Output.Voltage",
        Shape::Clamp,
        "Output.Voltage inherits the high-transfer range 253..271; the unit \
         sends 227 and NUT logs the bound 253",
    ),
    (
        "cyberpower/0764-0601-or600erm1u/",
        "UPS.ff01001d.ff01001b.ff010015",
        Shape::Reason,
        "vendor report 0x29, a 63-byte array; NUT logs 1 where the codec reads 0",
    ),
    (
        "cyberpower/0764-0601-pr3000elcdsl/",
        "UPS.PowerSummary.ConfigVoltage",
        Shape::Mask(8),
        "16 bit declared 0..255, raw 480 (48.0 V); NUT logs 22.4, the low 8 \
         bits",
    ),
    (
        "cyberpower/0764-0601-pr3000elcdsl/",
        "UPS.PowerSummary.Voltage",
        Shape::Mask(8),
        "as ConfigVoltage: raw 480, NUT 22.4",
    ),
    (
        "cyberpower/0764-0601-pr3000elcdsl/",
        "UPS.Input.ConfigVoltage",
        Shape::LogicalMax,
        "declared 0..70 while the unit sends 230; NUT logs 70",
    ),
    (
        "cyberpower/0764-0601-pr3000elcdsl/",
        "UPS.Input.Voltage",
        Shape::LogicalMax,
        "declared 0..70 while the unit sends 225; NUT logs 70",
    ),
    (
        "cyberpower/0764-0601-pr3000elcdsl/",
        "UPS.ff01001d.ff01001b.ff010015",
        Shape::Reason,
        "vendor report 0x29, a 63-byte array; NUT logs 1 where the codec reads 0",
    ),
    // The full dump path, not the fixture directory: the power-fail dump
    // reads 0 V here, which NUT logs as the codec does, so an allowance
    // there would no longer have its shape.
    (
        "legrand/1cb0-0032-keor-sp-800/replay.dump",
        "UPS.PowerConverter.Input.Voltage",
        Shape::Mask(8),
        "16 bit declared 0..255, raw 2371 (237.1 V); NUT logs the low 8 bits \
         at the declared exponent; legrand-keor-sp patches range and exponent \
         (the power-fail dump reads 0 V, which fits)",
    ),
    (
        "legrand/1cb0-0032-",
        "UPS.PowerConverter.Output.Voltage",
        Shape::Mask(8),
        "as Input.Voltage: raw 2408 or 2367, NUT keeps the low 8 bits",
    ),
    (
        "legrand/1cb0-0032-",
        "UPS.PowerConverter.Input.Frequency",
        Shape::Mask(8),
        "16 bit declared 0..255, raw 500 (50.0 Hz); NUT logs 2440, the low 8 \
         bits at exponent 1",
    ),
    (
        "legrand/1cb0-0032-",
        "UPS.PowerConverter.Output.Frequency",
        Shape::Mask(8),
        "as Input.Frequency: raw 500 or 501, NUT logs 2440 or 2450",
    ),
    (
        "legrand/1cb0-0032-",
        "UPS.PowerConverter.Output.HighVoltageTransfer",
        Shape::Mask(8),
        "16 bit declared 0..255, raw 280 V; NUT logs 24, the low 8 bits",
    ),
    (
        "eaton/0463-ffff-5sc-1538/",
        "UPS.PowerSummary.DelayBeforeShutdown",
        Shape::AllOnesZero,
        "declared -1..2147483647 and sent as ff ff ff ff (-1, no timer \
         running); NUT 2.7.4 logs 0, the 2.8.0 log of the other 5SC logs -1",
    ),
    (
        "eaton/0463-ffff-5sc-1538/",
        "UPS.PowerSummary.DelayBeforeStartup",
        Shape::AllOnesZero,
        "as DelayBeforeShutdown: raw -1, NUT 2.7.4 logs 0",
    ),
    (
        "liebert/10af-0001-psa/",
        "UPS.PowerSummary.RunTimeToEmpty",
        Shape::Mask(7),
        "16 bit declared 0..100, raw 800 (seconds); NUT logs 32, the low 7 bits",
    ),
    (
        "powerwalker/0764-0601-vi2200rle/",
        "UPS.Output.Voltage",
        Shape::Mask(8),
        "16 bit declared 0..255 (1-byte LogMax 0xff), raw 2335 (233.5 V); NUT \
         logs 3.1, the low 8 bits",
    ),
    (
        "powerwalker/0764-0601-vi2200rle/",
        "UPS.ff010004.ff010024.ff0100d0",
        Shape::Reason,
        "vendor field; NUT logs 0.1 for raw 5 (the codec 0.5)",
    ),
    (
        "powerwalker/0764-0601-vi2200rle/",
        "UPS.ff010004.ff010024.ff0100d1",
        Shape::Reason,
        "vendor field; NUT logs 0 for raw 6 (the codec 0.6)",
    ),
    (
        "powerwalker/0764-0601-vi500r1u/",
        "UPS.Input.ConfigVoltage",
        Shape::LogicalMax,
        "declared 0..0 while the unit sends 230; NUT logs 0",
    ),
    (
        "powerwalker/0764-0601-vi500r1u/",
        "UPS.ff010004.ff010024.CPSFirmwareVersion",
        Shape::Reason,
        "vendor field; NUT logs 0.1 for raw 5 (the codec 0.5)",
    ),
    (
        "powerwalker/0764-0601-vi500r1u/",
        "UPS.ff010004.ff010024.ff0100d1",
        Shape::Reason,
        "vendor field; NUT logs 0 for raw 6 (the codec 0.6)",
    ),
    (
        "powerwalker/06da-ffff-vfi-2000-rt/",
        "UPS.PowerSummary.DelayBeforeShutdown",
        Shape::AllOnesZero,
        "raw -1 (no timer running), NUT 2.7.4 logs 0",
    ),
    (
        "powerwalker/06da-ffff-vfi-2000-rt/",
        "UPS.PowerSummary.DelayBeforeStartup",
        Shape::AllOnesZero,
        "raw -1 (no timer running), NUT 2.7.4 logs 0",
    ),
    (
        "powerwalker/06da-ffff-vfi-2000-rt/",
        "UPS.OutletSystem.Outlet.[2].DelayBeforeShutdown",
        Shape::AllOnesZero,
        "raw -1 (no timer running), NUT 2.7.4 logs 0",
    ),
    (
        "powerwalker/06da-ffff-vfi-2000-rt/",
        "UPS.OutletSystem.Outlet.[3].DelayBeforeShutdown",
        Shape::AllOnesZero,
        "raw -1 (no timer running), NUT 2.7.4 logs 0",
    ),
    (
        "powerwalker/06da-ffff-vfi-2000-rt/",
        "UPS.OutletSystem.Outlet.[2].DelayBeforeStartup",
        Shape::AllOnesZero,
        "raw -1 (no timer running), NUT 2.7.4 logs 0",
    ),
    (
        "powerwalker/06da-ffff-vfi-2000-rt/",
        "UPS.OutletSystem.Outlet.[3].DelayBeforeStartup",
        Shape::AllOnesZero,
        "raw -1 (no timer running), NUT 2.7.4 logs 0",
    ),
    (
        "powerwalker/06da-ffff-vfi-2000-rt/",
        "UPS.OutletSystem.Outlet.[2].ShutdownTimer",
        Shape::LogicalMax,
        "vendor timer (ffff:005d) declared 0..2147483647, sent as ff ff ff ff; \
         NUT logs the logical maximum",
    ),
    (
        "powerwalker/06da-ffff-vfi-2000-rt/",
        "UPS.OutletSystem.Outlet.[3].ShutdownTimer",
        Shape::LogicalMax,
        "as Outlet.[2].ShutdownTimer",
    ),
    (
        "powerwalker/06da-ffff-vi-3000-rt/",
        "UPS.OutletSystem.Outlet.[2].ffff005d",
        Shape::LogicalMax,
        "vendor timer declared 0..2147483647, sent as ff ff ff ff; NUT logs \
         the logical maximum (both dumps)",
    ),
    (
        "powerwalker/06da-ffff-vi-3000-rt/",
        "UPS.OutletSystem.Outlet.[3].ffff005d",
        Shape::LogicalMax,
        "as Outlet.[2].ffff005d (both dumps)",
    ),
    (
        "salicru/06da-ffff-soho-plus-500/",
        "UPS.PowerSummary.DelayBeforeShutdown",
        Shape::AllOnesZero,
        "raw -1 (no timer running), NUT 2.7.4 logs 0",
    ),
    (
        "salicru/06da-ffff-soho-plus-500/",
        "UPS.PowerSummary.DelayBeforeStartup",
        Shape::AllOnesZero,
        "raw -1 (no timer running), NUT 2.7.4 logs 0",
    ),
    (
        "vertiv/10af-1000-gxt5/",
        "UPS.PowerSummary.Temperature",
        Shape::LogicalMax,
        "declared 0..65534, raw 0xffff (no sensor value); NUT logs 65534",
    ),
];

/// Dumps whose NUT logs out-of-range values in no single shape (the old
/// NUT behind them masks most to the low bit of a logical maximum of 1,
/// clamps others): their out-of-range values are not compared, every
/// in-range value is.
const OUT_OF_RANGE_UNCHECKED: &[(&str, &str)] = &[
    (
        "liebert/10af-0000-gxt4/",
        "NUT 2.7.4; most fields declare logical maximum 1",
    ),
    (
        "liebert/10af-0008-gxt3/",
        "NUT 2.7.2; most fields declare logical maximum 1",
    ),
];

/// NUT's `Value` is the physical value in SI units (the codec's `si`), not
/// the logical one: the check compares against `si`, and some values tell
/// the two apart.
#[test]
fn nut_values_match_the_driver_codec() {
    let mut checked = 0;
    let mut physical_only = 0;
    let mut old_nut_oor = vec![0usize; OUT_OF_RANGE_UNCHECKED.len()];
    let mut bad = Vec::new();
    let dumps = GOLDEN
        .iter()
        .map(|(_, d)| *d)
        .chain(DUMP_ONLY.iter().copied());
    for dump in dumps {
        let f = HidFixture::parse(&read(dump)).unwrap();
        let desc = parse(&f.descriptor).unwrap();
        for n in &f.nut {
            // The section of the line's own kind, else the other one (a
            // polled report the descriptor declares only as Input).
            let (own, other) = if n.kind == ReportKind::Input {
                (&f.input, &f.feature)
            } else {
                (&f.feature, &f.input)
            };
            let report = own
                .get(&n.report_id)
                .or_else(|| other.get(&n.report_id))
                .unwrap();
            let Some(field) = desc.fields.iter().find(|x| {
                x.kind == n.kind
                    && x.report_id == n.report_id
                    && x.bit_offset == n.offset
                    && x.bit_size == n.size
            }) else {
                // An array item (the EVER's vendor reports 0xfd to 0xff):
                // NUT names one element, the codec decodes no variable.
                if desc
                    .arrays
                    .iter()
                    .any(|a| a.kind == n.kind && a.report_id == n.report_id)
                {
                    continue;
                }
                bad.push(format!("{dump}: no field for {n:?}"));
                continue;
            };
            let d = decode(field, report).unwrap();
            let want = n.value_f64().unwrap();
            let close = |x: f64| (x - want).abs() <= want.abs().max(1.0) * 1e-5;
            let ok = close(d.si);
            #[allow(clippy::cast_precision_loss)]
            if ok && !close(d.raw as f64) {
                physical_only += 1;
            }
            let unchecked = OUT_OF_RANGE_UNCHECKED
                .iter()
                .position(|(f, _)| dump.starts_with(f));
            if let Some(i) = unchecked.filter(|_| !ok && d.out_of_range) {
                old_nut_oor[i] += 1;
                continue;
            }
            let shape = ALLOWED
                .iter()
                .find(|(file, path, _, _)| dump.starts_with(file) && *path == n.path)
                .map(|(_, _, shape, _)| *shape);
            let outside = d.out_of_range
                && (d.raw < field.logical_min || d.raw > field.logical_max)
                && d.raw == rupsd_driver_hid::codec::extract_raw(field, report).unwrap();
            // The SI value of raw `r` in this field.
            let si_of = |r: i64| {
                let mut copy = report.clone();
                rupsd_driver_hid::codec::insert_raw(field, &mut copy, r).ok()?;
                decode(field, &copy).ok().map(|x| x.si)
            };
            #[allow(clippy::cast_precision_loss)]
            let fits = match shape {
                None => true,
                Some(Shape::LogicalMax) => outside && close(field.logical_max as f64),
                Some(Shape::Clamp) => {
                    outside
                        && si_of(d.raw.clamp(field.logical_min, field.logical_max))
                            .is_some_and(close)
                }
                Some(Shape::Mask(bits)) => {
                    outside && si_of(d.raw & ((1i64 << bits) - 1)).is_some_and(close)
                }
                Some(Shape::Reason) => n.path.contains(".ff01"),
                Some(Shape::AllOnesZero) => {
                    field.bit_size == 32 && field.logical_min == -1 && d.raw == -1 && want == 0.0
                }
            };
            let allowed = shape.is_some();
            if allowed && (ok || !fits) {
                bad.push(format!(
                    "{dump}: allowed {} no longer has its shape (NUT {}, raw {})",
                    n.path, n.value, d.raw
                ));
            }
            if !ok && !allowed {
                bad.push(format!(
                    "{dump}: {} {:?} {:#04x}@{}: NUT {} raw {} physical {} si {}",
                    n.path, n.kind, n.report_id, n.offset, n.value, d.raw, d.physical, d.si
                ));
            }
            checked += 1;
        }
    }
    assert!(
        bad.is_empty(),
        "{} mismatches:\n{}",
        bad.len(),
        bad.join("\n")
    );
    assert!(checked > 200, "{checked}");
    // Each listed dump still has such values, so no entry goes stale.
    for ((f, _), n) in OUT_OF_RANGE_UNCHECKED.iter().zip(&old_nut_oor) {
        assert!(*n >= 2, "{f}: {n} unchecked values");
    }
    assert!(
        physical_only >= 5,
        "{physical_only} values tell logical from physical"
    );
}

proptest! {
    #[test]
    fn mangled_real_lines_never_panic(
        cut in 0usize..200,
        picks in proptest::collection::vec(0usize..32, 0..24),
        junk in "[ 0-9a-fx:()=>\\[\\]DReportPath,]{0,20}",
    ) {
        let lines: Vec<&str> = LINUX.lines().chain(CPS.lines()).chain(WINDOWS.lines()).collect();
        let mut text = String::new();
        for p in picks {
            let l = lines[p % lines.len()];
            let end = l.char_indices().nth(cut).map_or(l.len(), |(i, _)| i);
            text.push_str(&l[..end]);
            text.push_str(&junk);
            text.push('\n');
        }
        let _ = import_nut_log(&text, NutImportOptions::default());
    }

    #[test]
    fn random_text_never_panics(s in "\\PC{0,400}") {
        let _ = import_nut_log(&s, NutImportOptions::default());
    }
}
