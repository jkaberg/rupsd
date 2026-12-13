//! Acceptance tests for the fixture format, importer and replay.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use proptest::prelude::*;
use rupsd_driver_hid::codec::{decode, encode_physical, insert_raw};
use rupsd_driver_hid::descriptor::{ReportKind, parse};
use rupsd_driver_hid::fixture::{ErrKind, FixtureErrorKind, HidFixture, MAX_TIMED};
use rupsd_driver_hid::replay::{ReplayTransport, TransportError};
use sha2::{Digest, Sha256};

fn root(rel: &str) -> String {
    format!("{}/../../fixtures/{rel}", env!("CARGO_MANIFEST_DIR"))
}

fn fixture(rel: &str) -> String {
    std::fs::read_to_string(root(rel)).unwrap()
}

fn hex(s: &str) -> Vec<u8> {
    s.split_whitespace()
        .map(|b| u8::from_str_radix(b, 16).unwrap())
        .collect()
}

const APC: &str = "apc/051d-0002-xs1500m/replay.dump";

/// Parser test input in the legacy single-line-header format, written for
/// this test. It is not device evidence.
const LEGACY: &str = "051d:0002 Some(\"Legacy Test UPS  \") usage_page=0x84 usage=0x4\n\
DESC 4 bytes\n\
05 84 09 04\n\
FEAT 06: 06 00 00 08\n\
FEAT 1b: 1b 00\n";
const PPC: &str = "powerwalker/06da-ffff-vi-1200-shl/replay.dump";

#[test]
fn legacy_header_imports_unchanged() {
    let f = HidFixture::parse(LEGACY).unwrap();
    assert_eq!(f.usb, Some((0x051d, 0x0002)));
    assert_eq!(f.bcd_device, None);
    assert_eq!(f.strings["product"], "Legacy Test UPS  ");
    assert_eq!(f.descriptor, vec![5, 0x84, 9, 4]);
    assert_eq!(f.feature[&6], vec![6, 0, 0, 8]);
    assert_eq!(f.feature[&0x1b], vec![0x1b, 0]);
    assert_eq!(f.feature.len(), 2);
}

#[test]
fn round_trips_both_fixtures() {
    for rel in [APC, PPC] {
        let f = HidFixture::parse(&fixture(rel)).unwrap();
        let text = f.write().unwrap();
        assert!(text.starts_with("rupsd-dump v1\ndriver hid\n"));
        assert_eq!(HidFixture::parse(&text).unwrap(), f, "{rel}");
    }
}

const HEAD: &str = "rupsd-dump v1\ndriver hid\n";

#[test]
fn v1_header_comments_unknown_err_time() {
    let text = format!(
        "{HEAD}# note\nusb 06da:ffff\nbcdDevice 0x0003\nstrings {{\"product\":\"Offline UPS\"}}\n\
         port 1-5\nFUTURE 1 2 3\nDESC 4 bytes\n05 84 09 04\nFEAT 06: 06 00 00 08\n\
         INPUT 03: 03 01 00\nERR 1b: stall\nERR 1c: timeout\nERR INPUT 03: stall\n\
         TIME 1200 FEAT 06\nTIME 5 INPUT 03\n"
    );
    let f = HidFixture::parse(&text).unwrap();
    assert_eq!(f.usb, Some((0x06da, 0xffff)));
    assert_eq!(f.bcd_device, Some(3));
    assert_eq!(f.strings["product"], "Offline UPS");
    assert_eq!(f.port.as_deref(), Some("1-5"));
    assert_eq!(f.descriptor, vec![5, 0x84, 9, 4]);
    assert_eq!(f.input[&3], vec![3, 1, 0]);
    assert_eq!(f.errors[&(ReportKind::Feature, 0x1b)], ErrKind::Stall);
    assert_eq!(f.errors[&(ReportKind::Feature, 0x1c)], ErrKind::Timeout);
    assert_eq!(f.errors[&(ReportKind::Input, 3)], ErrKind::Stall);
    assert_eq!(
        f.timed,
        vec![(1200, ReportKind::Feature, 6), (5, ReportKind::Input, 3)]
    );
    assert_eq!(f.comments, vec!["# note"]);
    assert_eq!(f.unknown_lines, vec!["FUTURE 1 2 3"]);
    assert_eq!(HidFixture::parse(&f.write().unwrap()).unwrap(), f);
}

#[test]
fn rejects_malformed() {
    let bad = |body: &str| HidFixture::parse(&format!("{HEAD}{body}")).is_err();
    assert!(bad("DESC 4 bytes\n05 84 09\n"), "short descriptor");
    assert!(bad("DESC 2 bytes\n05 84 09\n"), "long descriptor");
    assert!(bad("DESC 4 bytes\n"), "missing hex line");
    assert!(bad("FEAT 06: 07 00\n"), "id mismatch");
    assert!(bad("FEAT 06:\n"), "empty report");
    assert!(bad("FEAT zz: zz\n"), "bad hex");
    assert!(bad("FEAT 06: 06\nFEAT 06: 06\n"), "duplicate");
    assert!(bad("ERR zz: stall\n"), "bad err id");
    assert!(bad("ERR 1b\n"), "no colon");
    assert!(bad("TIME x FEAT 06\n"), "bad time");
    assert!(bad("usb 06da\n"), "bad usb");
    assert!(HidFixture::parse("rupsd-dump v2\ndriver hid\n").is_err());
    assert!(HidFixture::parse("rupsd-dump v1\ndriver other\n").is_err());
    assert!(HidFixture::parse("").is_err());
    assert!(
        HidFixture::parse(&"x".repeat(5 << 20)).is_err(),
        "size bound"
    );
}

#[test]
fn replay_serves_apc() {
    let t = ReplayTransport::new(HidFixture::parse(&fixture(APC)).unwrap());
    assert_eq!(t.report_descriptor().len(), 1049);
    assert_eq!(
        t.get_report(ReportKind::Feature, 6, 64).unwrap(),
        vec![6, 0, 0, 8]
    );
    assert_eq!(t.get_report(ReportKind::Feature, 6, 2).unwrap(), vec![6, 0]);
    assert_eq!(t.identity().usb, Some((0x051d, 2)));
    assert_eq!(
        t.get_report(ReportKind::Feature, 0xee, 8),
        Err(TransportError::NoSuchReport {
            kind: ReportKind::Feature,
            id: 0xee
        })
    );
}

#[test]
fn replay_errors_and_timing() {
    let text = format!(
        "{HEAD}FEAT 06: 06 00\nERR 1b: stall\nERR 06: timeout\nERR INPUT 02: timeout\nTIME 7 FEAT 06\n"
    );
    let t = ReplayTransport::new(HidFixture::parse(&text).unwrap());
    assert_eq!(
        t.get_report(ReportKind::Feature, 0x1b, 8),
        Err(TransportError::Stall)
    );
    assert_eq!(
        t.get_report(ReportKind::Feature, 6, 8),
        Err(TransportError::Timeout),
        "ERR wins over data"
    );
    assert_eq!(
        t.get_report(ReportKind::Input, 2, 8),
        Err(TransportError::Timeout)
    );
    assert_eq!(t.timed(), &[(7, ReportKind::Feature, 6)]);
}

#[test]
fn ppc_replay_matches_nut_tree() {
    let f = HidFixture::parse(&fixture(PPC)).unwrap();
    assert_eq!(f.usb, Some((0x06da, 0xffff)));
    assert_eq!(f.bcd_device, Some(3));
    assert_eq!(f.strings["manufacturer"], "PPC");
    assert_eq!(f.strings["product"], "Offline UPS");
    assert_eq!(f.strings["serial"], "000000000   ");
    assert_eq!(f.descriptor.len(), 495);
    assert_eq!(
        format!("{:x}", Sha256::digest(&f.descriptor)),
        "2199a4b38981297669691b6f0ce1b662bbfb72bdbd0173329520d144b46db733"
    );
    assert!(fixture(PPC).contains("# synthetic: built from nut-debug3-excerpt.log"));
    let d = parse(&f.descriptor).unwrap();
    let mut checked = 0;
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
        let field = d
            .fields
            .iter()
            .find(|x| x.kind == ReportKind::Feature && x.report_id == id && x.bit_offset == off)
            .unwrap();
        assert_eq!(field.bit_size, size);
        assert_eq!(
            field.path().as_str().replace("ffff:", "ffff"),
            path.trim(),
            "path"
        );
        let got = decode(field, &f.feature[&id]).unwrap().si;
        assert!(
            (got - want).abs() <= 1e-9 * want.abs().max(1.0),
            "{path}: {got} vs {want}"
        );
        checked += 1;
    }
    assert_eq!(checked, 34);
}

/// Generator for `replay.dump`: `RUPSD_REGEN=1 cargo test -p rupsd-driver-hid
/// --test fixture_fixtures ppc_replay_is_current` rewrites the file.
fn build_ppc() -> String {
    let desc = hex(&fixture(
        "powerwalker/06da-ffff-vi-1200-shl/report-descriptor.hex",
    ));
    let d = parse(&desc).unwrap();
    let mut f = HidFixture {
        usb: Some((0x06da, 0xffff)),
        bcd_device: Some(3),
        descriptor: desc,
        ..HidFixture::default()
    };
    for (k, v) in [
        ("manufacturer", "PPC"),
        ("product", "Offline UPS"),
        ("serial", "000000000   "),
    ] {
        f.strings.insert(k.into(), v.into());
    }
    f.comments.push(
        "# synthetic: built from nut-debug3-excerpt.log raw bytes and nut-hid-tree.txt values; \
         replace with the first real rupsd dump"
            .into(),
    );
    for id in d.report_ids(ReportKind::Feature) {
        let len = d.report_len_bytes(ReportKind::Feature, id).unwrap() as usize + 1;
        let mut r = vec![0u8; len];
        r[0] = id;
        f.feature.insert(id, r);
    }
    for line in fixture("powerwalker/06da-ffff-vi-1200-shl/nut-hid-tree.txt").lines() {
        let rest = line.split_once("Feature").unwrap().1;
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
        let want: f64 = num("value=").parse().unwrap();
        let field = d
            .fields
            .iter()
            .find(|x| x.kind == ReportKind::Feature && x.report_id == id && x.bit_offset == off)
            .unwrap();
        let raw = encode_physical(field, want).unwrap();
        insert_raw(field, f.feature.get_mut(&id).unwrap(), raw).unwrap();
    }
    for id in [1u8, 6, 0x2d] {
        let shape = |k: ReportKind| {
            d.fields
                .iter()
                .filter(|x| x.kind == k && x.report_id == id)
                .map(|x| (x.bit_offset, x.bit_size, x.usage))
                .collect::<Vec<_>>()
        };
        if !shape(ReportKind::Input).is_empty()
            && shape(ReportKind::Input) == shape(ReportKind::Feature)
        {
            f.input.insert(id, f.feature[&id].clone());
        }
    }
    f.write().unwrap()
}

#[test]
fn ppc_replay_is_current() {
    let want = build_ppc();
    if std::env::var_os("RUPSD_REGEN").is_some() {
        std::fs::write(root(PPC), &want).unwrap();
    }
    assert_eq!(fixture(PPC), want, "run with RUPSD_REGEN=1 to regenerate");
}

#[test]
fn new_forms_of_known_keywords_are_kept() {
    let text = format!(
        "{HEAD}ERR 1b: io\nERR OUTPUT 1b: stall\nTIME 5 OUTPUT 06\n\
         strings {{\"product\":\"P\",\"serial\":null,\"langid\":1033,\"x\":[1],\"o\":{{}}}}\n"
    );
    let f = HidFixture::parse(&text).unwrap();
    assert_eq!(
        f.unknown_lines,
        vec!["ERR 1b: io", "ERR OUTPUT 1b: stall", "TIME 5 OUTPUT 06"]
    );
    assert!(f.errors.is_empty() && f.timed.is_empty());
    assert_eq!(f.strings.len(), 1);
    assert_eq!(f.strings["product"], "P");
    assert_eq!(HidFixture::parse(&f.write().unwrap()).unwrap(), f);
}

#[test]
fn legacy_header_none_and_escapes() {
    let f = HidFixture::parse("051d:0002 None usage_page=ff usage=1\n").unwrap();
    assert_eq!(f.usb, Some((0x051d, 2)));
    assert!(f.strings.is_empty());
    let f = HidFixture::parse(
        "051d:0002 Some(\"a\\\"b\\\\c\\n\\t\\0\\u{e9}\\u{1f600})\") usage_page=1\n",
    )
    .unwrap();
    assert_eq!(f.strings["product"], "a\"b\\c\n\t\0\u{e9}\u{1f600})");
    for bad in [
        "051d:0002 Some(\"a\\qb\")\n",
        "051d:0002 Some(\"a\\u{zz}\")\n",
        "051d:0002 Some(\"a\\u{110000}\")\n",
        "051d:0002 Some(\"abc\n",
        "051d:0002 Some(\"abc\\\")\n",
        "051d:0002 Some(\"a\"x\n",
    ] {
        let e = HidFixture::parse(bad).unwrap_err();
        assert_eq!(e.kind, FixtureErrorKind::BadHeader, "{bad}");
    }
}

#[test]
fn legacy_product_merges_with_strings_line() {
    let head = "051d:0002 Some(\"Old\") usage_page=1\n";
    let f = HidFixture::parse(&format!("{head}strings {{\"serial\":\"S\"}}\n")).unwrap();
    assert_eq!(f.strings["product"], "Old");
    assert_eq!(f.strings["serial"], "S");
    let f = HidFixture::parse(&format!("{head}strings {{\"product\":\"Old\"}}\n")).unwrap();
    assert_eq!(f.strings["product"], "Old");
    assert!(HidFixture::parse(&format!("{head}strings {{\"product\":\"New\"}}\n")).is_err());
}

#[test]
fn write_rejects_unfaithful_values() {
    let base = || HidFixture::default();
    let mut cases = Vec::new();
    for port in ["a\nb", "a\rb", "", " x"] {
        let mut f = base();
        f.port = Some(port.into());
        cases.push(f);
    }
    for c in ["no hash", "# a\nb", "# a\rb", "# x ", ""] {
        let mut f = base();
        f.comments.push(c.into());
        cases.push(f);
    }
    for u in ["A\nB", "FEAT 06: 07", "# c", ""] {
        let mut f = base();
        f.unknown_lines.push(u.into());
        cases.push(f);
    }
    for f in &cases {
        assert!(f.write().is_err(), "{f:?}");
    }
    let mut ok = base();
    ok.strings.insert("a\nb".into(), "c\nd\"".into());
    ok.comments.push("# fine".into());
    ok.unknown_lines.push("ERR 1b: io".into());
    assert_eq!(HidFixture::parse(&ok.write().unwrap()).unwrap(), ok);
}

#[test]
fn replay_dump_feat_bytes_match_first_nut_read() {
    let f = HidFixture::parse(&fixture(PPC)).unwrap();
    let mut first = std::collections::BTreeMap::new();
    for l in fixture("powerwalker/06da-ffff-vi-1200-shl/nut-debug3-excerpt.log").lines() {
        if let Some((_, b)) = l
            .split_once("Report[get]:")
            .and_then(|(_, r)| r.split_once("=>"))
        {
            let b = hex(b);
            first.entry(b[0]).or_insert(b);
        }
    }
    assert!(!first.is_empty());
    for (id, b) in first {
        assert_eq!(f.feature[&id], b, "id {id:#04x}");
    }
}

#[test]
fn oversized_input_is_rejected_cheaply() {
    let bad = |body: &str| HidFixture::parse(&format!("{HEAD}{body}")).unwrap_err();
    bad("DESC 99999999 bytes\n00\n");
    let blob = vec!["00"; 65_536].join(" ");
    bad(&format!("DESC 65536 bytes\n{blob}\n"));
    bad(&format!("FEAT 00: {blob}\n"));
    let times = "TIME 1 FEAT 06\n".repeat(MAX_TIMED + 1);
    let e = bad(&times);
    assert_eq!(e.kind, FixtureErrorKind::Limit("TIME lines"));
    let ok = "TIME 1 FEAT 06\n".repeat(MAX_TIMED);
    assert_eq!(
        HidFixture::parse(&format!("{HEAD}{ok}"))
            .unwrap()
            .timed
            .len(),
        MAX_TIMED
    );
}

#[test]
fn get_report_zero_len_and_output_kind() {
    let t = ReplayTransport::new(HidFixture::parse(&format!("{HEAD}FEAT 06: 06 00\n")).unwrap());
    assert_eq!(
        t.get_report(ReportKind::Feature, 6, 0).unwrap(),
        Vec::<u8>::new()
    );
    assert_eq!(
        t.get_report(ReportKind::Output, 6, 8),
        Err(TransportError::NoSuchReport {
            kind: ReportKind::Output,
            id: 6
        })
    );
}

proptest! {
    #[test]
    fn random_text_never_panics(s in "\\PC{0,400}") {
        let _ = HidFixture::parse(&s);
        let _ = HidFixture::parse(&format!("{HEAD}{s}"));
    }

    #[test]
    fn random_lines_never_panic(
        lines in proptest::collection::vec(
            "(DESC|FEAT|INPUT|ERR|TIME|usb|bcdDevice|strings|port|#)?[ 0-9a-fx:{}\"]{0,30}", 0..12)
    ) {
        let _ = HidFixture::parse(&format!("{HEAD}{}", lines.join("\n")));
    }
}
