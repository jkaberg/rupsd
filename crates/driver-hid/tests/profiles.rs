//! CI check 4: the embedded profile database is clean, tie-free and backed
//! by fixtures.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::collections::BTreeMap;
use std::time::Duration;

use rupsd_driver_hid::descriptor::parse;
use rupsd_driver_hid::fixture::HidFixture;
use rupsd_driver_hid::patch::{self, DescriptorPatch};
use rupsd_driver_hid::profiles::{EMBEDDED, HidIdentity, HidMatcher, driver_spec};
use rupsd_driver_hid::readout::read_all;
use rupsd_driver_hid::replay::ReplayTransport;
use rupsd_model::profile_db::{How, Origin, ProfileDb, SelectionError, select};
use rupsd_model::registry::Registry;
use rupsd_model::variables::{Layer, Pipeline};
use rupsd_types::BootTime;
use serde_json::{Value, json};

const ROOT: &str = env!("CARGO_MANIFEST_DIR");

fn db() -> ProfileDb {
    let src: Vec<_> = EMBEDDED
        .iter()
        .map(|(n, t)| (Origin::Embedded, *n, *t))
        .collect();
    ProfileDb::new(&[driver_spec()], &src)
}

/// Whether `name` is a fixture file the replay reads: `*.dump`.
fn is_dump(name: &str) -> bool {
    name.ends_with(".dump")
}

/// The dump files in one fixture directory (relative to the repository
/// root), sorted.
fn dumps_in(dir: &str) -> Vec<String> {
    let base = format!("{ROOT}/../../{}", dir.trim_end_matches('/'));
    let mut out: Vec<String> = std::fs::read_dir(&base)
        .unwrap_or_else(|e| panic!("{dir}: {e}"))
        .flatten()
        .filter(|e| e.path().is_file())
        .filter_map(|e| e.file_name().to_str().map(str::to_owned))
        .filter(|n| is_dump(n))
        .map(|n| format!("{}/{n}", dir.trim_end_matches('/')))
        .collect();
    out.sort();
    out
}

/// Parse one dump file, relative to the repository root.
fn fixture_file(file: &str) -> HidFixture {
    let t = std::fs::read_to_string(format!("{ROOT}/../../{file}"))
        .unwrap_or_else(|e| panic!("{file}: {e}"));
    HidFixture::parse(&t).unwrap_or_else(|e| panic!("{file}: {e:?}"))
}

/// A fixture directory's main dump: `replay.dump` if present, else its
/// only dump file. A directory with none, or with several and no
/// `replay.dump`, is a test error rather than a silent pick.
fn fixture(dir: &str) -> HidFixture {
    let files = dumps_in(dir);
    let main = files
        .iter()
        .find(|f| f.ends_with("/replay.dump"))
        .or(if files.len() == 1 {
            files.first()
        } else {
            None
        })
        .unwrap_or_else(|| panic!("{dir}: no single main dump in {files:?}"));
    fixture_file(main)
}

fn ident(f: &HidFixture) -> HidIdentity {
    HidIdentity::from_fixture(f).unwrap()
}

/// Every `*.yaml` under `profiles/`, relative to it, sorted.
fn profiles_on_disk() -> Vec<String> {
    fn walk(dir: &std::path::Path, base: &std::path::Path, out: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, base, out);
            } else if p.extension().is_some_and(|x| x == "yaml") {
                let rel = p.strip_prefix(base).unwrap();
                out.push(rel.to_str().unwrap().replace('\\', "/"));
            }
        }
    }
    let base = std::path::PathBuf::from(format!("{ROOT}/../../profiles"));
    let mut out = Vec::new();
    walk(&base, &base, &mut out);
    out.sort();
    out
}

#[test]
fn embedded_equals_directory_and_loads_clean() {
    let on_disk = profiles_on_disk();
    let embedded: Vec<String> = EMBEDDED.iter().map(|(n, _)| (*n).to_string()).collect();
    assert_eq!(on_disk, embedded, "EMBEDDED is sorted and complete");
    for (n, t) in EMBEDDED {
        let disk = std::fs::read_to_string(format!("{ROOT}/../../profiles/{n}")).unwrap();
        assert_eq!(&disk, t, "{n}");
    }
    let d = db();
    assert!(d.errors().is_empty(), "{:?}", d.errors());
    assert!(d.warnings().is_empty(), "{:?}", d.warnings());
    assert_eq!(d.profiles().count(), EMBEDDED.len());
}

fn is_slug(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

#[test]
fn a_profile_sits_at_brand_slash_id_yaml() {
    for (n, t) in EMBEDDED {
        let parts: Vec<&str> = n.split('/').collect();
        assert_eq!(parts.len(), 2, "{n}: want profiles/<brand>/<id>.yaml");
        assert!(is_slug(parts[0]), "{n}: brand is not [a-z0-9-]+");
        let stem = parts[1].strip_suffix(".yaml").unwrap();
        let p = rupsd_model::profile::Profile::from_yaml(t).unwrap();
        assert_eq!(stem, p.id, "{n}: file name is not the profile id");
    }
}

#[test]
fn profile_ids_are_unique_across_the_tree() {
    let mut seen: BTreeMap<String, &str> = BTreeMap::new();
    for (n, t) in EMBEDDED {
        let p = rupsd_model::profile::Profile::from_yaml(t).unwrap();
        if let Some(other) = seen.insert(p.id.clone(), n) {
            panic!("id {} in both {other} and {n}", p.id);
        }
    }
}

fn num16(v: &Value) -> u16 {
    u16::try_from(v.as_u64().unwrap()).unwrap()
}

fn pids_of(m: &Value) -> Vec<u16> {
    match &m["usb"]["pid"] {
        Value::Array(a) => a.iter().map(num16).collect(),
        Value::Null => vec![],
        v => vec![num16(v)],
    }
}

fn put<T: PartialEq>(slot: &mut Option<T>, v: T) -> bool {
    match slot {
        Some(old) if *old != v => false,
        _ => {
            *slot = Some(v);
            true
        }
    }
}

/// Union of several match blocks as one identity at `pid`; `None` when
/// their values conflict.
fn union_identity(blocks: &[&Value], pid: u16) -> Option<HidIdentity> {
    let mut vid = None;
    let mut bcd = None;
    let mut sha: Option<String> = None;
    let mut strings: BTreeMap<String, String> = BTreeMap::new();
    for m in blocks {
        if let Some(v) = m["usb"].get("vid")
            && !put(&mut vid, num16(v))
        {
            return None;
        }
        if let Some(v) = m.get("bcd_device")
            && !put(&mut bcd, num16(v))
        {
            return None;
        }
        if let Some(v) = m.get("descriptor_sha256")
            && !put(&mut sha, v.as_str().unwrap().to_string())
        {
            return None;
        }
        if let Some(o) = m.get("strings").and_then(Value::as_object) {
            for (k, v) in o {
                let v = v.as_str().unwrap().to_string();
                if strings
                    .insert(k.clone(), v.clone())
                    .is_some_and(|old| old != v)
                {
                    return None;
                }
            }
        }
    }
    Some(HidIdentity {
        vid: vid.unwrap_or(0x06da),
        pid,
        bcd_device: bcd,
        strings,
        descriptor_sha256: sha,
    })
}

fn match_blocks(d: &ProfileDb) -> Vec<(String, Value)> {
    d.profiles()
        .filter(|p| !p.is_abstract)
        .filter_map(|p| p.own_match().map(|m| (p.id.clone(), m.clone())))
        .collect()
}

fn pid_list(blocks: &[(String, Value)]) -> Vec<u16> {
    let mut pids: Vec<u16> = blocks.iter().flat_map(|(_, m)| pids_of(m)).collect();
    pids.extend([0x0001, 0xfffe]);
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// Selects for every union of `groups` at every pid; returns the first tie.
fn first_tie(d: &ProfileDb, groups: &[Vec<&(String, Value)>]) -> Option<String> {
    let all: Vec<(String, Value)> = match_blocks(d);
    let pids = pid_list(&all);
    for g in groups {
        let blocks: Vec<&Value> = g.iter().map(|(_, m)| m).collect();
        for pid in &pids {
            let Some(id) = union_identity(&blocks, *pid) else {
                continue;
            };
            let sel = select(d, &HidMatcher::new(id), None);
            if let Some(SelectionError::Tie { a, b }) = &sel.error {
                return Some(format!("{a} vs {b} at pid {pid:#06x}"));
            }
            assert!(sel.error.is_none(), "{:?}", sel.error);
        }
    }
    None
}

#[test]
fn no_ties_each_model_selects_itself() {
    let d = db();
    let blocks = match_blocks(&d);
    assert!(blocks.len() >= 2);
    for (id, m) in &blocks {
        let ident = union_identity(&[m], pids_of(m)[0]).unwrap();
        let sel = select(&d, &HidMatcher::new(ident), None);
        assert!(sel.error.is_none(), "{id}: {:?}", sel.error);
        assert_eq!(sel.how, How::Matched, "{id}");
        assert_eq!(&sel.profile.unwrap().id, id);
    }
}

#[test]
fn no_ties_for_any_pair_or_single_match() {
    let d = db();
    let blocks = match_blocks(&d);
    let mut groups: Vec<Vec<&(String, Value)>> = blocks.iter().map(|b| vec![b]).collect();
    for (i, a) in blocks.iter().enumerate() {
        for b in &blocks[i + 1..] {
            groups.push(vec![a, b]);
        }
    }
    assert_eq!(first_tie(&d, &groups), None);
}

#[test]
fn the_tie_check_can_fail() {
    let extra = |id: &str, key: &str| {
        format!(
            "schema: 1\nprofile_version: 1\nid: {id}\ndriver: hid\nmatch:\n  hid:\n    \
             usb: {{ vid: 0x1111, pid: 0x2222 }}\n    strings: {{ {key}: x }}\n"
        )
    };
    let (ta, tb) = (extra("tie-a", "manufacturer"), extra("tie-b", "product"));
    let mut src: Vec<_> = EMBEDDED
        .iter()
        .map(|(n, t)| (Origin::Embedded, *n, *t))
        .collect();
    src.push((Origin::Embedded, "tie-a.yaml", ta.as_str()));
    src.push((Origin::Embedded, "tie-b.yaml", tb.as_str()));
    let d = ProfileDb::new(&[driver_spec()], &src);
    assert!(d.errors().is_empty(), "{:?}", d.errors());
    let blocks = match_blocks(&d);
    let pair: Vec<&(String, Value)> = blocks
        .iter()
        .filter(|(id, _)| id.starts_with("tie-"))
        .collect();
    assert_eq!(pair.len(), 2);
    let tie = first_tie(&d, &[pair]);
    assert!(tie.is_some_and(|t| t.contains("tie-")));
}

/// Fixture directories that hold no dump the replay can read (only a
/// NUT log without the raw descriptor), each with why.
const NO_DUMP: &[(&str, &str)] = &[(
    "fixtures/eaton/0463-ffff-9px",
    "the NUT log has no raw report descriptor",
)];

/// Every dump file under `fixtures/`, relative to the repository root,
/// sorted. Every leaf directory must hold one or be listed in
/// [`NO_DUMP`], so no fixture is skipped silently.
fn fixture_files() -> Vec<String> {
    fn walk(dir: &std::path::Path, root: &std::path::Path, out: &mut Vec<String>) {
        let mut subdirs = 0;
        let mut dumps = 0;
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                subdirs += 1;
                walk(&p, root, out);
            } else if p.file_name().and_then(|n| n.to_str()).is_some_and(is_dump) {
                dumps += 1;
                out.push(p.strip_prefix(root).unwrap().to_string_lossy().into_owned());
            }
        }
        let rel = dir
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let listed = NO_DUMP.iter().any(|(d, _)| *d == rel);
        if subdirs == 0 {
            assert!(
                dumps > 0 || listed,
                "{rel} holds no *.dump and is not in NO_DUMP"
            );
            assert!(
                !(dumps > 0 && listed),
                "{rel} has a dump: drop it from NO_DUMP"
            );
        }
    }
    let root = std::path::PathBuf::from(format!("{ROOT}/../.."));
    let mut out = Vec::new();
    walk(&root.join("fixtures"), &root, &mut out);
    for (d, _) in NO_DUMP {
        assert!(
            root.join(d).is_dir(),
            "NO_DUMP names {d}, which does not exist"
        );
    }
    out.sort();
    out
}

/// Dumps imported from NUT logs that never read some report, or whose
/// profile leaves a value unmapped on purpose, with the values that are
/// missing and why.
const LOG_GAPS: &[(&str, &[&str], &str)] = &[
    (
        "fixtures/apc/051d-0002-smart-ups-1000/replay.dump",
        &["battery.charge", "battery.runtime"],
        "the poster's log is cut after nine reports",
    ),
    (
        "fixtures/cyberpower/0764-0501-cp1500c/replay.dump",
        &["battery.charge", "battery.runtime", "ups.status"],
        "the log holds no value reads",
    ),
    (
        "fixtures/cyberpower/0764-0501-stseries/replay.dump",
        &["ups.status"],
        "NUT never read the status report 0x22",
    ),
    (
        "fixtures/idowell/075d-0300-goldenmate-1500-1000w/replay.dump",
        &["battery.runtime"],
        "unmapped: RunTimeToEmpty reads 0 s on mains at full charge",
    ),
    (
        "fixtures/idowell/075d-0300-goldenmate-1500-1200w/replay.dump",
        &["battery.runtime"],
        "unmapped: RunTimeToEmpty reads 0 s on mains at full charge",
    ),
    (
        "fixtures/liebert/10af-0000-gxt4/replay.dump",
        &["battery.runtime"],
        "the layout has no runtime field",
    ),
    (
        "fixtures/liebert/10af-0008-gxt3/replay.dump",
        &["battery.runtime"],
        "the layout has no runtime field",
    ),
];

/// Dumps whose status is not the unit's, so the walk checks nothing about
/// it: a synthesized descriptor that reorders the PresentStatus bits.
const NOT_STATUS_TRUTH: &[(&str, &str)] = &[(
    "fixtures/apc/051d-0002-bx2200mi/replay-windows.dump",
    "Windows synthesized descriptor reorders PresentStatus (0x16, 0x7a)",
)];

/// Every dump parses and selects exactly one profile without a tie (the
/// generic one counts). One that selects a model profile must also map
/// charge, runtime and status through it, unless the log never read them
/// ([`LOG_GAPS`]) or its status is not the unit's ([`NOT_STATUS_TRUTH`]).
#[test]
fn every_fixture_parses_and_selects_one_profile() {
    let d = db();
    let files = fixture_files();
    assert!(files.len() >= 4, "{files:?}");
    let mut mapped = 0;
    for file in &files {
        let fx = fixture_file(file);
        let mut desc = parse(&fx.descriptor).unwrap_or_else(|e| panic!("{file}: {e:?}"));
        let sel = select(&d, &HidMatcher::new(ident(&fx)), None);
        assert!(sel.error.is_none(), "{file}: {:?}", sel.error);
        let p = sel.profile.unwrap_or_else(|| panic!("{file}: no profile"));
        if p.id == "generic-pdc" {
            continue;
        }
        desc.read_input_beside(&chain_input(&d, &p.id));
        let layers: Vec<Layer> = d
            .chain(&p.id)
            .unwrap()
            .into_iter()
            .map(Layer::from_profile)
            .collect();
        let pipe = Pipeline::load(&layers, Registry::builtin(), None).unwrap();
        let at = BootTime(Duration::from_secs(1));
        let r = read_all(
            &desc,
            &ReplayTransport::new(fx),
            &chain_patches(&d, &p.id),
            at,
        );
        let snap = pipe.evaluate(&r.snapshot, "hid", at);
        let gaps = LOG_GAPS
            .iter()
            .find(|(f, _, _)| *f == file)
            .map_or(&[][..], |(_, g, _)| *g);
        for v in ["battery.charge", "battery.runtime", "ups.status"] {
            if v == "ups.status" && NOT_STATUS_TRUTH.iter().any(|(f, _)| f == file) {
                continue;
            }
            let has = snap.values.contains_key(v);
            if gaps.contains(&v) {
                assert!(!has, "{file} maps {v}: drop it from LOG_GAPS");
            } else {
                assert!(has, "{file} ({}) lacks {v}", p.id);
            }
        }
        mapped += 1;
    }
    assert!(mapped >= 2, "{mapped}");
}

#[test]
fn selection_by_identity() {
    let d = db();
    let pick = |i: HidIdentity| {
        let s = select(&d, &HidMatcher::new(i), None);
        assert!(s.error.is_none(), "{:?}", s.error);
        (s.profile.unwrap().id.clone(), s.how)
    };
    let ppc = ident(&fixture("fixtures/powerwalker/06da-ffff-vi-1200-shl"));
    assert_eq!(ppc.descriptor_sha256.as_deref().map(str::len), Some(64));
    // The 495-byte PPC / Offline UPS fingerprint is shared by several
    // models: it matches the family-wide profile, and the PowerWalker one
    // (no match block) is chosen only by a pin.
    assert_eq!(pick(ppc.clone()), ("ppc-offline-ups".into(), How::Matched));
    let pinned = select(
        &d,
        &HidMatcher::new(ppc.clone()),
        Some("powerwalker-vi-1200-shl"),
    );
    assert!(pinned.error.is_none(), "{:?}", pinned.error);
    assert_eq!(pinned.how, How::Pinned);
    assert_eq!(pinned.profile.unwrap().id, "powerwalker-vi-1200-shl");
    // The RS 1200S has a profile but no fixture: build its identity.
    let rs = HidIdentity::new(
        0x051d,
        0x0002,
        None,
        BTreeMap::from([(
            "product".to_owned(),
            "APC RS 1200S FW:943.c6 .A USB FW:c6          ".to_owned(),
        )]),
        &[0x05, 0x84],
    );
    assert_eq!(pick(rs).0, "apc-rs-1200s");
    let mut other = ppc.clone();
    other.pid = 0x0001;
    other.vid = 0x1234;
    assert_eq!(pick(other), ("generic-pdc".into(), How::Generic));
    // Same VID:PID, different descriptor and strings: the family is abstract,
    // so the device runs generic while its pre_match still applies.
    let mut sibling = ppc;
    sibling.descriptor_sha256 = Some("0".repeat(64));
    sibling.strings.insert("product".into(), "Other".into());
    assert_eq!(pick(sibling).0, "generic-pdc");
}

#[test]
fn pre_match_reaches_the_family_by_vid_pid() {
    let d = db();
    let mut i = ident(&fixture("fixtures/powerwalker/06da-ffff-vi-1200-shl"));
    i.bcd_device = Some(9);
    i.descriptor_sha256 = None;
    let c = rupsd_model::profile_db::pre_match_contributions(&d, &HidMatcher::new(i));
    assert!(
        c.iter()
            .any(|(_, k, v)| k == "hid.transport.pacing" && v == &json!("50ms"))
    );
    assert!(
        c.iter()
            .any(|(_, k, v)| k == "hid.claim_deadline" && v == &json!("2s"))
    );
}

#[test]
fn matcher_semantics() {
    use rupsd_model::profile_db::ProfileMatcher;
    let mut strings = BTreeMap::new();
    strings.insert("product".to_string(), "Box".to_string());
    let m = HidMatcher::new(HidIdentity {
        vid: 1,
        pid: 2,
        bcd_device: Some(3),
        strings,
        descriptor_sha256: Some("ab".into()),
    });
    let s = |b: Value| m.specificity(&b).unwrap();
    assert_eq!(
        s(json!({"usb": {"vid": 1, "pid": 2}})),
        Some(vec![0, 0, 1, 1])
    );
    assert_eq!(
        s(json!({"usb": {"vid": 1, "pid": [5, 2]}})),
        Some(vec![0, 0, 1, 1])
    );
    assert_eq!(s(json!({"usb": {"vid": 1}})), Some(vec![0, 0, 0, 1]));
    assert_eq!(s(json!({"usb": {"vid": 1, "pid": 9}})), None);
    assert_eq!(
        s(json!({"usb": {"vid": 1, "pid": 2}, "bcd_device": 3,
                 "strings": {"product": "Box"}, "descriptor_sha256": "ab"})),
        Some(vec![1, 2, 1, 1])
    );
    assert_eq!(
        s(json!({"usb": {"vid": 1, "pid": 2}, "bcd_device": 4})),
        None
    );
    assert_eq!(
        s(json!({"usb": {"vid": 1, "pid": 2}, "strings": {"serial": "x"}})),
        None
    );
    assert!(m.specificity(&json!({"bogus": 1})).is_err());
    assert!(m.pre_match_applies(&json!({"usb": {"vid": 1, "pid": [2]}, "bcd_device": 99})));
    assert!(!m.pre_match_applies(&json!({"usb": {"vid": 1, "pid": [7]}})));
}

#[test]
fn ppc_fixture_overrides_and_derives_power() {
    use rupsd_types::{Provenance, Scalar};
    let d = db();
    let fx = fixture("fixtures/powerwalker/06da-ffff-vi-1200-shl");
    let sel = select(
        &d,
        &HidMatcher::new(ident(&fx)),
        Some("powerwalker-vi-1200-shl"),
    );
    let id = sel.profile.unwrap().id.clone();
    let layers: Vec<Layer> = d
        .chain(&id)
        .unwrap()
        .into_iter()
        .map(Layer::from_profile)
        .collect();
    let pipe = Pipeline::load(&layers, Registry::builtin(), None).unwrap();
    let desc = parse(&fx.descriptor).unwrap();
    let at = BootTime(Duration::from_secs(1));
    let r = read_all(
        &desc,
        &ReplayTransport::new(fx),
        &chain_patches(&d, &id),
        at,
    );
    let snap = pipe.evaluate(&r.snapshot, "hid", at);
    let num = |s: &Scalar| match s {
        Scalar::Int(i) => *i as f64,
        Scalar::Float(f) => *f,
        other => panic!("{other:?}"),
    };
    let get = |k: &str| snap.values.get(k).unwrap_or_else(|| panic!("no {k}"));
    let nominal = get("ups.power.nominal");
    assert_eq!(num(&nominal.v), 1200.0);
    assert_eq!(nominal.provenance, Provenance::Overridden);
    let real = get("ups.realpower.nominal");
    assert_eq!(num(&real.v), 720.0);
    assert_eq!(real.provenance, Provenance::Configured);
    let load = num(&get("ups.load").v);
    assert_eq!(load, 19.0);
    let watts = get("ups.realpower");
    assert_eq!(watts.provenance, Provenance::Derived);
    // The registry rounds watts to whole numbers: no float noise.
    assert_eq!(num(&watts.v), (load * 720.0 / 100.0).round());
}

/// `powerwalker-vi-1200-shl` as it stood when it matched the PPC / Offline
/// UPS fingerprint by itself, renamed. The pinned profile must read and
/// behave exactly as this one.
const PW_BEFORE: &str = r#"schema: 1
profile_version: 1
id: pw-before
extends: phoenixtec-ppc-hid
driver: hid
match:
  hid:
    usb:
      vid: 0x06da
      pid: [0xffff]
    bcd_device: 0x0003
    # SHA-256 of the raw report descriptor.
    descriptor_sha256: "2199a4b38981297669691b6f0ce1b662bbfb72bdbd0173329520d144b46db733"
    strings:
      manufacturer: "PPC"
      product: "Offline UPS"
identity:
  model_name: "PowerWalker VI 1200 SHL"
  serial_is_garbage: true
variables:
  # The device reports 5 VA.
  ups.power.nominal:
    value: 1200
  # Nameplate watts; the device has no such field.
  ups.realpower.nominal:
    value: 720
  # Seconds, NUT's defaults; rupsd keeps the value on the host, nothing is
  # written. Whether the device honours them is unverified.
  ups.delay.shutdown:
    host_only: true
    fallback: 20
  ups.delay.start:
    host_only: true
    fallback: 30
  # Sealed lead-acid, 24 V pack (floats at 27.5 V); the descriptor names its
  # chemistry only as string index 5, which rupsd does not read.
  battery.type:
    value: lead_acid
commands:
  # AudibleAlarmControl: 1 disabled, 2 enabled, 3 muted.
  beeper.enable:
    write:
      - UPS.PowerSummary.AudibleAlarmControl
      - UPS.AudibleAlarmControl
    value: 2
  beeper.disable:
    write:
      - UPS.PowerSummary.AudibleAlarmControl
      - UPS.AudibleAlarmControl
    value: 1
  # Mute silences a sounding alarm; with none the device stays enabled (2),
  # seen on the PowerWalker.
  beeper.mute:
    write:
      - UPS.PowerSummary.AudibleAlarmControl
      - UPS.AudibleAlarmControl
    value: 3
    readback: [3, 2]
  # Battery.Test: 1 quick test, 3 abort.
  test.battery.start.quick:
    write:
      - UPS.BatterySystem.Battery.Test
      - UPS.Battery.Test
    value: 1
  # Never exercised on the unit; start and the beeper were.
  test.battery.stop:
    write:
      - UPS.BatterySystem.Battery.Test
      - UPS.Battery.Test
    value: 3
"#;

/// The PowerWalker pinned to `powerwalker-vi-1200-shl` reads what it read
/// before the fingerprint moved to `ppc-offline-ups`: every value with its
/// provenance and source, every flag, the model name, and the same
/// commands, host setup, pre-match settings and pipeline.
#[test]
fn pinned_powerwalker_reads_as_before() {
    let mut src: Vec<_> = EMBEDDED
        .iter()
        .map(|(n, t)| (Origin::Embedded, *n, *t))
        .collect();
    src.push((Origin::Embedded, "test/pw-before.yaml", PW_BEFORE));
    let d = ProfileDb::new(&[driver_spec()], &src);
    assert!(d.errors().is_empty(), "{:?}", d.errors());
    let fx = fixture("fixtures/powerwalker/06da-ffff-vi-1200-shl");
    let now = "powerwalker-vi-1200-shl";
    let was = "pw-before";
    for id in [now, was] {
        let s = select(&d, &HidMatcher::new(ident(&fx)), Some(id));
        assert_eq!((s.profile.unwrap().id.as_str(), s.how), (id, How::Pinned));
    }
    let (a, b) = (evaluate(&d, now, &fx, &[]), evaluate(&d, was, &fx, &[]));
    assert_eq!(a, b);
    assert_eq!(
        a.values.get("ups.model").map(|v| &v.v),
        Some(&rupsd_types::Scalar::Text("PowerWalker VI 1200 SHL".into()))
    );
    let pipe = |id: &str| {
        let layers: Vec<Layer> = d
            .chain(id)
            .unwrap()
            .into_iter()
            .map(Layer::from_profile)
            .collect();
        format!(
            "{:?}",
            Pipeline::load(&layers, Registry::builtin(), None).unwrap()
        )
    };
    assert_eq!(pipe(now), pipe(was));
    let dbg = |x: &dyn std::fmt::Debug| format!("{x:?}");
    assert_eq!(
        dbg(&d.effective_commands(now).unwrap()),
        dbg(&d.effective_commands(was).unwrap())
    );
    assert_eq!(
        dbg(&d.effective_host(now).unwrap()),
        dbg(&d.effective_host(was).unwrap())
    );
    assert_eq!(
        d.effective_pre_match(now).unwrap(),
        d.effective_pre_match(was).unwrap()
    );
    assert_eq!(dbg(&chain_patches(&d, now)), dbg(&chain_patches(&d, was)));
    assert_eq!(chain_skip(&d, now), chain_skip(&d, was));
    // Settings as the daemon resolves them for the device: pre_match,
    // settings, status and identity, every layer of the chain. Which
    // profile id set a key differs (the chain is longer), not its value.
    use rupsd_model::settings::{
        DeviceInputs, KeyRegistry, UserConfig, resolve_device, resolve_host,
    };
    let mut reg = KeyRegistry::core();
    reg.add_driver("hid", rupsd_driver_hid::driver::key_specs())
        .unwrap();
    let user = UserConfig::from_yaml("schema: 1\n", "rupsd.yaml").unwrap();
    let host = resolve_host(&reg, &user, "rupsd.yaml").unwrap();
    let resolved = |id: &str| {
        let chain = d.chain(id).unwrap();
        let eff = resolve_device(
            &reg,
            &host,
            &DeviceInputs {
                name: "ups",
                driver: "hid",
                chain: &chain,
                user: &user,
                user_source: "rupsd.yaml",
            },
        )
        .unwrap();
        eff.values
            .into_iter()
            .map(|(k, r)| (k, (r.value, r.layer)))
            .collect::<BTreeMap<_, _>>()
    };
    let (rn, rw) = (resolved(now), resolved(was));
    assert_eq!(rn, rw);
    for k in [
        "identity.model_name",
        "identity.serial_is_garbage",
        "hid.transport.pacing",
    ] {
        assert!(rn.contains_key(k), "{k} not resolved: {:?}", rn.keys());
    }
}

/// The PowerWalker fixture without a pin, and the Salicru SOHO+ 500 that
/// sends the same bytes, run `ppc-offline-ups`: the model is the USB
/// product string, there are no nominal ratings and so no realpower
/// derived from them, the values read as the device sent them, and the
/// family's commands are offered.
#[test]
fn ppc_offline_ups_shows_no_model_or_ratings() {
    use rupsd_types::Flag;
    let d = db();
    let pw = fixture("fixtures/powerwalker/06da-ffff-vi-1200-shl");
    let sal = fixture("fixtures/salicru/06da-ffff-soho-plus-500");
    // One fingerprint; only the serial string differs (zeros, or none).
    let (mut a, mut b) = (ident(&pw), ident(&sal));
    a.strings.remove("serial");
    b.strings.remove("serial");
    assert_eq!(a, b);
    for fx in [&pw, &sal] {
        let s = select(&d, &HidMatcher::new(ident(fx)), None);
        assert!(s.error.is_none(), "{:?}", s.error);
        assert_eq!(s.profile.unwrap().id, "ppc-offline-ups");
        let snap = evaluate(&d, "ppc-offline-ups", fx, &[]);
        for k in [
            "ups.power.nominal",
            "ups.realpower.nominal",
            "ups.realpower",
        ] {
            assert!(
                !snap.values.contains_key(k),
                "{k}: {:?}",
                snap.values.get(k)
            );
        }
        // No model name: with the USB strings the driver adds, the model
        // is the product string.
        assert_eq!(snap.values.get("ups.model").map(|v| &v.v), None);
        let layers: Vec<Layer> = d
            .chain("ppc-offline-ups")
            .unwrap()
            .into_iter()
            .map(Layer::from_profile)
            .collect();
        let pipe = Pipeline::load(&layers, Registry::builtin(), None).unwrap();
        let at = BootTime(Duration::from_secs(1));
        let desc = parse(&fx.descriptor).unwrap();
        let mut raw = read_all(&desc, &ReplayTransport::new((*fx).clone()), &[], at).snapshot;
        raw.fields
            .extend(rupsd_driver_hid::readout::identity_fields(&fx.strings, at));
        let with_strings = pipe.evaluate(&raw, "hid", at);
        assert_eq!(
            with_strings.values.get("ups.model").map(|v| &v.v),
            Some(&rupsd_types::Scalar::Text("Offline UPS".into()))
        );
    }
    let snap = evaluate(&d, "ppc-offline-ups", &sal, &[]);
    for (k, want) in [
        ("battery.charge", 100.0),
        ("battery.runtime", 5273.0),
        ("battery.voltage", 13.6),
        ("input.voltage", 228.0),
        ("output.voltage", 227.0),
        ("output.frequency", 50.3),
        ("ups.load", 5.0),
    ] {
        let v = number(&snap, k).unwrap_or_else(|| panic!("no {k}"));
        assert!((v - want).abs() < 1e-9, "{k}: {v}");
    }
    assert!(snap.status.flags.contains(Flag::OnLine));
    assert!(snap.status.flags.contains(Flag::Charging));
    assert!(!snap.status.flags.contains(Flag::OnBattery));
    assert!(!snap.status.flags.contains(Flag::LowBattery));
    let cmds: Vec<String> = d
        .effective_commands("ppc-offline-ups")
        .unwrap()
        .into_iter()
        .map(|c| c.name)
        .collect();
    assert_eq!(cmds.len(), 5, "{cmds:?}");
}

/// The online PPC / HID UPS models run generic-pdc and read as their logs
/// show. On the VI 3000 RT in standby (all output off, both outlet groups
/// off) the output reads 0 V / 0 Hz while the input and battery read
/// normally.
#[test]
fn ppc_online_models_read_through_generic_pdc() {
    use rupsd_types::Flag;
    let d = db();
    let cases: [(&str, &[(&str, f64)]); 3] = [
        (
            "fixtures/powerwalker/06da-ffff-vfi-2000-rt/replay.dump",
            &[
                ("battery.charge", 99.0),
                ("battery.runtime", 11387.0),
                ("battery.voltage", 55.5),
                ("battery.voltage.nominal", 48.0),
                ("input.voltage", 237.0),
                ("input.frequency", 50.0),
                ("output.voltage", 220.0),
                ("ups.power", 35.0),
                ("ups.power.nominal", 2000.0),
                ("ups.realpower.nominal", 1800.0),
                ("ups.temperature", 23.3),
            ],
        ),
        (
            "fixtures/powerwalker/06da-ffff-vi-3000-rt/replay.dump",
            &[
                ("battery.charge", 94.0),
                ("battery.runtime", 65412.0),
                ("battery.voltage", 82.2),
                ("battery.voltage.nominal", 72.0),
                ("input.voltage", 238.0),
                ("input.frequency", 49.9),
                ("output.voltage", 238.0),
                ("output.frequency", 49.9),
                ("ups.power.nominal", 3000.0),
                ("ups.realpower.nominal", 2700.0),
                ("ups.temperature", 24.1),
            ],
        ),
        (
            "fixtures/powerwalker/06da-ffff-vi-3000-rt/replay-standby.dump",
            &[
                ("battery.charge", 94.0),
                ("battery.runtime", 65683.0),
                ("battery.voltage", 82.2),
                ("input.voltage", 238.0),
                ("input.frequency", 49.9),
                ("output.voltage", 0.0),
                ("output.frequency", 0.0),
                ("ups.power.nominal", 3000.0),
                ("ups.temperature", 24.1),
            ],
        ),
    ];
    for (file, want) in cases {
        let fx = fixture_file(file);
        let s = select(&d, &HidMatcher::new(ident(&fx)), None);
        assert!(s.error.is_none(), "{file}: {:?}", s.error);
        assert_eq!(s.profile.unwrap().id, "generic-pdc", "{file}");
        let snap = evaluate(&d, "generic-pdc", &fx, &[]);
        for (k, w) in want {
            let v = number(&snap, k).unwrap_or_else(|| panic!("{file}: no {k}"));
            assert!((v - w).abs() < 1e-9, "{file} {k}: {v}");
        }
        assert!(snap.status.flags.contains(Flag::OnLine), "{file}");
        assert!(snap.status.flags.contains(Flag::Charging), "{file}");
        assert!(!snap.status.flags.contains(Flag::OnBattery), "{file}");
        assert!(!snap.status.flags.contains(Flag::LowBattery), "{file}");
    }
}

/// The descriptor patches profile `id`'s chain carries, merged.
fn chain_patches(d: &ProfileDb, id: &str) -> Vec<DescriptorPatch> {
    let chain = d.chain(id).unwrap();
    patch::from_driver_data(chain.iter().filter_map(|p| p.driver_data.as_ref())).unwrap()
}

fn chain_skip(d: &ProfileDb, id: &str) -> std::collections::BTreeSet<u8> {
    let chain = d.chain(id).unwrap();
    rupsd_driver_hid::skip::from_driver_data(chain.iter().filter_map(|p| p.driver_data.as_ref()))
        .unwrap()
}

fn chain_input(d: &ProfileDb, id: &str) -> std::collections::BTreeSet<u8> {
    let chain = d.chain(id).unwrap();
    rupsd_driver_hid::skip::input_reports(chain.iter().filter_map(|p| p.driver_data.as_ref()))
        .unwrap()
}

/// Without `hid.input_reports` the read plan is the Feature reports plus
/// the Input-only ids, on every fixture. With the selected profile's
/// chain applied, only a dump whose profile opts in reads more: today the
/// KSTAR, its Input 0x0f.
#[test]
fn input_beside_feature_is_read_only_where_a_profile_opts_in() {
    use rupsd_driver_hid::descriptor::ReportKind;
    use rupsd_driver_hid::readout::walk_plan;
    let d = db();
    let mut changed = Vec::new();
    for file in fixture_files() {
        let fx = fixture_file(&file);
        let mut desc = parse(&fx.descriptor).unwrap();
        let feature: Vec<u8> = desc.report_ids(ReportKind::Feature).collect();
        let default: Vec<_> = feature
            .iter()
            .map(|&id| (ReportKind::Feature, id))
            .chain(
                desc.report_ids(ReportKind::Input)
                    .filter(|id| !feature.contains(id))
                    .map(|id| (ReportKind::Input, id)),
            )
            .collect();
        assert_eq!(walk_plan(&desc), default, "{file}");
        let sel = select(&d, &HidMatcher::new(ident(&fx)), None);
        let id = sel.profile.unwrap().id.clone();
        desc.read_input_beside(&chain_input(&d, &id));
        let extra: Vec<_> = walk_plan(&desc)
            .into_iter()
            .filter(|k| !default.contains(k))
            .collect();
        if !extra.is_empty() {
            changed.push((file.clone(), extra));
        }
    }
    assert_eq!(
        changed,
        vec![(
            "fixtures/kstar/09d6-0001-ups-hi/replay.dump".to_owned(),
            vec![(ReportKind::Input, 0x0f)]
        )]
    );
}

/// One fixture through profile `id`'s chain, the chain's skipped reports
/// and descriptor patches applied as the driver applies them, then
/// `extra` on top.
fn evaluate(
    d: &ProfileDb,
    id: &str,
    fx: &HidFixture,
    extra: &[DescriptorPatch],
) -> rupsd_types::CanonicalSnapshot {
    let layers: Vec<Layer> = d
        .chain(id)
        .unwrap()
        .into_iter()
        .map(Layer::from_profile)
        .collect();
    let pipe = Pipeline::load(&layers, Registry::builtin(), None).unwrap();
    let patches = patch::merge(&chain_patches(d, id), extra);
    let mut desc = parse(&fx.descriptor).unwrap();
    desc.drop_reports(&chain_skip(d, id));
    desc.read_input_beside(&chain_input(d, id));
    let at = BootTime(Duration::from_secs(1));
    let r = read_all(&desc, &ReplayTransport::new(fx.clone()), &patches, at);
    pipe.evaluate(&r.snapshot, "hid", at)
}

fn number(s: &rupsd_types::CanonicalSnapshot, k: &str) -> Option<f64> {
    use rupsd_types::Scalar;
    s.values.get(k).map(|v| match &v.v {
        Scalar::Int(i) => *i as f64,
        Scalar::Float(f) => *f,
        other => panic!("{k}: {other:?}"),
    })
}

const APC: &str = "fixtures/apc/051d-0002-";

/// The APC 051d:0002 dumps that read as the unit did: the Windows one
/// (`replay-windows.dump`) is left out, its synthesized descriptor
/// reorders the PresentStatus bits.
const APC_DUMPS: &[&str] = &[
    "xs1400u",
    "es850g2",
    "xs1500m",
    "es650y",
    "smart-ups-1000",
    "bx2200mi",
];

/// Every APC 051d:0002 fixture selects `apc-hid`, reads the values the logs show where generic-pdc missed them
/// and keeps every value and flag generic-pdc
/// reads. low_battery in particular is generic-pdc's on every fixture,
/// unknown on the BX2200MI included.
#[test]
fn apc_fixtures_select_apc_hid_and_keep_generic_values() {
    use rupsd_types::Flag;
    type Want = &'static [(&'static str, f64)];
    let table: &[(&str, &str, Want)] = &[
        (
            "xs1400u",
            "apc-hid",
            &[("input.voltage", 226.0), ("input.voltage.nominal", 230.0)],
        ),
        ("es850g2", "apc-hid", &[]),
        ("xs1500m", "apc-hid", &[]),
        (
            "es650y",
            "apc-hid",
            &[
                ("ups.load", 3.0),
                ("ups.realpower.nominal", 390.0),
                ("input.transfer.low", 200.0),
                ("input.transfer.high", 250.0),
            ],
        ),
        ("smart-ups-1000", "apc-hid", &[]),
        ("bx2200mi", "apc-hid", &[]),
    ];
    assert_eq!(table.len(), APC_DUMPS.len());
    let d = db();
    for (slug, id, want) in table {
        assert!(APC_DUMPS.contains(slug), "{slug}");
        let fx = fixture(&format!("{APC}{slug}"));
        let sel = select(&d, &HidMatcher::new(ident(&fx)), None);
        assert!(sel.error.is_none(), "{slug}: {:?}", sel.error);
        assert_eq!(sel.how, How::Matched, "{slug}");
        assert_eq!(sel.profile.unwrap().id, *id, "{slug}");
        let apc = evaluate(&d, id, &fx, &[]);
        let gen_ = evaluate(&d, "generic-pdc", &fx, &[]);
        // Exactly the wanted values are new; every other value is
        // generic-pdc's, unchanged.
        for (k, w) in *want {
            assert!(
                !gen_.values.contains_key(*k),
                "{slug} {k}: generic reads it"
            );
            let g = number(&apc, k).unwrap_or_else(|| panic!("{slug} {k}: missing"));
            assert!((g - w).abs() < 1e-9, "{slug} {k}: {g} != {w}");
        }
        // raw.* keys drop out once a profile maps their path.
        for (k, g) in gen_.values.iter().filter(|(k, _)| !k.starts_with("raw.")) {
            assert_eq!(apc.values.get(k).map(|v| &v.v), Some(&g.v), "{slug} {k}");
        }
        let added: Vec<&str> = apc
            .values
            .keys()
            .map(|k| &**k)
            .filter(|k| !gen_.values.contains_key(*k) && !k.starts_with("raw."))
            .filter(|k| !want.iter().any(|(w, _)| w == k))
            .collect();
        assert!(added.is_empty(), "{slug}: {added:?}");
        assert_eq!(apc.status.power, gen_.status.power, "{slug}");
        for f in [
            Flag::OnLine,
            Flag::OnBattery,
            Flag::LowBattery,
            Flag::ShutdownImminent,
            Flag::ReplaceBattery,
            Flag::Overload,
            Flag::Charging,
            Flag::Discharging,
        ] {
            assert_eq!(
                apc.status.flags.contains(f),
                gen_.status.flags.contains(f),
                "{slug} {f:?}"
            );
            assert_eq!(
                apc.status.unknown.contains(f),
                gen_.status.unknown.contains(f),
                "{slug} {f:?}"
            );
        }
        if *slug == "bx2200mi" {
            assert!(apc.status.unknown.contains(Flag::LowBattery), "{slug}");
        }
    }
}

/// Apparent power, temperatures, capacity and currents, with the
/// plausible range of each.
const NEW_VARS: &[(&str, f64, f64)] = &[
    ("ups.power", 0.0, 100_000.0),
    ("ups.temperature", 0.0, 60.0),
    ("battery.temperature", 0.0, 60.0),
    ("battery.capacity", 1.0, 1000.0),
    ("input.current", 0.0, 100.0),
    ("output.current", 0.0, 100.0),
];

/// Every dump through its selected profile reads exactly the new values
/// listed here, each in its plausible range, and with the new variables
/// removed reads every other value and the status unchanged: the mapping
/// loses nothing.
#[test]
fn new_variables_read_plausibly_and_change_nothing_else() {
    type Want = &'static [(&'static str, f64)];
    let table: &[(&str, Want)] = &[
        (
            "fixtures/cyberpower/0764-0501-cp1500avrlcda/replay.dump",
            &[("ups.power", 194.0)],
        ),
        (
            "fixtures/cyberpower/0764-0601-or600erm1u/replay.dump",
            &[("ups.power", 122.0)],
        ),
        (
            "fixtures/eaton/0463-ffff-5sc-1538/replay.dump",
            &[
                ("ups.power", 160.0),
                ("battery.capacity", 7.0),
                ("input.current", 0.0),
                ("output.current", 0.7),
            ],
        ),
        (
            "fixtures/eaton/0463-ffff-5sc-1583/replay.dump",
            &[
                ("ups.power", 0.0),
                ("battery.capacity", 9.0),
                ("input.current", 0.1),
                ("output.current", 0.0),
            ],
        ),
        (
            "fixtures/eaton/0463-ffff-9e/replay.dump",
            &[
                ("ups.power", 430.0),
                ("ups.temperature", 24.9),
                ("battery.capacity", 7.0),
                ("output.current", 1.7),
            ],
        ),
        (
            "fixtures/minuteman/05dd-a011-ed2000rm2u/replay.dump",
            &[("output.current", 1.7), ("battery.temperature", 17.9)],
        ),
        // No load on it; the amps scale is unverified (patched like volts).
        (
            "fixtures/tripplite/09ae-3028-smart1500psglcd/replay.dump",
            &[("output.current", 0.0)],
        ),
        (
            "fixtures/eaton/0463-ffff-9px-lithium/replay.dump",
            &[
                ("ups.power", 660.0),
                ("ups.temperature", 19.9),
                ("battery.capacity", 9.0),
                ("output.current", 2.8),
            ],
        ),
        (
            "fixtures/ibm/04b3-0001-1000va-tower/replay.dump",
            &[
                ("ups.power", 164.0),
                ("battery.capacity", 9.0),
                ("output.current", 1.3),
            ],
        ),
        // No load on it.
        (
            "fixtures/ever/2e51-0000-eco-pro-avr-cds/replay.dump",
            &[("ups.power", 0.0), ("output.current", 0.0)],
        ),
        (
            "fixtures/powercom/0d9f-0004-bnt-800ap/replay.dump",
            &[("ups.temperature", 25.0)],
        ),
        (
            "fixtures/powercom/0d9f-0004-bnt-800ap/run2.dump",
            &[("ups.temperature", 25.0)],
        ),
        (
            "fixtures/powercom/0d9f-0004-bnt-800ap/run3.dump",
            &[("ups.temperature", 25.0)],
        ),
        (
            "fixtures/powercom/0d9f-0004-bnt-800ap/run4.dump",
            &[("ups.temperature", 25.0)],
        ),
        (
            "fixtures/powercom/0d9f-0004-rpt-800ap/replay.dump",
            &[("ups.temperature", 25.0)],
        ),
        (
            "fixtures/powercom/0d9f-0004-rpt-800ap/run2.dump",
            &[("ups.temperature", 25.0)],
        ),
        (
            "fixtures/powercom/0d9f-0004-spt-1000-ii/replay.dump",
            &[("ups.temperature", 39.0)],
        ),
        (
            "fixtures/powercom/0d9f-0004-spt-1000-ii/run2.dump",
            &[("ups.temperature", 39.0)],
        ),
        (
            "fixtures/powerwalker/06da-ffff-vfi-2000-rt/replay.dump",
            &[("ups.power", 35.0), ("ups.temperature", 23.3)],
        ),
        (
            "fixtures/powerwalker/06da-ffff-vi-3000-rt/replay.dump",
            &[("ups.power", 0.0), ("ups.temperature", 24.1)],
        ),
        (
            "fixtures/powerwalker/06da-ffff-vi-3000-rt/replay-standby.dump",
            &[("ups.power", 0.0), ("ups.temperature", 24.1)],
        ),
    ];
    let d = db();
    let files = fixture_files();
    for (f, _) in table {
        assert!(files.iter().any(|x| x == f), "{f}");
    }
    let mut removal = Layer::default();
    for (n, _, _) in NEW_VARS {
        removal
            .variables
            .insert((*n).to_owned(), json!({"remove": true}));
    }
    for file in &files {
        let fx = fixture_file(file);
        let sel = select(&d, &HidMatcher::new(ident(&fx)), None);
        let id = sel.profile.unwrap().id.clone();
        let now = evaluate(&d, &id, &fx, &[]);
        // The same chain without the new variables: the state before them.
        let mut layers: Vec<Layer> = d
            .chain(&id)
            .unwrap()
            .into_iter()
            .map(Layer::from_profile)
            .collect();
        layers.push(removal.clone());
        let pipe = Pipeline::load(&layers, Registry::builtin(), None).unwrap();
        let mut desc = parse(&fx.descriptor).unwrap();
        desc.drop_reports(&chain_skip(&d, &id));
        desc.read_input_beside(&chain_input(&d, &id));
        let at = BootTime(Duration::from_secs(1));
        let r = read_all(
            &desc,
            &ReplayTransport::new(fx.clone()),
            &chain_patches(&d, &id),
            at,
        );
        let before = pipe.evaluate(&r.snapshot, "hid", at);
        let want = table
            .iter()
            .find(|(f, _)| f == file)
            .map_or(&[][..], |(_, w)| *w);
        for (n, lo, hi) in NEW_VARS {
            match (number(&now, n), want.iter().find(|(k, _)| k == n)) {
                (Some(g), Some((_, w))) => {
                    assert!((g - w).abs() < 1e-9, "{file} {n}: {g} != {w}");
                    assert!(*lo <= g && g <= *hi, "{file} {n}: {g} implausible");
                }
                (None, None) => {}
                (g, w) => panic!("{file} {n}: read {g:?}, want {w:?}"),
            }
        }
        for (k, v) in before.values.iter().filter(|(k, _)| !k.starts_with("raw.")) {
            assert_eq!(now.values.get(k).map(|x| &x.v), Some(&v.v), "{file} {k}");
        }
        let extra: Vec<&str> = now
            .values
            .keys()
            .map(|k| &**k)
            .filter(|k| !k.starts_with("raw.") && !before.values.contains_key(*k))
            .filter(|k| !NEW_VARS.iter().any(|(n, _, _)| n == k))
            .collect();
        assert!(extra.is_empty(), "{file}: {extra:?}");
        assert_eq!(now.status, before.status, "{file}");
    }
}

const EATON: &str = "fixtures/eaton/0463-ffff-";

/// The Eaton 0463:ffff dumps, one per layout (two 5SC firmwares).
const EATON_DUMPS: &[&str] = &[
    "3s",
    "ellipse-eco",
    "5sc-1538",
    "5sc-1583",
    "9e",
    "9px-lithium",
];

/// Every Eaton 0463:ffff fixture selects `eaton-hid`, reads the transfer
/// points its log shows under the output converter
/// and keeps every value and flag generic-pdc reads. The 5SC with 1583
/// bytes is a faulted unit (output off, a vendor alarm): it still reads on
/// line and charging, as on generic-pdc, since nothing maps that alarm.
#[test]
fn eaton_fixtures_select_eaton_hid_and_keep_generic_values() {
    use rupsd_types::{Flag, Power};
    type Want = &'static [(&'static str, f64)];
    let table: &[(&str, Want)] = &[
        (
            "3s",
            &[
                ("input.transfer.low", 184.0),
                ("input.transfer.high", 264.0),
            ],
        ),
        (
            "ellipse-eco",
            &[
                ("input.transfer.low", 161.0),
                ("input.transfer.high", 264.0),
            ],
        ),
        (
            "5sc-1538",
            &[
                ("input.transfer.low", 176.0),
                ("input.transfer.high", 264.0),
            ],
        ),
        (
            "5sc-1583",
            &[("input.transfer.low", 96.0), ("input.transfer.high", 144.0)],
        ),
        (
            "9e",
            &[
                ("input.transfer.low", 100.0),
                ("input.transfer.high", 300.0),
            ],
        ),
        // No transfer points in this descriptor.
        ("9px-lithium", &[]),
    ];
    assert_eq!(table.len(), EATON_DUMPS.len());
    let d = db();
    for (slug, want) in table {
        assert!(EATON_DUMPS.contains(slug), "{slug}");
        let fx = fixture(&format!("{EATON}{slug}"));
        let sel = select(&d, &HidMatcher::new(ident(&fx)), None);
        assert!(sel.error.is_none(), "{slug}: {:?}", sel.error);
        assert_eq!(sel.how, How::Matched, "{slug}");
        assert_eq!(sel.profile.unwrap().id, "eaton-hid", "{slug}");
        let eat = evaluate(&d, "eaton-hid", &fx, &[]);
        let gen_ = evaluate(&d, "generic-pdc", &fx, &[]);
        for (k, w) in *want {
            assert!(
                !gen_.values.contains_key(*k),
                "{slug} {k}: generic reads it"
            );
            let g = number(&eat, k).unwrap_or_else(|| panic!("{slug} {k}: missing"));
            assert!((g - w).abs() < 1e-9, "{slug} {k}: {g} != {w}");
        }
        // raw.* keys drop out once a profile maps their path.
        for (k, g) in gen_.values.iter().filter(|(k, _)| !k.starts_with("raw.")) {
            assert_eq!(eat.values.get(k).map(|v| &v.v), Some(&g.v), "{slug} {k}");
        }
        let added: Vec<&str> = eat
            .values
            .keys()
            .map(|k| &**k)
            .filter(|k| !gen_.values.contains_key(*k) && !k.starts_with("raw."))
            .filter(|k| !want.iter().any(|(w, _)| w == k))
            .collect();
        assert!(added.is_empty(), "{slug}: {added:?}");
        assert_eq!(eat.status, gen_.status, "{slug}");
        // Every log was taken on mains with the charger on.
        assert_eq!(eat.status.power, Power::OnLine, "{slug}");
        for f in [Flag::OnLine, Flag::Charging] {
            assert!(eat.status.flags.contains(f), "{slug} {f:?}");
        }
        for f in [Flag::OnBattery, Flag::LowBattery, Flag::ShutdownImminent] {
            assert!(!eat.status.flags.contains(f), "{slug} {f:?}");
            assert!(!eat.status.unknown.contains(f), "{slug} {f:?} unknown");
        }
    }
}

/// eaton-hid skips 0xfe and 0xff. On every layout that declares them they
/// hold only the top-level vendor usage ffff:00e0 (the bulk channel), that
/// usage sits at the top level on no other report, the logs hold no bytes
/// for them, and after the skip no field is left on them. The Ellipse ECO
/// declares neither. The 9E also carries ffff:00e0 inside a vendor
/// collection on report 0x70, read as values: that report stays.
#[test]
fn eaton_skips_the_vendor_channel_only() {
    use rupsd_driver_hid::descriptor::{ReportKind, Usage};
    let d = db();
    let skip = chain_skip(&d, "eaton-hid");
    assert_eq!(skip.iter().copied().collect::<Vec<_>>(), [0xfe, 0xff]);
    let channel = Usage {
        page: 0xffff,
        id: 0x00e0,
    };
    for slug in EATON_DUMPS {
        let fx = fixture(&format!("{EATON}{slug}"));
        let mut desc = parse(&fx.descriptor).unwrap();
        let mut on = std::collections::BTreeSet::new();
        for f in &desc.fields {
            let top = f.path().as_str() == "UPS.ffff:00e0";
            if skip.contains(&f.report_id) {
                assert!(top && f.usage == channel, "{slug}: {f:?}");
                assert_eq!(f.kind, ReportKind::Feature, "{slug}");
                on.insert(f.report_id);
            } else {
                assert!(!top, "{slug}: channel on {:#04x}", f.report_id);
            }
        }
        assert!(desc.arrays.iter().all(|a| !skip.contains(&a.report_id)));
        let want: &[u8] = if *slug == "ellipse-eco" {
            &[]
        } else {
            &[0xfe, 0xff]
        };
        assert_eq!(on.into_iter().collect::<Vec<_>>(), want, "{slug}");
        assert!(skip.iter().all(|r| !fx.feature.contains_key(r)), "{slug}");
        let kept = desc
            .fields
            .iter()
            .any(|f| f.report_id == 0x70 && f.usage == channel);
        assert_eq!(kept, *slug == "9e", "{slug}");
        desc.drop_reports(&skip);
        assert!(desc.fields.iter().all(|f| !skip.contains(&f.report_id)));
        assert_eq!(
            desc.fields
                .iter()
                .any(|f| f.report_id == 0x70 && f.usage == channel),
            kept,
            "{slug}"
        );
    }
}

/// The transfer-point bounds on the 9E's report 0x51 (high at offset 0,
/// low at 16, both 16-bit whole volts, 0..65535 declared): 480 V reads,
/// 481 V is no value, on each point.
#[test]
fn eaton_transfer_bound_edges() {
    let d = db();
    let base = fixture(&format!("{EATON}9e"));
    assert_eq!(base.feature[&0x51], [0x51, 0x2c, 0x01, 0x64, 0x00]);
    let read = |high: u16, low: u16| {
        let mut fx = base.clone();
        let [h0, h1] = high.to_le_bytes();
        let [l0, l1] = low.to_le_bytes();
        fx.feature.insert(0x51, vec![0x51, h0, h1, l0, l1]);
        let s = evaluate(&d, "eaton-hid", &fx, &[]);
        (
            number(&s, "input.transfer.high"),
            number(&s, "input.transfer.low"),
        )
    };
    assert_eq!(read(300, 100), (Some(300.0), Some(100.0)));
    assert_eq!(read(480, 0), (Some(480.0), Some(0.0)));
    assert_eq!(read(481, 480), (None, Some(480.0)));
    assert_eq!(read(480, 481), (Some(480.0), None));
}

/// 0463:0001 has no dump: an identity on it selects generic-pdc, not
/// eaton-hid.
#[test]
fn eaton_0001_runs_generic() {
    let d = db();
    let mut id = ident(&fixture(&format!("{EATON}9e")));
    let on_ffff = select(&d, &HidMatcher::new(id.clone()), None);
    assert_eq!(on_ffff.profile.unwrap().id, "eaton-hid");
    id.pid = 0x0001;
    let s = select(&d, &HidMatcher::new(id), None);
    assert!(s.error.is_none(), "{:?}", s.error);
    assert_eq!(s.profile.unwrap().id, "generic-pdc");
    assert_eq!(s.how, How::Generic);
}

const IBM: &str = "fixtures/ibm/04b3-0001-1000va-tower";

/// The IBM 1000VA/750W Tower (04b3:0001, the Eaton/MGE layout) selects
/// `ibm-1000va-tower`, which extends eaton-hid: it reads the transfer
/// points under the output converter (97 and 145 V on this 120 V unit),
/// keeps every value and flag generic-pdc reads, and maps the values the
/// log shows. The unit was on mains, at 94 % and
/// not charging (charger resting); on battery was never seen.
#[test]
fn ibm_tower_selects_its_profile_and_keeps_generic_values() {
    use rupsd_types::{Flag, Power};
    let d = db();
    let fx = fixture(IBM);
    let sel = select(&d, &HidMatcher::new(ident(&fx)), None);
    assert!(sel.error.is_none(), "{:?}", sel.error);
    assert_eq!(sel.how, How::Matched);
    let id = sel.profile.unwrap().id.clone();
    assert_eq!(id, "ibm-1000va-tower");
    let ibm = evaluate(&d, &id, &fx, &[]);
    let gen_ = evaluate(&d, "generic-pdc", &fx, &[]);
    let added = [("input.transfer.low", 97.0), ("input.transfer.high", 145.0)];
    for (k, w) in added {
        assert!(!gen_.values.contains_key(k), "{k}: generic reads it");
        assert_eq!(number(&ibm, k), Some(w), "{k}");
    }
    for (k, w) in [
        ("battery.charge", 94.0),
        ("battery.charge.low", 30.0),
        ("battery.runtime", 1974.0),
        ("battery.runtime.low", 180.0),
        ("battery.voltage", 25.0),
        ("battery.voltage.nominal", 24.0),
        ("battery.capacity", 9.0),
        ("input.voltage", 120.0),
        ("input.voltage.nominal", 120.0),
        ("input.frequency", 60.0),
        ("output.voltage", 121.0),
        ("output.frequency", 60.0),
        ("output.current", 1.3),
        ("ups.load", 20.0),
        ("ups.power", 164.0),
        ("ups.power.nominal", 1000.0),
        ("ups.realpower", 154.0),
        ("ups.realpower.nominal", 750.0),
    ] {
        let g = number(&ibm, k).unwrap_or_else(|| panic!("{k}: missing"));
        assert!((g - w).abs() < 1e-9, "{k}: {g} != {w}");
    }
    for (k, g) in gen_.values.iter().filter(|(k, _)| !k.starts_with("raw.")) {
        assert_eq!(ibm.values.get(k).map(|v| &v.v), Some(&g.v), "{k}");
    }
    let extra: Vec<&str> = ibm
        .values
        .keys()
        .map(|k| &**k)
        .filter(|k| !gen_.values.contains_key(*k) && !k.starts_with("raw."))
        .filter(|k| !added.iter().any(|(a, _)| a == k))
        .collect();
    assert!(extra.is_empty(), "{extra:?}");
    assert_eq!(ibm.status, gen_.status);
    assert_eq!(ibm.status.power, Power::OnLine);
    assert!(ibm.status.flags.contains(Flag::OnLine));
    for f in [
        Flag::OnBattery,
        Flag::LowBattery,
        Flag::ShutdownImminent,
        Flag::Charging,
    ] {
        assert!(!ibm.status.flags.contains(f), "{f:?}");
        assert!(!ibm.status.unknown.contains(f), "{f:?} unknown");
    }
}

/// The IBM chain skips 0xfe and 0xff, inherited from eaton-hid. On this
/// layout both hold only the top-level vendor usage ffff:00e0 (the bulk
/// channel), which sits on no other report; the log's one short read of
/// 0xff is never requested and no field is left on either.
#[test]
fn ibm_skips_the_vendor_channel_only() {
    use rupsd_driver_hid::descriptor::Usage;
    let d = db();
    let skip = chain_skip(&d, "ibm-1000va-tower");
    assert_eq!(skip.iter().copied().collect::<Vec<_>>(), [0xfe, 0xff]);
    let channel = Usage {
        page: 0xffff,
        id: 0x00e0,
    };
    let fx = fixture(IBM);
    assert!(fx.feature.contains_key(&0xff));
    let mut desc = parse(&fx.descriptor).unwrap();
    let mut on = std::collections::BTreeSet::new();
    for f in &desc.fields {
        let top = f.path().as_str() == "UPS.ffff:00e0";
        if skip.contains(&f.report_id) {
            assert!(top && f.usage == channel, "{f:?}");
            on.insert(f.report_id);
        } else {
            assert!(!top, "channel on {:#04x}", f.report_id);
        }
    }
    assert_eq!(on, skip);
    desc.drop_reports(&skip);
    assert!(desc.fields.iter().all(|f| !skip.contains(&f.report_id)));
    assert!(desc.arrays.iter().all(|a| !skip.contains(&a.report_id)));
}

/// 04b3 is a general vendor id: the IBM profile claims 04b3:0001 only with
/// both of the unit's strings. Another product or manufacturer string, or
/// none, runs generic-pdc.
#[test]
fn ibm_match_needs_both_strings() {
    let d = db();
    let base = ident(&fixture(IBM));
    let pick = |i: HidIdentity| {
        let s = select(&d, &HidMatcher::new(i), None);
        assert!(s.error.is_none(), "{:?}", s.error);
        (s.profile.unwrap().id.clone(), s.how)
    };
    assert_eq!(pick(base.clone()).0, "ibm-1000va-tower");
    for (key, val) in [
        ("product", Some("IBM 6000 VA LCD 4U Rack UPS")),
        ("manufacturer", Some("Other")),
        ("product", None),
        ("manufacturer", None),
    ] {
        let mut i = base.clone();
        match val {
            Some(v) => i.strings.insert(key.into(), v.into()),
            None => i.strings.remove(key),
        };
        assert_eq!(pick(i), ("generic-pdc".into(), How::Generic), "{key}");
    }
    let mut other_pid = base;
    other_pid.pid = 0x0002;
    assert_eq!(pick(other_pid).0, "generic-pdc");
}

const MINUTEMAN: &str = "fixtures/minuteman/05dd-a011-ed2000rm2u";

/// Every value and flag `base` reads, `now` reads the same; `now` adds
/// exactly `want` (none of which `base` reads) and nothing else.
fn adds_only(
    tag: &str,
    now: &rupsd_types::CanonicalSnapshot,
    base: &rupsd_types::CanonicalSnapshot,
    want: &[(&str, f64)],
) {
    for (k, w) in want {
        assert!(!base.values.contains_key(*k), "{tag} {k}: base reads it");
        let g = number(now, k).unwrap_or_else(|| panic!("{tag} {k}: missing"));
        assert!((g - w).abs() < 1e-9, "{tag} {k}: {g} != {w}");
    }
    // raw.* keys drop out once a profile maps their path.
    for (k, g) in base.values.iter().filter(|(k, _)| !k.starts_with("raw.")) {
        assert_eq!(now.values.get(k).map(|v| &v.v), Some(&g.v), "{tag} {k}");
    }
    let added: Vec<&str> = now
        .values
        .keys()
        .map(|k| &**k)
        .filter(|k| !base.values.contains_key(*k) && !k.starts_with("raw."))
        .filter(|k| !want.iter().any(|(w, _)| w == k))
        .collect();
    assert!(added.is_empty(), "{tag}: {added:?}");
    assert_eq!(now.status, base.status, "{tag}");
}

/// The Minuteman ED2000RM2U (05dd:a011) selects minuteman-hid, which
/// extends tripplite-hid. It reads the input, battery, load, nominal and
/// transfer values the firmware keeps under PowerSummary.Input,
/// BatterySystem, OutletSystem, PowerConverter and the one UPS.Flow, and
/// keeps every value and flag generic-pdc reads. The log was taken on
/// mains with a full battery.
#[test]
fn minuteman_a011_reads_the_tripplite_layout() {
    use rupsd_types::{Flag, Power};
    let want: &[(&str, f64)] = &[
        // PowerSummary.Input.Voltage (121.8) before the converter's 121.7.
        ("input.voltage", 121.8),
        ("input.voltage.nominal", 120.0),
        ("input.frequency", 59.9),
        ("input.transfer.low", 84.0),
        ("input.transfer.high", 144.0),
        ("output.voltage.nominal", 120.0),
        ("output.frequency.nominal", 60.0),
        ("battery.voltage", 54.4),
        ("battery.voltage.nominal", 48.0),
        // 291 K.
        ("battery.temperature", 17.9),
        ("ups.load", 11.0),
        ("ups.power.nominal", 2000.0),
    ];
    let d = db();
    let fx = fixture(MINUTEMAN);
    let sel = select(&d, &HidMatcher::new(ident(&fx)), None);
    assert!(sel.error.is_none(), "{:?}", sel.error);
    assert_eq!(sel.how, How::Matched);
    assert_eq!(sel.profile.unwrap().id, "minuteman-hid");
    let now = evaluate(&d, "minuteman-hid", &fx, &[]);
    let gen_ = evaluate(&d, "generic-pdc", &fx, &[]);
    adds_only("a011", &now, &gen_, want);
    for (k, w) in [
        ("battery.charge", 100.0),
        ("battery.runtime", 4338.0),
        ("output.voltage", 120.0),
        ("output.frequency", 59.9),
        ("output.current", 1.7),
        ("ups.realpower", 189.0),
    ] {
        let g = number(&gen_, k).unwrap_or_else(|| panic!("{k}: missing"));
        assert!((g - w).abs() < 1e-9, "{k}: {g} != {w}");
    }
    assert_eq!(
        now.values.get("ups.beeper.status").map(|v| &v.v),
        Some(&rupsd_types::Scalar::Text("enabled".into()))
    );
    assert_eq!(now.status.power, Power::OnLine);
    assert!(now.status.flags.contains(Flag::OnLine));
    for f in [Flag::OnBattery, Flag::LowBattery, Flag::ShutdownImminent] {
        assert!(!now.status.flags.contains(f), "{f:?}");
        assert!(!now.status.unknown.contains(f), "{f:?} unknown");
    }
}

/// tripplite-hid matches the standard-protocol 09ae PIDs; 05dd is shared, so a011 selects
/// minuteman-hid only with both Minuteman strings and runs generic-pdc
/// without them.
#[test]
fn tripplite_matches_09ae_and_a011_only_with_its_strings() {
    let d = db();
    let pick = |i: HidIdentity| {
        let s = select(&d, &HidMatcher::new(i), None);
        assert!(s.error.is_none(), "{:?}", s.error);
        s.profile.unwrap().id.clone()
    };
    let a011 = ident(&fixture(MINUTEMAN));
    assert_eq!(pick(a011.clone()), "minuteman-hid");
    let on_09ae = |pid: u16| {
        let mut t = a011.clone();
        t.vid = 0x09ae;
        t.pid = pid;
        pick(t)
    };
    for pid in [
        0x1003, 0x1010, 0x1330, 0x2005, 0x2014, 0x3008, 0x3015, 0x3017,
    ] {
        assert_eq!(on_09ae(pid), "tripplite-hid", "{pid:#06x}");
    }
    for pid in [0x3023, 0x3025, 0x3027, 0x4001, 0x4008] {
        assert_eq!(on_09ae(pid), "tripplite-hid", "{pid:#06x}");
    }
    assert_eq!(on_09ae(0x3028), "tripplite-3028");
    // The older protocol (0001), the two PIDs reported to carry the 3028
    // exponent defect without bytes, and unknown PIDs stay on generic-pdc.
    for pid in [0x0001, 0x3016, 0x3024, 0x1011, 0x4009] {
        assert_eq!(on_09ae(pid), "generic-pdc", "{pid:#06x}");
    }
    for (k, v) in [("manufacturer", "Other"), ("product", "UPS")] {
        let mut o = a011.clone();
        o.strings.insert(k.into(), v.into());
        assert_eq!(pick(o), "generic-pdc", "{k}");
    }
    let mut other_pid = a011;
    other_pid.pid = 0xa0a0;
    assert_eq!(pick(other_pid), "generic-pdc");
}

const TL3028: &str = "fixtures/tripplite/09ae-3028-smart1500psglcd";

/// The SMART1500PSGLCD (09ae:3028) declares unit exponent 1 on its volts,
/// hertz and amps while it sends tenths. tripplite-3028 patches the
/// exponents by path and report; the captured unit (on mains, charging,
/// no load) then reads its true values. No decoded values came with the
/// capture, so the expected ones are here.
#[test]
fn tripplite_3028_patch_reads_true_values() {
    use rupsd_types::{Flag, Power};
    let d = db();
    let fx = fixture(TL3028);
    let sel = select(&d, &HidMatcher::new(ident(&fx)), None);
    assert!(sel.error.is_none(), "{:?}", sel.error);
    assert_eq!(sel.how, How::Matched);
    assert_eq!(sel.profile.unwrap().id, "tripplite-3028");
    let fixed = evaluate(&d, "tripplite-3028", &fx, &[]);
    for (k, w) in [
        ("output.voltage", 119.6),
        ("input.voltage", 120.2),
        ("battery.voltage", 27.3),
        ("input.frequency", 60.0),
        ("output.frequency", 60.0),
        ("output.current", 0.0),
        ("battery.charge", 93.0),
        ("battery.charge.warning", 30.0),
        ("battery.runtime", 10800.0),
        ("ups.load", 0.0),
        ("ups.realpower", 0.0),
    ] {
        let g = number(&fixed, k).unwrap_or_else(|| panic!("{k}: missing"));
        assert!((g - w).abs() < 1e-9, "{k}: {g} != {w}");
    }
    assert_eq!(
        fixed.values.get("ups.status").map(|v| &v.v),
        Some(&rupsd_types::Scalar::Text("OL CHRG".into()))
    );
    assert_eq!(fixed.status.power, Power::OnLine);
    for f in [Flag::OnLine, Flag::Charging] {
        assert!(fixed.status.flags.contains(f), "{f:?}");
    }
    for f in [Flag::OnBattery, Flag::LowBattery, Flag::ShutdownImminent] {
        assert!(!fixed.status.flags.contains(f), "{f:?}");
        assert!(!fixed.status.unknown.contains(f), "{f:?} unknown");
    }
    // Without the patch the volts read as millionths and the 6000 Hz reads
    // fall outside the family's bound: the patch is what fixes them.
    let family = evaluate(&d, "tripplite-hid", &fx, &[]);
    for k in ["output.voltage", "input.voltage", "battery.voltage"] {
        let g = number(&family, k).unwrap_or_else(|| panic!("{k}: missing"));
        assert!(g < 0.01, "{k}: {g}");
    }
    for k in ["input.frequency", "output.frequency"] {
        assert!(!family.values.contains_key(k), "{k}");
    }
    let gen_ = evaluate(&d, "generic-pdc", &fx, &[]);
    assert_eq!(number(&gen_, "output.frequency"), Some(6000.0));
    assert_eq!(fixed.status, gen_.status);
}

/// Each 3028 patch lands on exactly one field, at the report the
/// descriptor declares, where exponent 1 sat; nothing else of the
/// descriptor changes.
#[test]
fn tripplite_3028_patches_land_where_declared() {
    let d = db();
    let fx = fixture(TL3028);
    let patches = chain_patches(&d, "tripplite-3028");
    assert_eq!(patches.len(), 7);
    let before = parse(&fx.descriptor).unwrap();
    let mut after = before.clone();
    let out = patch::apply(&mut after, &patches);
    assert!(
        out.iter()
            .all(|o| matches!(o, patch::PatchOutcome::Applied { matched: 1 })),
        "{out:?}"
    );
    for (b, a) in before.fields.iter().zip(&after.fields) {
        let hit = patches
            .iter()
            .any(|p| p.report == b.report_id && p.path == b.path().as_str());
        if hit {
            let p = b.path();
            assert_eq!(b.unit_exponent, 1, "{}", p.as_str());
            // Tenths: volts carry 10^7 in the HID unit, hertz and amps none.
            let want = if p.as_str().ends_with("Voltage") {
                6
            } else {
                -1
            };
            assert_eq!(a.unit_exponent, want, "{}", p.as_str());
        } else {
            assert_eq!(a, b);
        }
    }
    // The other 09ae PIDs and the a011 carry no patch.
    assert!(chain_patches(&d, "tripplite-hid").is_empty());
    assert!(chain_patches(&d, "minuteman-hid").is_empty());
}

/// The Input.Voltage (0x31) and Input.ConfigVoltage (0x30) patch lands on
/// every layout that has those fields at those reports and on no other;
/// none of them declares a physical range of its own, so the physical
/// range follows the widened logical one.
#[test]
fn apc_input_voltage_patch_lands_where_declared() {
    let d = db();
    let patches = chain_patches(&d, "apc-hid");
    let paths: Vec<(&str, u8)> = patches
        .iter()
        .map(|p| (p.path.as_str(), p.report))
        .collect();
    assert_eq!(
        paths,
        [
            ("UPS.Input.Voltage", 0x31),
            ("UPS.Input.ConfigVoltage", 0x30)
        ]
    );
    let mut files: Vec<String> = APC_DUMPS
        .iter()
        .flat_map(|s| dumps_in(&format!("{APC}{s}")))
        .collect();
    files.sort();
    let mut landed = Vec::new();
    for file in &files {
        let fx = fixture_file(file);
        let mut desc = parse(&fx.descriptor).unwrap();
        let before = desc.clone();
        let out = patch::apply(&mut desc, &patches);
        let applied = out
            .iter()
            .map(|o| match o {
                patch::PatchOutcome::Applied { matched: 1 } => true,
                patch::PatchOutcome::Unmatched => false,
                other => panic!("{file}: {other:?}"),
            })
            .collect::<Vec<_>>();
        assert!(applied[0] == applied[1], "{file}: {out:?}");
        if !applied[0] {
            assert_eq!(desc.fields, before.fields, "{file}");
            continue;
        }
        landed.push(file.trim_start_matches(APC).to_owned());
        for (p, want) in [(&patches[0], 0..=600), (&patches[1], 0..=255)] {
            let at = |d: &rupsd_driver_hid::descriptor::ReportDescriptor| {
                d.fields
                    .iter()
                    .find(|f| f.report_id == p.report && f.path().as_str() == p.path)
                    .unwrap()
                    .clone()
            };
            let (old, new) = (at(&before), at(&desc));
            assert!(old.physical_defaulted, "{file} {}", p.path);
            assert_eq!(new.logical_min..=new.logical_max, want, "{file}");
            assert_eq!(new.physical_min..=new.physical_max, want, "{file}");
        }
    }
    assert_eq!(
        landed,
        [
            "bx2200mi/replay-windows.dump",
            "bx2200mi/replay.dump",
            "es850g2/replay.dump",
            "xs1400u/replay.dump",
            "xs1500m/replay.dump",
        ]
    );
}

/// The 0x31 bound on a 120 V layout (XS 1500M, declared 0..255): 300 V,
/// above the declared range, reads through apc-hid; a garbage reading of
/// 58468 (`31 64 e4`) stays out of range and drops.
#[test]
fn apc_input_voltage_bound_reads_high_drops_garbage() {
    let d = db();
    let base = fixture(&format!("{APC}xs1500m"));
    let with = |bytes: &[u8]| {
        let mut fx = base.clone();
        fx.feature.insert(0x31, bytes.to_vec());
        number(&evaluate(&d, "apc-hid", &fx, &[]), "input.voltage")
    };
    assert_eq!(with(&[0x31, 0x78, 0x00]), Some(120.0));
    assert_eq!(with(&[0x31, 0x2c, 0x01]), Some(300.0));
    assert_eq!(
        number(
            &evaluate(
                &d,
                "generic-pdc",
                &{
                    let mut fx = base.clone();
                    fx.feature.insert(0x31, vec![0x31, 0x2c, 0x01]);
                    fx
                },
                &[]
            ),
            "input.voltage"
        ),
        None
    );
    assert_eq!(with(&[0x31, 0x64, 0xe4]), None);
    // Inside the 0..600 patch, the plausibility bound: 480 V reads, 481 not.
    assert_eq!(with(&[0x31, 0xe0, 0x01]), Some(480.0));
    assert_eq!(with(&[0x31, 0xe1, 0x01]), None);
}

/// The Smart-UPS 3000 (051d:0003) exposes only PowerSummary and a vendor
/// page; generic-pdc is selected without a tie and reads what exists.
#[test]
fn apc_smart_ups_3000_reads_on_generic_pdc() {
    let d = db();
    let fx = fixture("fixtures/apc/051d-0003-smart-ups-3000");
    let sel = select(&d, &HidMatcher::new(ident(&fx)), None);
    assert!(sel.error.is_none(), "{:?}", sel.error);
    assert_eq!(sel.profile.unwrap().id, "generic-pdc");
    let snap = evaluate(&d, "generic-pdc", &fx, &[]);
    assert_eq!(number(&snap, "battery.charge"), Some(100.0));
    assert_eq!(number(&snap, "battery.runtime"), Some(1212.0));
    assert_eq!(number(&snap, "battery.voltage.nominal"), Some(48.0));
    let v = number(&snap, "battery.voltage").unwrap();
    assert!((v - 51.28).abs() < 0.05, "{v}");
    let status = format!("{:?}", snap.values["ups.status"].v);
    assert!(status.contains("OL"), "{status}");
    for k in ["input.voltage", "output.voltage", "ups.load"] {
        assert!(!snap.values.contains_key(k), "{k}");
    }
}

/// The ES 650Y's Output.ConfigVoltage (0x2d) reads 2300 for 230 V, but
/// the Smart-UPS 1000 declares the same path at the same report
/// (220..240): a unit-exponent patch there would misread it, so the
/// profile leaves the field alone.
#[test]
fn apc_es650y_output_nominal_is_left_alone() {
    let d = db();
    let es = fixture(&format!("{APC}es650y"));
    assert_eq!(
        number(&evaluate(&d, "apc-hid", &es, &[]), "output.voltage.nominal"),
        Some(2300.0)
    );
    let smart = parse(&fixture(&format!("{APC}smart-ups-1000")).descriptor).unwrap();
    assert!(
        smart
            .fields
            .iter()
            .any(|f| f.report_id == 0x2d && f.path().as_str() == "UPS.Output.ConfigVoltage")
    );
    assert!(
        !chain_patches(&d, "apc-hid")
            .iter()
            .any(|p| p.report == 0x2d)
    );
}

const CPS: &str = "fixtures/cyberpower/0764-0501-";

/// The CyberPower fixtures (0501, and 0601 under both retail brands)
/// select `cyberpower-hid` and read the values NUT logged, output.voltage
/// and the EC850LCD's realpower.nominal through the profile's descriptor
/// patches, and the 0601 rack units' values where NUT's own were wrong
/// (3.1 V for 233.5, 253 for 227, 296 W for 1320, 22.4 V for 48).
#[test]
fn cyberpower_fixtures_map_output_values() {
    use rupsd_types::{Flag, Power};
    type Want = &'static [(&'static str, Option<f64>)];
    let table: &[(&str, Option<Power>, Want)] = &[
        (
            "cyberpower/0764-0501-cp900epfclcd",
            Some(Power::OnLine),
            &[
                ("ups.load", Some(5.0)),
                ("ups.realpower.nominal", Some(540.0)),
                ("output.voltage", Some(243.0)),
                ("input.voltage", Some(243.0)),
                ("battery.voltage", Some(24.0)),
            ],
        ),
        (
            "cyberpower/0764-0501-cp1500pfclcd",
            Some(Power::OnLine),
            &[
                ("ups.load", Some(3.0)),
                ("ups.realpower.nominal", Some(900.0)),
                ("output.voltage", Some(121.0)),
                ("input.voltage", Some(121.0)),
                ("battery.voltage", Some(24.0)),
            ],
        ),
        (
            "cyberpower/0764-0501-ec850lcd",
            Some(Power::OnLine),
            &[
                ("ups.load", Some(17.0)),
                ("ups.realpower.nominal", Some(510.0)),
                ("output.voltage", Some(119.0)),
                ("battery.voltage", Some(14.3)),
                // 16-bit Input fields the patches widen: unchanged.
                ("input.voltage", Some(119.0)),
                ("input.voltage.nominal", Some(120.0)),
            ],
        ),
        (
            "cyberpower/0764-0501-vp1600elcd",
            Some(Power::OnLine),
            &[
                ("ups.load", Some(0.0)),
                ("ups.realpower.nominal", Some(960.0)),
                ("output.voltage", Some(234.0)),
                ("battery.voltage", Some(26.6)),
            ],
        ),
        (
            "cyberpower/0764-0501-cp1500avrlcda",
            Some(Power::OnLine),
            &[
                ("ups.load", Some(21.0)),
                ("ups.realpower.nominal", Some(900.0)),
                ("ups.power.nominal", Some(1500.0)),
                ("ups.realpower", Some(189.0)),
                ("output.voltage", Some(118.0)),
                ("input.transfer.low", Some(100.0)),
                ("input.transfer.high", Some(139.0)),
                // 16-bit fields the patches widen: unchanged.
                ("battery.voltage", Some(27.0)),
                ("battery.voltage.nominal", Some(24.0)),
                ("input.voltage", Some(118.0)),
            ],
        ),
        // NUT never read report 0x22: no status.
        (
            "cyberpower/0764-0501-stseries",
            None,
            &[
                ("battery.charge", Some(100.0)),
                ("battery.runtime", Some(8202.0)),
                ("battery.voltage", Some(13.8)),
            ],
        ),
        // The log holds no value reads.
        ("cyberpower/0764-0501-cp1500c", None, &[]),
        (
            "powerwalker/0764-0601-vi2200rle",
            Some(Power::OnLine),
            &[
                ("output.voltage", Some(233.5)),
                ("ups.load", Some(17.0)),
                ("ups.realpower.nominal", Some(1320.0)),
                ("input.voltage", Some(234.1)),
                ("input.voltage.nominal", Some(230.0)),
                ("input.transfer.low", Some(165.0)),
                ("input.transfer.high", Some(290.0)),
                ("battery.voltage", Some(27.5)),
            ],
        ),
        (
            "powerwalker/0764-0601-vi500r1u",
            Some(Power::OnLine),
            &[
                ("output.voltage", Some(235.8)),
                ("ups.load", Some(38.0)),
                ("ups.realpower.nominal", Some(300.0)),
                ("input.voltage", Some(236.3)),
                ("input.transfer.low", Some(165.0)),
                ("input.transfer.high", Some(290.0)),
                ("battery.voltage", Some(13.6)),
                ("battery.voltage.nominal", Some(12.0)),
                // Declared 0..0 and sent as 230; NUT logs 0.
                ("input.voltage.nominal", Some(230.0)),
            ],
        ),
        (
            "cyberpower/0764-0601-or600erm1u",
            Some(Power::OnLine),
            &[
                ("output.voltage", Some(227.0)),
                ("input.transfer.low", Some(195.0)),
                ("input.transfer.high", Some(257.0)),
                ("ups.load", Some(20.0)),
                ("ups.power.nominal", Some(600.0)),
                ("ups.realpower", Some(67.0)),
                ("ups.realpower.nominal", Some(360.0)),
                ("input.voltage", Some(227.0)),
                ("battery.voltage", Some(13.5)),
            ],
        ),
        (
            "cyberpower/0764-0601-or2200lcdrt2u",
            Some(Power::OnLine),
            &[
                ("output.voltage", Some(119.0)),
                ("input.transfer.low", Some(90.0)),
                ("input.transfer.high", Some(140.0)),
                ("ups.load", Some(46.0)),
                ("ups.realpower.nominal", Some(1320.0)),
                ("battery.voltage", Some(24.0)),
            ],
        ),
        (
            "cyberpower/0764-0601-pr3000elcdsl",
            Some(Power::OnLine),
            &[
                ("input.transfer.low", Some(208.0)),
                ("input.transfer.high", Some(249.0)),
                ("output.voltage", Some(225.0)),
                ("ups.load", Some(6.0)),
                ("ups.realpower.nominal", Some(2700.0)),
                // Raw 480 (0.1 V) and 230, 225 V, out of the declared
                // ranges until the patches widen them.
                ("battery.voltage", Some(48.0)),
                ("battery.voltage.nominal", Some(48.0)),
                ("input.voltage", Some(225.0)),
                ("input.voltage.nominal", Some(230.0)),
            ],
        ),
    ];
    let d = db();
    for (dir, power, want) in table {
        let slug = dir.rsplit('-').next().unwrap();
        let fx = fixture(&format!("fixtures/{dir}"));
        let sel = select(&d, &HidMatcher::new(ident(&fx)), None);
        assert!(sel.error.is_none(), "{slug}: {:?}", sel.error);
        assert_eq!(sel.profile.unwrap().id, "cyberpower-hid", "{slug}");
        let cps = evaluate(&d, "cyberpower-hid", &fx, &[]);
        for (k, v) in *want {
            let got = number(&cps, k);
            match (got, v) {
                (Some(g), Some(w)) => assert!((g - w).abs() < 1e-9, "{slug} {k}: {g} != {w}"),
                (None, None) => {}
                _ => panic!("{slug} {k}: {got:?}, want {v:?}"),
            }
        }
        if let Some(p) = power {
            assert_eq!(cps.status.power, *p, "{slug}");
        }
        // The Output flags and test result, where the log read them: known,
        // false, no test run.
        let (flags, test): (&[Flag], Option<&str>) = match slug {
            "cp900epfclcd" | "cp1500pfclcd" | "cp1500avrlcda" => {
                (&[Flag::Overload, Flag::Boost], Some("not_run"))
            }
            "ec850lcd" => (&[Flag::Overload], Some("not_run")),
            "vp1600elcd" => (&[Flag::Overload, Flag::Boost, Flag::Buck], Some("not_run")),
            "or600erm1u" | "or2200lcdrt2u" => (&[Flag::Overload, Flag::Boost], Some("not_run")),
            "pr3000elcdsl" => (&[Flag::Overload, Flag::Boost, Flag::Buck], Some("passed")),
            "vi2200rle" | "vi500r1u" => (&[Flag::Overload, Flag::Boost, Flag::Buck], None),
            _ => (&[], None),
        };
        for f in flags {
            assert!(!cps.status.unknown.contains(*f), "{slug} {f:?} unknown");
            assert!(!cps.status.flags.contains(*f), "{slug} {f:?} set");
        }
        if let Some(t) = test {
            assert_eq!(
                cps.values.get("ups.test.result").map(|v| &v.v),
                Some(&rupsd_types::Scalar::Text(t.into())),
                "{slug}"
            );
        }
        // Nothing generic-pdc reads is lost or changed.
        let gen_ = evaluate(&d, "generic-pdc", &fx, &[]);
        for k in [
            "battery.charge",
            "battery.runtime",
            "battery.voltage",
            "battery.voltage.nominal",
            "input.voltage",
            "input.voltage.nominal",
            "input.transfer.low",
            "input.transfer.high",
            "ups.beeper.status",
        ] {
            if let Some(g) = gen_.values.get(k) {
                assert_eq!(cps.values.get(k).map(|v| &v.v), Some(&g.v), "{slug} {k}");
            }
        }
        assert_eq!(cps.status.power, gen_.status.power, "{slug}");
        for f in [
            Flag::OnLine,
            Flag::OnBattery,
            Flag::LowBattery,
            Flag::ShutdownImminent,
            Flag::Charging,
            Flag::Discharging,
        ] {
            assert_eq!(
                cps.status.flags.contains(f),
                gen_.status.flags.contains(f),
                "{slug} {f:?}"
            );
            assert_eq!(
                cps.status.unknown.contains(f),
                gen_.status.unknown.contains(f),
                "{slug} {f:?}"
            );
        }
    }
}

/// `report` replaced by `bytes` in fixture `dir`, through cyberpower-hid:
/// `var` as read, and whether every other value and the status stay as
/// the unchanged fixture reads them.
fn cps_with(dir: &str, report: u8, bytes: &[u8], var: &str) -> (Option<f64>, bool) {
    cps_with_patched(dir, report, bytes, var, &[])
}

/// [`cps_with`] with `extra` descriptor patches on top of the chain's.
fn cps_with_patched(
    dir: &str,
    report: u8,
    bytes: &[u8],
    var: &str,
    extra: &[DescriptorPatch],
) -> (Option<f64>, bool) {
    let d = db();
    let base = fixture(dir);
    let mut fx = base.clone();
    fx.feature.insert(report, bytes.to_vec());
    let before = evaluate(&d, "cyberpower-hid", &base, extra);
    let after = evaluate(&d, "cyberpower-hid", &fx, extra);
    let rest = |s: &rupsd_types::CanonicalSnapshot| {
        s.values
            .iter()
            .filter(|(k, _)| k.as_ref() != var)
            .map(|(k, v)| (k.clone(), v.v.clone()))
            .collect::<Vec<_>>()
    };
    let same = rest(&before) == rest(&after) && before.status == after.status;
    (number(&after, var), same)
}

/// The widened Output.Voltage (0x12) on cp1500avrlcda: a crossed reply
/// (58468) is no value, 0 V and 480 V read (the bound is inclusive), 481
/// does not, and nothing else changes.
#[test]
fn cyberpower_widened_output_voltage_drops_implausible_reads() {
    let dir = format!("{CPS}cp1500avrlcda");
    let at = |b: &[u8]| cps_with(&dir, 0x12, b, "output.voltage");
    assert_eq!(at(&[0x12, 0x64, 0xe4]), (None, true));
    assert_eq!(at(&[0x12, 0x00, 0x00]), (Some(0.0), true));
    assert_eq!(at(&[0x12, 0xe0, 0x01]), (Some(480.0), true));
    assert_eq!(at(&[0x12, 0xe1, 0x01]), (None, true));
    assert_eq!(at(&[0x12, 0x76, 0x00]), (Some(118.0), true));
}

/// The widened Input.Voltage (0x0f) on vi2200rle, sent in 0.1 V: 4810
/// raw (481 V) and a crossed reply are no value, 4790 (479 V) reads, the logged 2341 reads
/// 234.1, and nothing else changes.
#[test]
fn cyberpower_widened_input_voltage_bound_fits_tenth_volt_layouts() {
    let dir = "fixtures/powerwalker/0764-0601-vi2200rle";
    let at = |b: &[u8]| cps_with(dir, 0x0f, b, "input.voltage");
    assert_eq!(at(&[0x0f, 0xca, 0x12]), (None, true));
    let (v, same) = at(&[0x0f, 0xb6, 0x12]);
    assert!(same && (v.unwrap() - 479.0).abs() < 1e-9, "{v:?}");
    assert_eq!(at(&[0x0f, 0x64, 0xe4]), (None, true));
    let (v, same) = at(&[0x0f, 0x25, 0x09]);
    assert!(same && (v.unwrap() - 234.1).abs() < 1e-9, "{v:?}");
}

/// The widened battery voltages (0x09, 0x0a) on pr3000elcdsl, sent in
/// 0.1 V: a crossed reply is no value, the logged 48 V reads.
#[test]
fn cyberpower_widened_battery_voltages_drop_implausible_reads() {
    let dir = "fixtures/cyberpower/0764-0601-pr3000elcdsl";
    for (report, var) in [(0x0a, "battery.voltage"), (0x09, "battery.voltage.nominal")] {
        let at = |b: &[u8]| cps_with(dir, report, b, var);
        assert_eq!(at(&[report, 0x64, 0xe4]), (None, true), "{var}");
        assert_eq!(at(&[report, 0xe0, 0x01]), (Some(48.0), true), "{var}");
        assert_eq!(at(&[report, 0x70, 0x17]), (Some(600.0), true), "{var}");
        assert_eq!(at(&[report, 0x71, 0x17]), (None, true), "{var}");
    }
}

/// A test patch on `path` at `report`, so a bound edge reaches the
/// pipeline.
fn test_patch(path: &str, report: u8, set: Value) -> DescriptorPatch {
    serde_json::from_value(json!({"path": path, "report": report, "set": set})).unwrap()
}

/// [`test_patch`] widening the field to 0..65535.
fn widen(path: &str, report: u8) -> DescriptorPatch {
    test_patch(
        path,
        report,
        json!({"logical_min": 0, "logical_max": 65535}),
    )
}

/// Bound edges of the other bounded voltages, each on one layout with the
/// field widened by a test patch so the edge reaches the pipeline: 480 V
/// reads, 481 does not, and nothing else changes.
#[test]
fn cyberpower_bound_edges_of_nominals_and_transfer_points() {
    let vi = "fixtures/powerwalker/0764-0601-vi2200rle";
    let cases = [
        (vi, "UPS.Input.ConfigVoltage", 0x0e, "input.voltage.nominal"),
        (
            vi,
            "UPS.Input.LowVoltageTransfer",
            0x10,
            "input.transfer.low",
        ),
        (
            vi,
            "UPS.Input.HighVoltageTransfer",
            0x11,
            "input.transfer.high",
        ),
        // No CyberPower layout carries Output.ConfigVoltage; the ES 650Y
        // has it at 0x2d, read through cyberpower-hid here.
        (
            "fixtures/apc/051d-0002-es650y",
            "UPS.Output.ConfigVoltage",
            0x2d,
            "output.voltage.nominal",
        ),
    ];
    for (dir, path, report, var) in cases {
        let p = [widen(path, report)];
        let at = |lo: u8| cps_with_patched(dir, report, &[report, lo, 0x01], var, &p);
        assert_eq!(at(0xe0), (Some(480.0), true), "{var}");
        assert_eq!(at(0xe1), (None, true), "{var}");
    }
}

/// ups.power.nominal on or600erm1u (0x18, second field, 600 VA): with a
/// test physical range ten times the logical one (0..40000 to 0..400000,
/// exact at 10000), 10000 raw is 100000 VA and reads, 10001 does not.
#[test]
fn cyberpower_power_nominal_bound_edge() {
    let dir = "fixtures/cyberpower/0764-0601-or600erm1u";
    let p = [test_patch(
        "UPS.Output.ConfigApparentPower",
        0x18,
        json!({"logical_min": 0, "logical_max": 40000, "physical_min": 0, "physical_max": 400000}),
    )];
    let at = |hi: [u8; 2]| {
        cps_with_patched(
            dir,
            0x18,
            &[0x18, 0x68, 0x01, hi[0], hi[1]],
            "ups.power.nominal",
            &p,
        )
    };
    assert_eq!(at([0x58, 0x02]), (Some(6000.0), true));
    assert_eq!(at([0x10, 0x27]), (Some(100000.0), true));
    assert_eq!(at([0x11, 0x27]), (None, true));
}

/// Every CyberPower, PowerWalker and APC dump reads the same values and
/// status through its profile with and without the `valid` keys: the
/// bounds drop nothing a fixture reads.
#[test]
fn valid_bounds_change_no_fixture_value() {
    let d = db();
    let at = BootTime(Duration::from_secs(1));
    let files: Vec<String> = fixture_files()
        .into_iter()
        .filter(|f| {
            [
                "fixtures/cyberpower/",
                "fixtures/powerwalker/",
                "fixtures/apc/",
            ]
            .iter()
            .any(|p| f.starts_with(p))
        })
        .collect();
    assert!(files.len() >= 19, "{files:?}");
    let mut stripped = 0;
    for file in &files {
        let fx = fixture_file(file);
        let sel = select(&d, &HidMatcher::new(ident(&fx)), None);
        let id = sel
            .profile
            .unwrap_or_else(|| panic!("{file}: no profile"))
            .id
            .clone();
        let layers = || {
            d.chain(&id)
                .unwrap()
                .into_iter()
                .map(Layer::from_profile)
                .collect::<Vec<Layer>>()
        };
        let mut bare = layers();
        for l in &mut bare {
            for v in l.variables.values_mut() {
                if let Some(m) = v.as_object_mut() {
                    stripped += usize::from(m.remove("valid").is_some());
                }
            }
        }
        let desc = parse(&fx.descriptor).unwrap();
        let r = read_all(
            &desc,
            &ReplayTransport::new(fx.clone()),
            &chain_patches(&d, &id),
            at,
        );
        let eval = |l: &[Layer]| {
            Pipeline::load(l, Registry::builtin(), None)
                .unwrap()
                .evaluate(&r.snapshot, "hid", at)
        };
        let (with, without) = (eval(&layers()), eval(&bare));
        let vals = |s: &rupsd_types::CanonicalSnapshot| {
            s.values
                .iter()
                .map(|(k, v)| (k.clone(), v.v.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(vals(&with), vals(&without), "{file} ({id})");
        assert_eq!(with.status, without.status, "{file} ({id})");
    }
    assert!(stripped > 0);
}

/// The widened ConfigActivePower (0x18, signed, declared from -1) on
/// ec850lcd: -1 W is no value; the logged 510 W and the patched maximum
/// 32767 W read (the bound is 0..100000).
#[test]
fn cyberpower_widened_realpower_nominal_drops_negative_reads() {
    let dir = format!("{CPS}ec850lcd");
    let at = |b: &[u8]| cps_with(&dir, 0x18, b, "ups.realpower.nominal");
    assert_eq!(at(&[0x18, 0xfe, 0x01]), (Some(510.0), true));
    assert_eq!(at(&[0x18, 0xff, 0x7f]), (Some(32767.0), true));
    assert_eq!(at(&[0x18, 0xff, 0xff]), (None, true));
}

/// The CP 1500C declares one-value transfer ranges (90..90, 140..140,
/// 8 bit, report 0x10). Its log reads no values, so this checks only that
/// the patched ranges cover the transfer points the other 120 V fixtures
/// carry (low 88, 96, 100; high 139, 140), and that the 8-bit
/// Output.Voltage keeps its 0..255 (the 16-bit patch does not fit it).
#[test]
fn cyberpower_cp1500c_transfer_ranges_cover_120v_points() {
    let d = db();
    let fx = fixture(&format!("{CPS}cp1500c"));
    let mut desc = parse(&fx.descriptor).unwrap();
    let range = |desc: &rupsd_driver_hid::descriptor::ReportDescriptor, path: &str, id: u8| {
        let f = desc
            .fields
            .iter()
            .find(|f| f.report_id == id && f.path().as_str() == path)
            .unwrap();
        f.logical_min..=f.logical_max
    };
    let (low, high) = (
        "UPS.Input.LowVoltageTransfer",
        "UPS.Input.HighVoltageTransfer",
    );
    assert_eq!(range(&desc, low, 0x10), 90..=90);
    assert_eq!(range(&desc, high, 0x10), 140..=140);
    let out = patch::apply(&mut desc, &chain_patches(&d, "cyberpower-hid"));
    assert!(
        matches!(out[0], patch::PatchOutcome::Rejected(_)),
        "{out:?}"
    );
    assert_eq!(range(&desc, "UPS.Output.Voltage", 0x12), 0..=255);
    for v in [88, 96, 100] {
        assert!(range(&desc, low, 0x10).contains(&v), "low {v}");
    }
    for v in [139, 140] {
        assert!(range(&desc, high, 0x10).contains(&v), "high {v}");
    }
}

/// Where the voltage patches land on every CyberPower layout
/// (0501 and 0601): applied on the 16-bit fields, rejected on the 8-bit
/// ones (which keep 0..255), unmatched where the report ids differ. Every
/// field they touch declares no physical range of its own (it follows the
/// logical one), so widening the logical range keeps the scale.
#[test]
fn cyberpower_voltage_patches_land_on_wide_fields_only() {
    use patch::PatchOutcome;
    let all = [
        "cyberpower/0764-0501-cp1500avrlcda",
        "cyberpower/0764-0501-cp1500c",
        "cyberpower/0764-0501-cp1500pfclcd",
        "cyberpower/0764-0501-cp900epfclcd",
        "cyberpower/0764-0501-ec850lcd",
        "cyberpower/0764-0501-stseries",
        "cyberpower/0764-0501-vp1600elcd",
        "cyberpower/0764-0601-or2200lcdrt2u",
        "cyberpower/0764-0601-or600erm1u",
        "cyberpower/0764-0601-pr3000elcdsl",
        "powerwalker/0764-0601-vi2200rle",
        "powerwalker/0764-0601-vi500r1u",
    ];
    let battery_16 = [
        "cp1500avrlcda",
        "or600erm1u",
        "pr3000elcdsl",
        "vi2200rle",
        "vi500r1u",
    ];
    let input_16 = [
        "cp1500avrlcda",
        "cp1500pfclcd",
        "cp900epfclcd",
        "ec850lcd",
        "or600erm1u",
        "pr3000elcdsl",
        "vi2200rle",
        "vi500r1u",
    ];
    let no_ids = ["stseries", "vp1600elcd"];
    // (path, report, layouts where it applies; elsewhere rejected unless
    // the layout has no such report).
    let cases: [(&str, u8, Vec<&str>); 4] = [
        ("UPS.PowerSummary.ConfigVoltage", 0x09, battery_16.to_vec()),
        ("UPS.PowerSummary.Voltage", 0x0a, battery_16.to_vec()),
        // 0..255 fits every layout's field, 8 or 16 bit.
        (
            "UPS.Input.ConfigVoltage",
            0x0e,
            all.iter()
                .map(|d| d.rsplit('-').next().unwrap())
                .filter(|s| !no_ids.contains(s))
                .collect(),
        ),
        ("UPS.Input.Voltage", 0x0f, input_16.to_vec()),
    ];
    let d = db();
    let patches = chain_patches(&d, "cyberpower-hid");
    for dir in all {
        let slug = dir.rsplit('-').next().unwrap();
        let fx = fixture(&format!("fixtures/{dir}"));
        let mut desc = parse(&fx.descriptor).unwrap();
        let before = desc.clone();
        let out = patch::apply(&mut desc, &patches);
        for (path, id, applied) in &cases {
            let i = patches
                .iter()
                .position(|p| p.path == *path && p.report == *id)
                .unwrap_or_else(|| panic!("no patch for {path} {id:#04x}"));
            let field = |desc: &rupsd_driver_hid::descriptor::ReportDescriptor| {
                desc.fields
                    .iter()
                    .filter(|f| f.report_id == *id && f.path().as_str() == *path)
                    .map(|f| {
                        (
                            f.bit_size,
                            f.logical_min,
                            f.logical_max,
                            f.physical_defaulted,
                        )
                    })
                    .collect::<Vec<_>>()
            };
            let (was, now) = (field(&before), field(&desc));
            match &out[i] {
                PatchOutcome::Applied { .. } => {
                    assert!(applied.contains(&slug), "{slug} {path}: applied");
                    let max = patches[i].set.logical_max.unwrap();
                    for (bits, _, _, defaulted) in &was {
                        assert!(max <= 255 || *bits == 16, "{slug} {path}: {bits} bits");
                        assert!(defaulted, "{slug} {path}: declares a physical range");
                    }
                    assert!(now.iter().all(|f| f.1 == 0 && f.2 == max), "{slug} {path}");
                }
                PatchOutcome::Rejected(_) => {
                    assert!(!applied.contains(&slug), "{slug} {path}: rejected");
                    assert_eq!(was, now, "{slug} {path}");
                    assert!(was.iter().all(|f| f.0 == 8), "{slug} {path}: {was:?}");
                }
                PatchOutcome::Unmatched => {
                    assert!(no_ids.contains(&slug), "{slug} {path}: unmatched");
                }
            }
        }
    }
}

/// The embedded profiles plus `extra` as `profiles.d` files.
fn db_with(extra: &[String]) -> ProfileDb {
    let names: Vec<String> = (0..extra.len()).map(|i| format!("extra{i}.yaml")).collect();
    let mut src: Vec<_> = EMBEDDED
        .iter()
        .map(|(n, t)| (Origin::Embedded, *n, *t))
        .collect();
    for (n, t) in names.iter().zip(extra) {
        src.push((Origin::ProfilesD, n.as_str(), t.as_str()));
    }
    ProfileDb::new(&[driver_spec()], &src)
}

/// A child of cyberpower-hid matching one descriptor by hash, with its
/// own `hid:` block.
fn cps_child(id: &str, sha: &str, hid: &str) -> String {
    format!(
        "schema: 1\nprofile_version: 1\nid: {id}\nextends: cyberpower-hid\ndriver: hid\n\
         match:\n  hid:\n    usb:\n      vid: 0x0764\n      pid: [0x0501]\n    \
         descriptor_sha256: \"{sha}\"\nhid:\n{hid}"
    )
}

/// A profile's `hid.descriptor_patches` reach the fixture replay
/// as they reach the driver. cp1500avrlcda's Output.Voltage (0x12)
/// declares 136..142 and sends 118: with the patch the value reads,
/// with it removed it does not. The hash that selects the profile is the
/// raw descriptor's.
#[test]
fn profile_patches_widen_the_replayed_range() {
    use rupsd_driver_hid::patch::descriptor_sha256;
    let fx = fixture(&format!("{CPS}cp1500avrlcda"));
    let sha = descriptor_sha256(&fx.descriptor);
    assert_eq!(ident(&fx).descriptor_sha256.as_deref(), Some(sha.as_str()));
    let widen = "  descriptor_patches:\n    - path: UPS.Output.Voltage\n      report: 0x12\n      \
                 set:\n        logical_min: 0\n        logical_max: 65535\n";
    let drop_ = "  descriptor_patches:\n    - path: UPS.Output.Voltage\n      report: 0x12\n      \
                 remove: true\n";
    let d = db_with(&[cps_child("cps-widened", &sha, widen)]);
    let sel = select(&d, &HidMatcher::new(ident(&fx)), None);
    assert!(sel.error.is_none(), "{:?}", sel.error);
    assert_eq!(sel.profile.unwrap().id, "cps-widened");
    let s = evaluate(&d, "cps-widened", &fx, &[]);
    assert_eq!(number(&s, "output.voltage"), Some(118.0));

    let d = db_with(&[cps_child("cps-raw", &sha, drop_)]);
    assert_eq!(
        select(&d, &HidMatcher::new(ident(&fx)), None)
            .profile
            .unwrap()
            .id,
        "cps-raw"
    );
    assert_eq!(
        number(&evaluate(&d, "cps-raw", &fx, &[]), "output.voltage"),
        None
    );
    assert_eq!(
        number(&evaluate(&d, "generic-pdc", &fx, &[]), "output.voltage"),
        None
    );
}

/// Merge through `extends`: a child replaces a parent's patch by path and
/// report, removes another and adds its own; order stays the parent's.
#[test]
fn profile_patches_merge_through_extends() {
    let parent = "schema: 1\nprofile_version: 1\nid: fam\nabstract: true\ndriver: hid\nhid:\n  \
                  descriptor_patches:\n    - path: A.B\n      report: 1\n      set:\n        \
                  logical_max: 10\n    - path: A.C\n      report: 1\n      set:\n        \
                  logical_max: 20\n    - path: A.B\n      report: 2\n      set:\n        \
                  unit_exponent: -1\n";
    let child = "schema: 1\nprofile_version: 1\nid: model\nabstract: true\nextends: fam\n\
                 driver: hid\nhid:\n  descriptor_patches:\n    - path: A.D\n      report: 3\n      \
                 set:\n        logical_min: 0\n    - path: A.B\n      report: 1\n      set:\n        \
                 logical_max: 99\n    - path: A.C\n      report: 1\n      remove: true\n";
    let d = db_with(&[parent.to_owned(), child.to_owned()]);
    let got: Vec<(String, u8, Option<i64>)> = chain_patches(&d, "model")
        .into_iter()
        .map(|p| (p.path, p.report, p.set.logical_max))
        .collect();
    assert_eq!(
        got,
        [
            ("A.B".to_owned(), 1, Some(99)),
            ("A.B".to_owned(), 2, None),
            ("A.D".to_owned(), 3, None),
        ]
    );
    assert_eq!(chain_patches(&d, "fam").len(), 3);
}

/// A malformed patch (unknown key, removed key, bad shape) is a profile
/// load error: the profiles.d child is skipped, so the device gets the
/// parent and its patches rather than a chain with none.
#[test]
fn a_bad_patch_is_a_load_error() {
    let fx = fixture(&format!("{CPS}cp1500avrlcda"));
    let sha = rupsd_driver_hid::patch::descriptor_sha256(&fx.descriptor);
    let bad = [
        (
            "typo",
            "  descriptor_patches:\n    - path: A.B\n      report: 1\n      set:\n        \
                  logical_mx: 9\n",
        ),
        (
            "reason",
            "  descriptor_patches:\n    - path: A.B\n      report: 1\n      reason: x\n      \
                    set:\n        logical_max: 9\n",
        ),
        ("shape", "  descriptor_patches:\n    path: A.B\n"),
        (
            "no-set",
            "  descriptor_patches:\n    - path: A.B\n      report: 1\n",
        ),
    ];
    for (what, hid) in bad {
        let d = db_with(&[cps_child("cps-bad", &sha, hid)]);
        let e = d
            .errors()
            .iter()
            .find(|e| e.source == "extra0.yaml")
            .unwrap_or_else(|| panic!("{what}: no load error"));
        assert!(
            e.message.contains("cps-bad") && e.message.contains("hid.descriptor_patches"),
            "{what}: {}",
            e.message
        );
        assert!(d.chain("cps-bad").is_err(), "{what}");
        let sel = select(&d, &HidMatcher::new(ident(&fx)), None);
        assert_eq!(sel.profile.unwrap().id, "cyberpower-hid", "{what}");
        assert!(!chain_patches(&d, "cyberpower-hid").is_empty());
    }
}

/// A profile's `hid.skip_reports` reach the replay as they reach
/// the driver: the widened Output.Voltage (0x12) reads 118 until a child
/// skips its report, then it has no value; a grandchild removing the id
/// brings it back.
#[test]
fn skipped_reports_have_no_value() {
    let fx = fixture(&format!("{CPS}cp1500avrlcda"));
    let sha = rupsd_driver_hid::patch::descriptor_sha256(&fx.descriptor);
    let widen = "  descriptor_patches:\n    - path: UPS.Output.Voltage\n      report: 0x12\n      \
                 set:\n        logical_min: 0\n        logical_max: 65535\n";
    let d = db_with(&[cps_child("cps-widened", &sha, widen)]);
    assert_eq!(
        number(&evaluate(&d, "cps-widened", &fx, &[]), "output.voltage"),
        Some(118.0)
    );
    let skip = format!("{widen}  skip_reports: [0x12, \"0xfe\"]\n");
    let back = "schema: 1\nprofile_version: 1\nid: cps-back\nextends: cps-skip\ndriver: hid\n\
                hid:\n  skip_reports:\n    - report: 0x12\n      remove: true\n";
    let d = db_with(&[cps_child("cps-skip", &sha, &skip), back.to_owned()]);
    assert!(d.errors().is_empty(), "{:?}", d.errors());
    assert_eq!(
        chain_skip(&d, "cps-skip").into_iter().collect::<Vec<_>>(),
        [0x12, 0xfe]
    );
    assert_eq!(
        number(&evaluate(&d, "cps-skip", &fx, &[]), "output.voltage"),
        None
    );
    assert_eq!(
        chain_skip(&d, "cps-back").into_iter().collect::<Vec<_>>(),
        [0xfe]
    );
    assert_eq!(
        number(&evaluate(&d, "cps-back", &fx, &[]), "output.voltage"),
        Some(118.0)
    );
}

/// Layers union their ids through `extends`; a child removes one with
/// the shape a patch uses for `remove`.
#[test]
fn skipped_reports_merge_through_extends() {
    let parent = "schema: 1\nprofile_version: 1\nid: fam\nabstract: true\ndriver: hid\nhid:\n  \
                  skip_reports: [0xfe, 0xff]\n";
    let child = "schema: 1\nprofile_version: 1\nid: model\nabstract: true\nextends: fam\n\
                 driver: hid\nhid:\n  skip_reports:\n    - 0x30\n    - report: \"0xff\"\n      \
                 remove: true\n";
    let d = db_with(&[parent.to_owned(), child.to_owned()]);
    assert!(d.errors().is_empty(), "{:?}", d.errors());
    let got: Vec<u8> = chain_skip(&d, "model").into_iter().collect();
    assert_eq!(got, [0x30, 0xfe]);
    assert_eq!(chain_skip(&d, "fam").len(), 2);
}

/// A bad skip entry is a profile load error, like a bad patch.
#[test]
fn a_bad_skip_entry_is_a_load_error() {
    let fx = fixture(&format!("{CPS}cp1500avrlcda"));
    let sha = rupsd_driver_hid::patch::descriptor_sha256(&fx.descriptor);
    let bad = [
        ("zero", "  skip_reports: [0]\n"),
        ("wide", "  skip_reports: [256]\n"),
        ("text", "  skip_reports: [fe]\n"),
        ("shape", "  skip_reports: 0xfe\n"),
        ("keep", "  skip_reports:\n    - report: 0xfe\n"),
        (
            "extra",
            "  skip_reports:\n    - report: 0xfe\n      remove: true\n      why: x\n",
        ),
    ];
    for (what, hid) in bad {
        let d = db_with(&[cps_child("cps-bad", &sha, hid)]);
        let e = d
            .errors()
            .iter()
            .find(|e| e.source == "extra0.yaml")
            .unwrap_or_else(|| panic!("{what}: no load error"));
        assert!(
            e.message.contains("cps-bad") && e.message.contains("hid.skip_reports"),
            "{what}: {}",
            e.message
        );
        assert!(d.chain("cps-bad").is_err(), "{what}");
    }
}

/// Every embedded profile's patches load, and only these carry any: no
/// other profile reads differently since the driver applies them.
#[test]
fn embedded_profile_patches_load() {
    let d = db();
    let mut with: Vec<String> = Vec::new();
    for (name, _) in EMBEDDED {
        let id = name.rsplit('/').next().unwrap().trim_end_matches(".yaml");
        if !chain_patches(&d, id).is_empty() {
            with.push(id.to_owned());
        }
    }
    assert_eq!(
        with,
        [
            "apc-hid",
            "apc-rs-1200s",
            "cyberpower-hid",
            "kstar-hid",
            "legrand-keor-sp",
            "liebert-gxt",
            "liebert-psa",
            "liebert-psi5",
            "tripplite-3028",
            "vertiv-gxt5",
            "wallecube-w150"
        ]
    );
}

/// One profile line as the style check sees it: `code` without comments
/// and without the text of quoted scalars, and the items of every flow
/// sequence that opens as a value (quotes kept).
struct Line {
    code: String,
    seqs: Vec<Vec<String>>,
}

/// A quote opens a scalar only at the start of a value: line start (after
/// indent), after `- ` or `: `, or after `[`, `{` or `,` in flow context.
fn at_value(last: Option<char>, prev: char) -> bool {
    match last {
        None => true,
        Some('[' | '{' | ',') => true,
        Some(':' | '-') => prev.is_whitespace(),
        _ => false,
    }
}

fn scan_line(line: &str) -> Line {
    let mut code = String::new();
    let mut seqs = Vec::new();
    // Open flow sequence: (depth, items, current item).
    let mut seq: Option<(usize, Vec<String>, String)> = None;
    let mut quote: Option<char> = None;
    let mut last: Option<char> = None;
    let mut prev = ' ';
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        let keep = |c: char, seq: &mut Option<(usize, Vec<String>, String)>| {
            if let Some((_, _, item)) = seq.as_mut() {
                item.push(c);
            }
        };
        match quote {
            Some('"') => {
                keep(c, &mut seq);
                if c == '\\' {
                    if let Some(n) = chars.next() {
                        keep(n, &mut seq);
                    }
                } else if c == '"' {
                    quote = None;
                }
            }
            Some(_) => {
                keep(c, &mut seq);
                if c == '\'' {
                    if chars.peek() == Some(&'\'') {
                        chars.next();
                        keep('\'', &mut seq);
                    } else {
                        quote = None;
                    }
                }
            }
            None => {
                if c == '#' && prev.is_whitespace() {
                    break;
                }
                if (c == '"' || c == '\'') && at_value(last, prev) {
                    quote = Some(c);
                    keep(c, &mut seq);
                    last = Some(c);
                    prev = c;
                    continue;
                }
                code.push(c);
                match (&mut seq, c) {
                    (None, '[') if at_value(last, prev) => {
                        seq = Some((1, Vec::new(), String::new()));
                    }
                    (Some((d, _, item)), '[' | '{') => {
                        *d += 1;
                        item.push(c);
                    }
                    (Some((d, items, item)), ']' | '}') => {
                        *d -= 1;
                        if *d == 0 {
                            items.push(std::mem::take(item));
                            let (_, items, _) = seq.take().unwrap();
                            seqs.push(items);
                        } else {
                            item.push(c);
                        }
                    }
                    (Some((1, items, item)), ',') => items.push(std::mem::take(item)),
                    (Some((_, _, item)), _) => item.push(c),
                    (None, _) => {}
                }
                if !c.is_whitespace() {
                    last = Some(c);
                }
            }
        }
        prev = c;
    }
    Line { code, seqs }
}

/// Every line of a profile; block scalar bodies (`>`, `|` and their
/// chomping forms) come out empty.
fn scan(text: &str) -> Vec<Line> {
    const BLOCK: [&str; 6] = [">", ">-", ">+", "|", "|-", "|+"];
    let mut out = Vec::new();
    let mut block: Option<usize> = None;
    for line in text.lines() {
        let indent = line.len() - line.trim_start().len();
        if let Some(b) = block {
            if line.trim().is_empty() || indent > b {
                out.push(Line {
                    code: String::new(),
                    seqs: Vec::new(),
                });
                continue;
            }
            block = None;
        }
        let l = scan_line(line);
        let toks: Vec<&str> = l.code.split_whitespace().collect();
        if let [.., key, ind] = toks[..]
            && BLOCK.contains(&ind)
            && (key.ends_with(':') || key == "-")
        {
            block = Some(indent);
        }
        out.push(l);
    }
    out
}

/// A usage path or a dotted name (`UPS.Flow.[4].ConfigVoltage`,
/// `ups.load`), not a number, a code or free text.
fn is_path(item: &str) -> bool {
    let s = item.trim().trim_matches(['"', '\'']);
    if s.contains("UPS.") {
        return true;
    }
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() >= 2
        && s.starts_with(|c: char| c.is_ascii_alphabetic())
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_-[]".contains(c))
        })
}

/// Style errors of one profile text (profiles/README.md, Style).
fn style_errors(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (i, (raw, l)) in text.lines().zip(scan(text)).enumerate() {
        let at = i + 1;
        if raw.chars().count() > 100 {
            out.push(format!("line {at}: over 100 chars; {STYLE}"));
        }
        if l.code.contains('{') {
            out.push(format!(
                "line {at}: flow mapping; write it block style, {STYLE}"
            ));
        }
        let low = raw.to_ascii_lowercase();
        if let Some(w) = SOURCE_WORDS.iter().find(|w| low.contains(*w)) {
            out.push(format!(
                "line {at}: names a source (`{w}`); profiles never say where they come from, {STYLE}"
            ));
        }
        let key = l.code.trim_start().trim_start_matches("- ");
        let path_key = key.starts_with("from:") || key.starts_with("write:");
        if l.seqs.iter().any(|s| {
            s.iter().any(|x| is_path(x)) || (path_key && s.iter().any(|x| !x.trim().is_empty()))
        }) {
            out.push(format!(
                "line {at}: a list of usage paths is a block sequence; {STYLE}"
            ));
        }
    }
    out
}

const STYLE: &str = "see profiles/README.md (Style)";

/// Words that point at where a profile's knowledge came from.
const SOURCE_WORDS: &[&str] = &[
    "http://",
    "https://",
    "github",
    "nut#",
    "issue",
    "quirks",
    "docs/",
    "fixtures/",
    "research",
    "winpower",
    "viewpower",
    "powerchute",
    "powerpanel",
    "poweralert",
];

#[test]
fn style_flags_a_flow_mapping() {
    assert_eq!(style_errors("a: { b: 1 }\n").len(), 1);
    assert_eq!(style_errors("a:\n  - { b: 1 }\n").len(), 1);
}

#[test]
fn style_ignores_braces_in_comments_and_quotes() {
    assert!(style_errors("a: 1 # {comment}\n# {b}\n").is_empty());
    assert!(style_errors("a: \"{x}\"\nb: 'it''s {'\n").is_empty());
    // An escaped quote does not close a double-quoted scalar.
    assert!(style_errors("a: \"say \\\" {x}\"\n").is_empty());
}

#[test]
fn style_ignores_braces_in_block_scalars() {
    let t = "reason: >-\n  a { b }\n\n  c { d }\nnext: |\n  e { f }\nlast: 1\n";
    assert!(style_errors(t).is_empty(), "{:?}", style_errors(t));
    // The block ends where the indent drops back.
    let t = "reason: >-\n  a { b }\nnext: { c: 1 }\n";
    assert_eq!(style_errors(t).len(), 1);
}

#[test]
fn style_an_apostrophe_in_a_plain_scalar_is_not_a_quote() {
    assert_eq!(style_errors("reason: the UPS's { field }\n").len(), 1);
    assert_eq!(style_errors("reason: a \"b\" { c }\n").len(), 1);
}

#[test]
fn style_flags_flow_sequences_of_paths() {
    for bad in [
        "from: [UPS.A.B, UPS.C]\n",
        "write: [UPS.A.B]\n",
        "a:\n  from: [\"UPS.Flow.[4].ConfigVoltage\"]\n",
        "derive:\n  product: [ups.load, ups.realpower.nominal]\n",
        "a:\n  - path: x\n    from: [p]\n",
    ] {
        let e = style_errors(bad);
        assert_eq!(e.len(), 1, "{bad:?}: {e:?}");
        assert!(e[0].contains(STYLE), "{e:?}");
    }
}

#[test]
fn style_rejects_source_mentions() {
    for bad in [
        "# Seen in nut#1.\na: 1\n",
        "a: 1 # https://example.org\n",
        "# See docs/notes.md.\na: 1\n",
        "# As the vendor's WinPower does.\na: 1\n",
    ] {
        let e = style_errors(bad);
        assert_eq!(e.len(), 1, "{bad:?}: {e:?}");
        assert!(e[0].contains("names a source"), "{e:?}");
    }
}

#[test]
fn style_allows_short_scalar_flow_lists() {
    let t = "pid: [0x0002, 0xffff]\nreadback: [3, 2]\nnames: [\"a b\", \"c d\"]\n\
             transform: [invert]\nraw: [-1]\nscale: [0.01]\nfrom: []\n\
             names: [\"a/b-x.md\"]\n";
    assert!(style_errors(t).is_empty(), "{:?}", style_errors(t));
}

#[test]
fn style_flags_long_lines() {
    let t = format!("a: {}\n", "x".repeat(98));
    assert_eq!(style_errors(&t).len(), 1);
}

#[test]
fn profiles_are_block_style_and_short() {
    for (n, t) in EMBEDDED {
        let e = style_errors(t);
        assert!(e.is_empty(), "profiles/{n}:\n{}", e.join("\n"));
    }
}

const KSTAR: &str = "fixtures/kstar/09d6-0001-ups-hi";

/// The KSTAR UPS HI (09d6:0001, a flat Power Device layout) selects
/// `kstar-hid`. generic-pdc reads it badly: charge 1500 (capacity units),
/// no input voltage or frequency, no status at all. The profile reads
/// input 222.1 V and 49.8 Hz, the charge and its limits in percent of the
/// 1500-unit full charge (100, 10, 30), and on line from
/// PowerSummary.ACPresent. Nothing else changes. The log was taken on
/// mains only, at full charge.
#[test]
fn kstar_reads_input_status_and_charge_in_percent() {
    use rupsd_types::{Flag, Power};
    let d = db();
    let fx = fixture(KSTAR);
    let sel = select(&d, &HidMatcher::new(ident(&fx)), None);
    assert!(sel.error.is_none(), "{:?}", sel.error);
    assert_eq!(sel.how, How::Matched);
    assert_eq!(sel.profile.unwrap().id, "kstar-hid");
    let k = evaluate(&d, "kstar-hid", &fx, &[]);
    let gen_ = evaluate(&d, "generic-pdc", &fx, &[]);
    // What generic-pdc reads today: a charge that is not a percentage.
    assert_eq!(number(&gen_, "battery.charge"), Some(1500.0));
    assert_eq!(gen_.status.power, Power::Unknown);
    let added = [("input.voltage", 222.1), ("input.frequency", 49.8)];
    for (key, w) in added {
        assert!(!gen_.values.contains_key(key), "{key}: generic reads it");
        let g = number(&k, key).unwrap_or_else(|| panic!("{key}: missing"));
        assert!((g - w).abs() < 1e-9, "{key}: {g} != {w}");
    }
    let rescaled = [
        ("battery.charge", 1500.0, 100.0),
        ("battery.charge.low", 150.0, 10.0),
        ("battery.charge.warning", 450.0, 30.0),
    ];
    for (key, raw, pct) in rescaled {
        assert_eq!(number(&gen_, key), Some(raw), "{key}");
        let g = number(&k, key).unwrap_or_else(|| panic!("{key}: missing"));
        assert!((g - pct).abs() < 1e-9, "{key}: {g} != {pct}");
    }
    for (key, g) in gen_.values.iter().filter(|(x, _)| !x.starts_with("raw.")) {
        if rescaled.iter().any(|(r, _, _)| *r == &**key) {
            continue;
        }
        assert_eq!(k.values.get(key).map(|v| &v.v), Some(&g.v), "{key}");
    }
    let extra: Vec<&str> = k
        .values
        .keys()
        .map(|x| &**x)
        .filter(|x| !gen_.values.contains_key(*x) && !x.starts_with("raw."))
        .filter(|x| !added.iter().any(|(a, _)| a == x))
        .filter(|x| !matches!(*x, "ups.status" | "battery.runtime"))
        .collect();
    assert!(extra.is_empty(), "{extra:?}");
    assert_eq!(number(&k, "battery.voltage.nominal"), Some(12.0));
    // Runtime is only on Input 0x0f, read beside Feature 0x0f because
    // kstar-hid opts in; generic-pdc reads Feature 0x0f only.
    assert_eq!(number(&k, "battery.runtime"), Some(7200.0));
    assert_eq!(number(&gen_, "battery.runtime"), None);
    assert_eq!(k.status.power, Power::OnLine);
    assert!(k.status.flags.contains(Flag::OnLine));
    for f in [Flag::OnBattery, Flag::Charging, Flag::Discharging] {
        assert!(!k.status.flags.contains(f), "{f:?}");
        assert!(!k.status.unknown.contains(f), "{f:?} unknown");
    }
    // No standard usage for these on this layout: unknown, not false.
    for f in [Flag::LowBattery, Flag::ShutdownImminent, Flag::Overload] {
        assert!(k.status.unknown.contains(f), "{f:?} known");
    }
}

/// The exponent patches land on report 0x01's Voltage and Frequency only:
/// report 0x65 carries the same usages with other exponents and keeps
/// them.
#[test]
fn kstar_patches_land_on_report_0x01_only() {
    let d = db();
    let fx = fixture(KSTAR);
    let raw = parse(&fx.descriptor).unwrap();
    let mut patched = raw.clone();
    let outcomes = patch::apply(&mut patched, &chain_patches(&d, "kstar-hid"));
    assert_eq!(outcomes.len(), 2);
    let mut changed = Vec::new();
    for (a, b) in raw.fields.iter().zip(&patched.fields) {
        if a != b {
            assert_eq!(a.report_id, 0x01, "{b:?}");
            changed.push((b.path().as_str().to_owned(), b.unit_exponent));
        }
    }
    let mut want = vec![("UPS.Voltage".to_owned(), 6); 4];
    want.push(("UPS.Frequency".to_owned(), -1));
    assert_eq!(changed, want);
}

/// Bounds on the patched report 0x01 fields (input voltage 16 bit at
/// offset 0 in 0.1 V, frequency 16 bit at bit 72 in 0.1 Hz): 480 V and
/// 100 Hz read, one step above is no value.
#[test]
fn kstar_input_bound_edges() {
    let d = db();
    let base = fixture(KSTAR);
    let read = |volts: u16, hz: u16| {
        let mut fx = base.clone();
        let r = fx.feature.get_mut(&0x01).unwrap();
        r[1..3].copy_from_slice(&volts.to_le_bytes());
        r[10..12].copy_from_slice(&hz.to_le_bytes());
        let s = evaluate(&d, "kstar-hid", &fx, &[]);
        (number(&s, "input.voltage"), number(&s, "input.frequency"))
    };
    assert_eq!(read(2221, 498), (Some(222.1), Some(49.8)));
    assert_eq!(read(4800, 1000), (Some(480.0), Some(100.0)));
    assert_eq!(read(4801, 1001), (None, None));
}

/// The status mapping, exercised by flipping the ACPresent bit of the
/// replayed report (a test of the mapping, not device evidence: no dump
/// shows the unit on battery). ACPresent 0 reads on battery.
#[test]
fn kstar_ac_present_off_reads_on_battery() {
    use rupsd_types::{Flag, Power};
    let d = db();
    let mut fx = fixture(KSTAR);
    // ACPresent is bit 232 after the id byte: byte 30, bit 0.
    let r = fx.feature.get_mut(&0x0f).unwrap();
    assert_eq!(r[30] & 1, 1);
    r[30] &= !1;
    let s = evaluate(&d, "kstar-hid", &fx, &[]);
    assert_eq!(s.status.power, Power::OnBattery);
    assert!(s.status.flags.contains(Flag::OnBattery));
    assert!(!s.status.flags.contains(Flag::OnLine));
}

/// The charge bound is on the raw count: 1500 units read 100 %, 1501 is
/// no value. RemainingCapacity is 24 bit at bit 208 of Feature 0x0f.
#[test]
fn kstar_charge_bound_edge() {
    let d = db();
    let base = fixture(KSTAR);
    let read = |units: u32| {
        let mut fx = base.clone();
        let r = fx.feature.get_mut(&0x0f).unwrap();
        r[27..30].copy_from_slice(&units.to_le_bytes()[..3]);
        number(&evaluate(&d, "kstar-hid", &fx, &[]), "battery.charge")
    };
    assert_eq!(read(1500), Some(100.0));
    assert_eq!(read(750), Some(50.0));
    assert_eq!(read(0), Some(0.0));
    assert_eq!(read(1501), None);
}

/// kstar-hid claims 09d6:0001 only with the unit's manufacturer and
/// product strings: another model on the VID:PID, or one without
/// strings, runs generic-pdc.
#[test]
fn kstar_match_needs_its_strings() {
    let d = db();
    let base = ident(&fixture(KSTAR));
    let pick = |i: HidIdentity| {
        let s = select(&d, &HidMatcher::new(i), None);
        assert!(s.error.is_none(), "{:?}", s.error);
        (s.profile.unwrap().id.clone(), s.how)
    };
    assert_eq!(pick(base.clone()).0, "kstar-hid");
    for (key, val) in [
        ("product", Some("Other UPS")),
        ("manufacturer", Some("Other")),
        ("product", None),
        ("manufacturer", None),
    ] {
        let mut i = base.clone();
        match val {
            Some(v) => i.strings.insert(key.into(), v.into()),
            None => i.strings.remove(key),
        };
        assert_eq!(pick(i), ("generic-pdc".into(), How::Generic), "{key}");
    }
}

const PCM: &str = "fixtures/powercom/0d9f-0004-";

/// Every PowerCOM 0d9f:0004 run with the 996-byte descriptor: the dump,
/// whether the unit was on battery, then charge, runtime, input voltage
/// and load as the run's own bytes give them. Only the SPT-1000-II's
/// second run is on battery (input 0, discharging).
const PCM_RUNS: &[(&str, bool, f64, f64, f64, f64)] = &[
    ("bnt-800ap/replay.dump", false, 100.0, 800.0, 232.0, 19.0),
    ("bnt-800ap/run2.dump", false, 100.0, 800.0, 228.0, 20.0),
    ("bnt-800ap/run3.dump", false, 100.0, 800.0, 228.0, 17.0),
    ("bnt-800ap/run4.dump", false, 100.0, 800.0, 230.0, 17.0),
    ("rpt-800ap/replay.dump", false, 100.0, 800.0, 234.0, 5.0),
    ("rpt-800ap/run2.dump", false, 100.0, 800.0, 238.0, 3.0),
    ("spt-1000-ii/replay.dump", false, 100.0, 2100.0, 228.0, 6.0),
    ("spt-1000-ii/run2.dump", true, 78.0, 1500.0, 0.0, 7.0),
];

/// The 996-byte layout carries the status twice: PowerSummary.PresentStatus
/// on report 0x0a and PresentStatus on 0x26, same bits in the first byte.
/// They agree on every run, so the profile reads 0x0a. Each run reads the
/// power state it was in: on line on mains, on battery and discharging on
/// battery, never on line while on battery.
#[test]
fn powercom_runs_read_the_power_state_they_were_in() {
    use rupsd_types::{Flag, Power};
    let d = db();
    let mut on_battery = 0;
    for &(file, ob, charge, runtime, input, load) in PCM_RUNS {
        let file = format!("{PCM}{file}");
        let fx = fixture_file(&file);
        let sel = select(&d, &HidMatcher::new(ident(&fx)), None);
        assert!(sel.error.is_none(), "{file}: {:?}", sel.error);
        assert_eq!(sel.profile.unwrap().id, "powercom-hid", "{file}");
        assert_eq!(fx.feature[&0x0a][1], fx.feature[&0x26][1], "{file}");
        let s = evaluate(&d, "powercom-hid", &fx, &[]);
        let st = &s.status;
        if ob {
            on_battery += 1;
            assert_eq!(st.power, Power::OnBattery, "{file}");
            assert!(st.flags.contains(Flag::OnBattery), "{file}");
            assert!(st.flags.contains(Flag::Discharging), "{file}");
            assert!(!st.flags.contains(Flag::OnLine), "{file}");
            assert!(!st.flags.contains(Flag::Charging), "{file}");
        } else {
            assert_eq!(st.power, Power::OnLine, "{file}");
            assert!(st.flags.contains(Flag::OnLine), "{file}");
            assert!(!st.flags.contains(Flag::OnBattery), "{file}");
            assert!(!st.flags.contains(Flag::Discharging), "{file}");
        }
        for f in [Flag::LowBattery, Flag::ShutdownImminent, Flag::Overload] {
            assert!(!st.flags.contains(f), "{file}: {f:?}");
            assert!(!st.unknown.contains(f), "{file}: {f:?} unknown");
        }
        let want = [
            ("battery.charge", charge),
            ("battery.runtime", runtime),
            ("input.voltage", input),
            ("ups.load", load),
        ];
        for (key, w) in want {
            assert_eq!(number(&s, key), Some(w), "{file}: {key}");
        }
    }
    assert_eq!(on_battery, 1);
}

/// What the profile changes against generic-pdc on every run: battery
/// voltage and its nominal are gone (generic read the output voltage and
/// the 220 V mains rating there), load and temperature are added; every
/// other value and the status are generic-pdc's.
#[test]
fn powercom_drops_mains_as_battery_voltage_and_keeps_the_rest() {
    let d = db();
    for &(file, ..) in PCM_RUNS {
        let file = format!("{PCM}{file}");
        let fx = fixture_file(&file);
        let p = evaluate(&d, "powercom-hid", &fx, &[]);
        let g = evaluate(&d, "generic-pdc", &fx, &[]);
        let gv = number(&g, "battery.voltage").unwrap();
        assert_eq!(Some(gv), number(&g, "output.voltage"), "{file}");
        assert_eq!(number(&g, "battery.voltage.nominal"), Some(220.0), "{file}");
        for key in ["battery.voltage", "battery.voltage.nominal"] {
            assert!(!p.values.contains_key(key), "{file}: {key}");
        }
        assert!(!g.values.contains_key("ups.load"), "{file}");
        assert!(!g.values.contains_key("ups.temperature"), "{file}");
        // 25 degrees on the BNT and RPT units, 39 on the SPT.
        let t = number(&p, "ups.temperature").unwrap();
        assert!(t == 25.0 || t == 39.0, "{file}: {t}");
        for (key, v) in g.values.iter().filter(|(k, _)| !k.starts_with("raw.")) {
            if key.starts_with("battery.voltage") {
                continue;
            }
            assert_eq!(p.values.get(key).map(|x| &x.v), Some(&v.v), "{file}: {key}");
        }
        assert_eq!(p.status, g.status, "{file}");
    }
}

/// The profile claims 0d9f:0004 only with the 996-byte descriptor: the
/// 966-byte layout on the same VID:PID, a descriptor not read, or another
/// PID runs generic-pdc.
#[test]
fn powercom_match_needs_the_996_byte_descriptor() {
    let d = db();
    let base = ident(&fixture(&format!("{PCM}bnt-800ap")));
    let pick = |i: HidIdentity| {
        let s = select(&d, &HidMatcher::new(i), None);
        assert!(s.error.is_none(), "{:?}", s.error);
        (s.profile.unwrap().id.clone(), s.how)
    };
    assert_eq!(pick(base.clone()).0, "powercom-hid");
    // SHA-256 of the 966-byte descriptor.
    let other = "ab853ffe1f114ebad38c6c86ceffef77cecbd3bc7d8ba66300357f06f39322a6";
    let generic = ("generic-pdc".to_owned(), How::Generic);
    let mut i = base.clone();
    i.descriptor_sha256 = Some(other.into());
    assert_eq!(pick(i), generic);
    let mut i = base.clone();
    i.descriptor_sha256 = None;
    assert_eq!(pick(i), generic);
    let mut i = base;
    i.pid = 0x0001;
    assert_eq!(pick(i), generic);
}

/// No beeper command on these units; the battery test stays.
#[test]
fn powercom_offers_no_beeper_command() {
    let d = db();
    let names: Vec<String> = d
        .effective_commands("powercom-hid")
        .unwrap()
        .into_iter()
        .map(|c| c.name)
        .collect();
    assert_eq!(names, ["test.battery.start.quick", "test.battery.stop"]);
    let fx = fixture(&format!("{PCM}bnt-800ap"));
    let s = evaluate(&d, "powercom-hid", &fx, &[]);
    assert_eq!(
        s.values.get("ups.beeper.status").map(|v| &v.v),
        Some(&rupsd_types::Scalar::Text("enabled".into()))
    );
}

/// Two failures seen on this VID:PID, replayed as the driver meets them.
/// A 16-bit ConfigVoltage answered with 2 bytes (`1c dc`) is no value,
/// not zero-extended, and nothing else changes. A stalled GET_REPORT
/// 0x2e (the second Input.Voltage) leaves the input voltage to 0x1d.
#[test]
fn powercom_short_reply_and_failed_report() {
    use rupsd_driver_hid::descriptor::ReportKind;
    use rupsd_driver_hid::fixture::ErrKind;
    let d = db();
    let base = fixture(&format!("{PCM}bnt-800ap"));
    let before = evaluate(&d, "powercom-hid", &base, &[]);
    assert_eq!(number(&before, "input.voltage.nominal"), Some(220.0));
    let rest = |s: &rupsd_types::CanonicalSnapshot, skip: &str| {
        s.values
            .iter()
            .filter(|(k, _)| k.as_ref() != skip && !k.starts_with("raw."))
            .map(|(k, v)| (k.clone(), v.v.clone()))
            .collect::<Vec<_>>()
    };
    let mut fx = base.clone();
    fx.feature.insert(0x1c, vec![0x1c, 0xdc]);
    let short = evaluate(&d, "powercom-hid", &fx, &[]);
    assert_eq!(number(&short, "input.voltage.nominal"), None);
    let key = "input.voltage.nominal";
    assert_eq!(rest(&short, key), rest(&before, key));
    assert_eq!(short.status, before.status);
    let mut fx = base;
    fx.errors
        .insert((ReportKind::Feature, 0x2e), ErrKind::Stall);
    let stalled = evaluate(&d, "powercom-hid", &fx, &[]);
    assert_eq!(number(&stalled, "input.voltage"), Some(232.0));
    assert_eq!(rest(&stalled, ""), rest(&before, ""));
    assert_eq!(stalled.status, before.status);
}

/// BelowRemainingCapacityLimit (bit 4 of report 0x0a) reads low battery.
/// A test of the mapping, not device evidence: no run is low.
#[test]
fn powercom_low_battery_bit() {
    use rupsd_types::Flag;
    let d = db();
    let mut fx = fixture_file(&format!("{PCM}spt-1000-ii/run2.dump"));
    fx.feature.get_mut(&0x0a).unwrap()[1] |= 0x10;
    let s = evaluate(&d, "powercom-hid", &fx, &[]);
    assert!(s.status.flags.contains(Flag::LowBattery));
    assert!(s.status.flags.contains(Flag::OnBattery));
}

const EVER: &str = "fixtures/ever/2e51-0000-eco-pro-avr-cds";

/// The EVER ECO PRO AVR CDS (2e51:0000) selects `ever-hid`, which adds
/// the input and nominal values the unindexed PowerConverter.Input and
/// Flow collections carry and keeps every value and flag generic-pdc
/// reads.
#[test]
fn ever_reads_input_and_nominals() {
    use rupsd_types::{Flag, Power};
    let d = db();
    let fx = fixture(EVER);
    let sel = select(&d, &HidMatcher::new(ident(&fx)), None);
    assert!(sel.error.is_none(), "{:?}", sel.error);
    assert_eq!(sel.profile.unwrap().id, "ever-hid");
    let e = evaluate(&d, "ever-hid", &fx, &[]);
    let g = evaluate(&d, "generic-pdc", &fx, &[]);
    let added = [
        ("input.voltage", 222.0),
        ("input.frequency", 50.3),
        ("input.transfer.low", 184.0),
        ("input.transfer.high", 253.0),
        ("input.voltage.nominal", 230.0),
        ("input.frequency.nominal", 50.0),
        ("output.voltage.nominal", 230.0),
        ("output.frequency.nominal", 50.0),
        ("ups.power.nominal", 1000.0),
        ("ups.realpower.nominal", 650.0),
    ];
    for (key, w) in added {
        assert!(!g.values.contains_key(key), "{key}: generic reads it");
        let v = number(&e, key).unwrap_or_else(|| panic!("{key}: missing"));
        assert!((v - w).abs() < 1e-9, "{key}: {v} != {w}");
    }
    for (key, v) in g.values.iter().filter(|(k, _)| !k.starts_with("raw.")) {
        assert_eq!(e.values.get(key).map(|x| &x.v), Some(&v.v), "{key}");
    }
    assert_eq!(number(&e, "battery.voltage"), Some(26.3));
    assert_eq!(e.status, g.status);
    assert_eq!(e.status.power, Power::OnLine);
    assert!(!e.status.flags.contains(Flag::OnBattery));
}

/// The input bounds: 0x15 (16 bit, whole volts, declared 0..300) reads up
/// to 300 V; the frequency bound drops a crossed 0.1 Hz read.
#[test]
fn ever_input_bound_edges() {
    let d = db();
    let base = fixture(EVER);
    let read = |rid: u8, raw: u16, key: &str| {
        let mut fx = base.clone();
        fx.feature.get_mut(&rid).unwrap()[1..3].copy_from_slice(&raw.to_le_bytes());
        number(&evaluate(&d, "ever-hid", &fx, &[]), key)
    };
    assert_eq!(read(0x15, 300, "input.voltage"), Some(300.0));
    assert_eq!(read(0x15, 301, "input.voltage"), None);
    assert_eq!(read(0x18, 650, "input.frequency"), Some(65.0));
    assert_eq!(read(0x18, 651, "input.frequency"), None);
}

/// A stalled input flow (0x02) leaves Flow.ConfigVoltage to the battery
/// flow's 24 V on 0x05: the 100 V floor makes both voltage nominals no
/// value rather than 24 V.
#[test]
fn ever_failed_input_flow_is_no_nominal() {
    use rupsd_driver_hid::descriptor::ReportKind;
    use rupsd_driver_hid::fixture::ErrKind;
    let d = db();
    let mut fx = fixture(EVER);
    fx.errors
        .insert((ReportKind::Feature, 0x02), ErrKind::Stall);
    let s = evaluate(&d, "ever-hid", &fx, &[]);
    assert_eq!(number(&s, "input.voltage.nominal"), None);
    assert_eq!(number(&s, "output.voltage.nominal"), None);
    assert_eq!(number(&s, "input.frequency.nominal"), Some(50.0));
    // Without the stall it reads the input flow's 230 V.
    let g = evaluate(&d, "ever-hid", &fixture(EVER), &[]);
    assert_eq!(number(&g, "input.voltage.nominal"), Some(230.0));
}

/// ever-hid claims 2e51:0000 and ffff; the SINLINE on 2e51:0001 (no
/// descriptor seen) runs generic-pdc.
#[test]
fn ever_matches_2e51_0000_and_ffff_only() {
    let d = db();
    let base = ident(&fixture(EVER));
    let pick = |pid: u16| {
        let mut i = base.clone();
        i.pid = pid;
        let s = select(&d, &HidMatcher::new(i), None);
        assert!(s.error.is_none(), "{:?}", s.error);
        s.profile.unwrap().id.clone()
    };
    assert_eq!(pick(0x0000), "ever-hid");
    assert_eq!(pick(0x0001), "generic-pdc");
    assert_eq!(pick(0xffff), "ever-hid");
}

/// One Liebert or Vertiv dump through the profile it selects: the
/// selection is `id` by match, the profile reads each of
/// `want`, none of `absent`, the status text `status` with power on line,
/// and never a worse status than generic-pdc: every flag generic-pdc
/// knows keeps its value, and no on-battery, low-battery or shutdown
/// state appears. On the GXT4, GXT3 and GXT5 generic-pdc knows no flag,
/// so that loop checks nothing there; the explicit `status` and power
/// asserts carry it.
fn liebert_reads(
    file: &str,
    id: &str,
    want: &[(&str, f64)],
    absent: &[&str],
    status: &str,
) -> (
    rupsd_types::CanonicalSnapshot,
    rupsd_types::CanonicalSnapshot,
) {
    use rupsd_types::{Flag, Power};
    let d = db();
    let fx = fixture_file(file);
    let m = HidMatcher::new(ident(&fx));
    let sel = select(&d, &m, None);
    assert!(sel.error.is_none(), "{file}: {:?}", sel.error);
    assert_eq!(sel.how, How::Matched, "{file}");
    assert_eq!(sel.profile.unwrap().id, id, "{file}");
    let now = evaluate(&d, id, &fx, &[]);
    let gen_ = evaluate(&d, "generic-pdc", &fx, &[]);
    for (k, w) in want {
        let g = number(&now, k).unwrap_or_else(|| panic!("{file} {k}: missing"));
        assert!((g - w).abs() < 1e-6, "{file} {k}: {g} != {w}");
    }
    for k in absent {
        assert!(
            !now.values.contains_key(*k),
            "{file} {k}: {:?}",
            now.values.get(*k)
        );
    }
    assert_eq!(
        now.values.get("ups.status").map(|v| &v.v),
        Some(&rupsd_types::Scalar::Text(status.into())),
        "{file}"
    );
    assert_eq!(now.status.power, Power::OnLine, "{file}");
    for f in Flag::ALL {
        if !gen_.status.unknown.contains(f) {
            assert!(!now.status.unknown.contains(f), "{file} {f:?} lost");
            assert_eq!(
                now.status.flags.contains(f),
                gen_.status.flags.contains(f),
                "{file} {f:?}"
            );
        }
    }
    for f in [Flag::OnBattery, Flag::LowBattery, Flag::ShutdownImminent] {
        assert!(!now.status.flags.contains(f), "{file} {f:?}");
    }
    (now, gen_)
}

/// Each patch of profile `id` lands on the fields of its path and report
/// in the dump `file` and nowhere else, and `check` holds for each patched
/// field (before, after).
fn liebert_patches_land(
    file: &str,
    id: &str,
    count: usize,
    check: impl Fn(&rupsd_driver_hid::descriptor::Field, &rupsd_driver_hid::descriptor::Field),
) {
    let d = db();
    let fx = fixture_file(file);
    let patches = chain_patches(&d, id);
    assert_eq!(patches.len(), count, "{id}");
    let before = parse(&fx.descriptor).unwrap();
    let mut after = before.clone();
    let out = patch::apply(&mut after, &patches);
    assert!(
        out.iter()
            .all(|o| matches!(o, patch::PatchOutcome::Applied { matched } if *matched >= 1)),
        "{id}: {out:?}"
    );
    for (b, a) in before.fields.iter().zip(&after.fields) {
        let hit = patches
            .iter()
            .any(|p| p.report == b.report_id && p.path == b.path().as_str());
        if hit {
            check(b, a);
        } else {
            assert_eq!(a, b, "{id}");
        }
    }
}

const GXT4: &str = "fixtures/liebert/10af-0000-gxt4/replay.dump";
const GXT3: &str = "fixtures/liebert/10af-0008-gxt3/replay.dump";

/// The GXT4 and GXT3 declare logical maximum 1 on the two volt fields of
/// report 0x05 (and on the warning limit of 0x04), so generic-pdc drops
/// them; liebert-gxt widens the range and reads the plain volts. The
/// status bits sit directly under PowerSummary: generic-pdc knows no
/// status, the family reads on line and charging. Both logs were taken
/// on mains.
#[test]
fn liebert_gxt_reads_report_0x05_and_the_bare_status_bits() {
    use rupsd_types::Power;
    for (file, volts, nominal, charge) in [(GXT4, 54.0, 48.0, 100.0), (GXT3, 83.0, 72.0, 61.0)] {
        let (_, gen_) = liebert_reads(
            file,
            "liebert-gxt",
            &[
                ("battery.voltage", volts),
                ("battery.voltage.nominal", nominal),
                ("battery.charge", charge),
                ("battery.charge.low", 20.0),
                ("battery.charge.warning", 20.0),
            ],
            &["battery.runtime", "ups.load", "input.voltage"],
            "OL CHRG",
        );
        for k in [
            "battery.voltage",
            "battery.voltage.nominal",
            "battery.charge.warning",
        ] {
            assert!(!gen_.values.contains_key(k), "{file} {k}");
        }
        assert_eq!(gen_.status.power, Power::Unknown, "{file}");
    }
}

/// Each liebert-gxt patch widens one field of its report, both the
/// logical and the copied physical range, and changes nothing else.
#[test]
fn liebert_gxt_patches_land_where_declared() {
    for file in [GXT4, GXT3] {
        liebert_patches_land(file, "liebert-gxt", 3, |b, a| {
            assert_eq!(b.logical_max, 1);
            assert!(b.physical_defaulted);
            let want = if b.bit_size == 16 { 65535 } else { 100 };
            assert_eq!((a.logical_max, a.physical_max), (want, want));
            assert_eq!((a.unit, a.unit_exponent), (0, 0));
        });
    }
}

/// The models are told apart by PID on 10af; 0001 also needs the PSA's
/// strings (an older firmware with another layout shares it), and 0004,
/// whose layout no dump shows, runs generic-pdc like any other PID.
#[test]
fn liebert_matches_by_pid() {
    let d = db();
    let pick = |i: HidIdentity| {
        let s = select(&d, &HidMatcher::new(i), None);
        assert!(s.error.is_none(), "{:?}", s.error);
        s.profile.unwrap().id.clone()
    };
    let base = ident(&fixture_file(GXT4));
    let on = |pid: u16, strings: &[(&str, &str)]| {
        let mut t = base.clone();
        t.pid = pid;
        for (k, v) in strings {
            t.strings.insert((*k).into(), (*v).into());
        }
        pick(t)
    };
    assert_eq!(on(0x0000, &[]), "liebert-gxt");
    assert_eq!(on(0x0008, &[]), "liebert-gxt");
    assert_eq!(on(0x0002, &[]), "liebert-psi5");
    for pid in [0x0003, 0x0004, 0x0009, 0x1001] {
        assert_eq!(on(pid, &[]), "generic-pdc", "{pid:#06x}");
    }
    let mut other_vid = base;
    other_vid.vid = 0x10ae;
    assert_eq!(pick(other_vid), "generic-pdc");
}

/// The daemon touches a 10af device only when some profile claims its
/// VID:PID before the strings are read: 0000, 0001 (strings are checked
/// only later), 0002, 0008 and 1000; never 0004 (no layout seen).
#[test]
fn liebert_known_ups_pids() {
    use rupsd_driver_hid::dump::known_ups;
    let known: Vec<u16> = [
        0x0000, 0x0001, 0x0002, 0x0003, 0x0004, 0x0008, 0x1000, 0x1001,
    ]
    .into_iter()
    .filter(|p| known_ups(0x10af, *p))
    .collect();
    assert_eq!(known, [0x0000, 0x0001, 0x0002, 0x0008, 0x1000]);
}

const PSA: &str = "fixtures/liebert/10af-0001-psa/replay.dump";

/// The PowerSure PSA sends tenths of a volt and of a hertz and whole
/// battery nominal volts under exponents that read them as millionths
/// (and 500 Hz), and a 16-bit runtime under logical maximum 100.
/// liebert-psa patches each by path and report; the load comes from
/// UPS.Output. Status stays generic-pdc's: on line, not charging.
#[test]
fn liebert_psa_reads_true_values() {
    let (now, gen_) = liebert_reads(
        PSA,
        "liebert-psa",
        &[
            ("battery.voltage", 27.2),
            ("battery.voltage.nominal", 24.0),
            ("input.voltage", 256.2),
            ("output.voltage", 226.0),
            ("input.frequency", 50.0),
            ("ups.load", 11.0),
            ("battery.runtime", 800.0),
            ("battery.charge", 100.0),
            ("battery.charge.low", 38.0),
        ],
        &[],
        "OL",
    );
    assert_eq!(now.status, gen_.status);
    for k in ["battery.voltage", "input.voltage", "output.voltage"] {
        let g = number(&gen_, k).unwrap_or_else(|| panic!("{k}: missing"));
        assert!(g < 0.001, "{k}: {g}");
    }
    assert_eq!(number(&gen_, "input.frequency"), Some(500.0));
    for k in ["battery.runtime", "ups.load"] {
        assert!(!gen_.values.contains_key(k), "{k}");
    }
}

/// The PSA's volt exponents move from -1 to 6 (tenths) or 7 (whole
/// volts), the hertz from 0 to -1, and RunTimeToEmpty (Feature and Input
/// of report 0x37) gets logical maximum 65535.
#[test]
fn liebert_psa_patches_land_where_declared() {
    liebert_patches_land(PSA, "liebert-psa", 6, |b, a| {
        let p = b.path();
        let p = p.as_str();
        match p {
            "UPS.PowerSummary.RunTimeToEmpty" => {
                assert_eq!(b.logical_max, 100);
                assert_eq!((a.logical_max, a.physical_max), (65535, 65535));
            }
            "UPS.Input.Frequency" => {
                assert_eq!((b.unit_exponent, a.unit_exponent), (0, -1));
            }
            "UPS.PowerSummary.ConfigVoltage" => {
                assert_eq!((b.unit_exponent, a.unit_exponent), (-1, 7));
            }
            _ => {
                assert!(p.ends_with("Voltage"), "{p}");
                assert_eq!((b.unit_exponent, a.unit_exponent), (-1, 6), "{p}");
            }
        }
    });
}

/// 0001 is shared with an older firmware of another layout: liebert-psa
/// needs both strings, and 0001 without them runs generic-pdc.
#[test]
fn liebert_psa_match_needs_its_strings() {
    let d = db();
    let pick = |i: HidIdentity| {
        let s = select(&d, &HidMatcher::new(i), None);
        assert!(s.error.is_none(), "{:?}", s.error);
        s.profile.unwrap().id.clone()
    };
    let base = ident(&fixture_file(PSA));
    assert_eq!(pick(base.clone()), "liebert-psa");
    for (key, val) in [
        ("product", Some("Liebert PSA")),
        ("manufacturer", Some("Liebert")),
        ("product", None),
        ("manufacturer", None),
    ] {
        let mut i = base.clone();
        match val {
            Some(v) => i.strings.insert(key.into(), v.into()),
            None => i.strings.remove(key),
        };
        assert_eq!(pick(i), "generic-pdc", "{key}");
    }
}

const PSI5: &str = "fixtures/liebert/10af-0002-psi5/replay.dump";
const PSI5_2: &str = "fixtures/liebert/10af-0002-psi5/replay-2.dump";
const EDGE: &str = "fixtures/vertiv/10af-0002-edge-li/replay.dump";

/// Expected values of one dump: variable and value.
type Expect = &'static [(&'static str, f64)];

/// The 0002 layout (PSI5, Edge LI) sends volts and hertz in tenths under
/// unit exponent 1; liebert-psi5 patches them, and the family reads the
/// battery, input, nominal and load paths of this layout. Status stays
/// generic-pdc's (on line, charging). The Edge LI log never read the
/// outlet load.
#[test]
fn liebert_psi5_reads_true_values() {
    let common: &[(&str, f64)] = &[("battery.charge", 100.0), ("battery.charge.warning", 20.0)];
    let cases: &[(&str, Expect, &[&str])] = &[
        (
            PSI5,
            &[
                ("battery.voltage", 27.3),
                ("battery.voltage.nominal", 24.0),
                ("input.voltage", 121.2),
                ("output.voltage", 121.4),
                ("input.frequency", 60.0),
                ("output.frequency", 60.0),
                ("input.voltage.nominal", 120.0),
                ("output.voltage.nominal", 120.0),
                ("output.frequency.nominal", 60.0),
                ("ups.power.nominal", 1100.0),
                ("ups.load", 11.0),
                ("battery.runtime", 4920.0),
            ],
            &[],
        ),
        (
            PSI5_2,
            &[
                ("battery.voltage", 27.3),
                ("input.voltage", 121.3),
                ("output.voltage", 121.1),
                ("input.frequency", 60.0),
                ("output.frequency", 60.0),
                ("ups.load", 11.0),
                ("battery.runtime", 4920.0),
            ],
            &[],
        ),
        (
            EDGE,
            &[
                ("battery.voltage", 52.4),
                ("battery.voltage.nominal", 48.0),
                ("input.voltage", 236.0),
                ("output.voltage", 235.9),
                ("input.frequency", 50.0),
                ("output.frequency", 50.0),
                ("input.voltage.nominal", 240.0),
                ("output.voltage.nominal", 240.0),
                ("output.frequency.nominal", 50.0),
                ("ups.power.nominal", 1500.0),
                ("battery.runtime", 4380.0),
            ],
            &["ups.load"],
        ),
    ];
    for (file, want, absent) in cases {
        let all: Vec<(&str, f64)> = want.iter().chain(common).copied().collect();
        let (now, gen_) = liebert_reads(file, "liebert-psi5", &all, absent, "OL CHRG");
        assert_eq!(now.status, gen_.status, "{file}");
        // generic-pdc reads the output in millionths of a volt and 6000 or
        // 5000 Hz, and none of the family's paths.
        assert!(number(&gen_, "output.voltage").unwrap() < 0.01, "{file}");
        assert!(
            number(&gen_, "output.frequency").unwrap() > 1000.0,
            "{file}"
        );
        for k in ["battery.voltage", "input.voltage", "ups.power.nominal"] {
            assert!(!gen_.values.contains_key(k), "{file} {k}");
        }
    }
}

/// Each liebert-psi5 patch lands on one field where exponent 1 sat: 6 on
/// the volts, -1 on the hertz.
#[test]
fn liebert_psi5_patches_land_where_declared() {
    for file in [PSI5, EDGE] {
        liebert_patches_land(file, "liebert-psi5", 5, |b, a| {
            let p = b.path();
            assert_eq!(b.unit_exponent, 1, "{}", p.as_str());
            let want = if p.as_str().ends_with("Voltage") {
                6
            } else {
                -1
            };
            assert_eq!(a.unit_exponent, want, "{}", p.as_str());
        });
    }
}

const GXT5: &str = "fixtures/vertiv/10af-1000-gxt5/replay.dump";
const GXT5_2: &str = "fixtures/vertiv/10af-1000-gxt5/replay-2.dump";

/// The GXT5 keeps everything under PowerSummary. vertiv-gxt5 reads the
/// battery volts (exponent 5 on whole volts), the runtime in minutes, and
/// stops reporting the mains-following ConfigVoltage as the battery
/// nominal; the family reads the bare status bits generic-pdc misses.
/// Temperature reads 0xffff and stays no value. Two runs of one unit.
#[test]
fn vertiv_gxt5_reads_true_values() {
    use rupsd_types::Power;
    for (file, volts, mains) in [(GXT5, 41.0, 240.0), (GXT5_2, 40.0, 238.0)] {
        let (_, gen_) = liebert_reads(
            file,
            "vertiv-gxt5",
            &[
                ("battery.voltage", volts),
                ("battery.runtime", 2160.0),
                ("ups.load", 9.0),
                ("battery.charge", 100.0),
                ("battery.charge.warning", 20.0),
            ],
            &[
                "battery.voltage.nominal",
                "ups.temperature",
                "battery.runtime.low",
            ],
            "OL CHRG",
        );
        assert_eq!(
            number(&gen_, "battery.voltage.nominal"),
            Some(mains),
            "{file}"
        );
        assert_eq!(number(&gen_, "battery.runtime"), Some(36.0), "{file}");
        assert!(number(&gen_, "battery.voltage").unwrap() < 1.0, "{file}");
        assert_eq!(gen_.status.power, Power::Unknown, "{file}");
    }
}

/// The GXT5 patch moves the battery volts on report 0x09 (both slots)
/// from exponent 5 to 7; the mains-following ConfigVoltage on 0x0b keeps
/// its exponent (nothing maps it).
#[test]
fn vertiv_gxt5_patch_lands_where_declared() {
    liebert_patches_land(GXT5, "vertiv-gxt5", 1, |b, a| {
        assert_eq!(b.path().as_str(), "UPS.PowerSummary.Voltage");
        assert_eq!((b.unit_exponent, a.unit_exponent), (5, 7));
    });
}

const KEOR_SP: &str = "fixtures/legrand/1cb0-0032-keor-sp-800/replay.dump";
const KEOR_SP_PF: &str = "fixtures/legrand/1cb0-0032-keor-sp-800/powerfail.dump";

/// A run: the dump, whether it is on battery, and the values it reads.
type KeorRun = (&'static str, bool, &'static [(&'static str, f64)]);

/// Values a Keor SP run reads through its profile: the mains run
/// (charging at 93 %) and the power-fail run (on battery at 16 % load).
/// generic-pdc reads none of these but the power-fail charge and runtime: the voltages and frequencies fall
/// outside their declared 0..255 range or scale to millionths of a volt,
/// and the battery, transfer, load and nameplate values sit on paths it
/// does not look at.
const KEOR_SP_RUNS: &[KeorRun] = &[
    (
        KEOR_SP,
        false,
        &[
            ("input.voltage", 237.1),
            ("output.voltage", 240.8),
            ("input.frequency", 50.0),
            ("output.frequency", 50.0),
            ("battery.voltage", 13.6),
            ("battery.voltage.nominal", 12.0),
            ("input.voltage.nominal", 230.0),
            ("output.voltage.nominal", 230.0),
            ("output.frequency.nominal", 50.0),
            ("ups.power.nominal", 800.0),
            ("input.transfer.low", 170.0),
            ("input.transfer.high", 280.0),
            ("ups.load", 0.0),
        ],
    ),
    (
        KEOR_SP_PF,
        true,
        &[
            ("input.voltage", 0.0),
            ("output.voltage", 236.7),
            // Read once, at start-up on mains: not an on-battery figure.
            ("input.frequency", 50.0),
            ("output.frequency", 50.1),
            ("battery.voltage", 12.1),
            ("battery.voltage.nominal", 12.0),
            ("input.voltage.nominal", 230.0),
            ("output.voltage.nominal", 230.0),
            ("output.frequency.nominal", 50.0),
            ("ups.power.nominal", 800.0),
            ("input.transfer.low", 170.0),
            ("input.transfer.high", 280.0),
            ("ups.load", 16.0),
            ("battery.charge", 100.0),
            ("battery.runtime", 2586.0),
        ],
    ),
];

/// The Keor SP selects `legrand-keor-sp` and reads true voltages,
/// frequencies and the values generic-pdc misses. The mains run reads on
/// line and charging, the power-fail run on battery and discharging, not
/// low; generic-pdc reads the same status and never knows a flag the
/// profile does not. Output current is dropped (generic-pdc reads 20 A
/// at 67 W); every other generic-pdc value is kept as it was.
#[test]
fn legrand_keor_sp_reads_true_values_on_mains_and_battery() {
    use rupsd_types::{Flag, Power};
    let d = db();
    for &(file, ob, want) in KEOR_SP_RUNS {
        let fx = fixture_file(file);
        let sel = select(&d, &HidMatcher::new(ident(&fx)), None);
        assert!(sel.error.is_none(), "{file}: {:?}", sel.error);
        assert_eq!(sel.how, How::Matched, "{file}");
        assert_eq!(sel.profile.unwrap().id, "legrand-keor-sp", "{file}");
        let now = evaluate(&d, "legrand-keor-sp", &fx, &[]);
        let gen_ = evaluate(&d, "generic-pdc", &fx, &[]);
        for (key, w) in want {
            // Charge and runtime are generic-pdc's own paths.
            let shared = ["battery.charge", "battery.runtime"].contains(key);
            assert_eq!(
                gen_.values.contains_key(*key),
                shared,
                "{file} {key}: generic reads it or not"
            );
            let g = number(&now, key).unwrap_or_else(|| panic!("{file} {key}: missing"));
            assert!((g - w).abs() < 1e-9, "{file} {key}: {g} != {w}");
        }
        assert!(!now.values.contains_key("output.current"), "{file}");
        for (key, g) in gen_.values.iter().filter(|(x, _)| !x.starts_with("raw.")) {
            if &**key == "output.current" {
                continue;
            }
            assert_eq!(
                now.values.get(key).map(|v| &v.v),
                Some(&g.v),
                "{file} {key}"
            );
        }
        let st = &now.status;
        let status = if ob { "OB DISCHRG" } else { "OL CHRG" };
        assert_eq!(
            now.values.get("ups.status").map(|v| &v.v),
            Some(&rupsd_types::Scalar::Text(status.into())),
            "{file}"
        );
        if ob {
            assert_eq!(st.power, Power::OnBattery, "{file}");
            assert!(st.flags.contains(Flag::OnBattery), "{file}");
            assert!(st.flags.contains(Flag::Discharging), "{file}");
            assert!(!st.flags.contains(Flag::OnLine), "{file}");
            assert!(!st.flags.contains(Flag::Charging), "{file}");
        } else {
            assert_eq!(st.power, Power::OnLine, "{file}");
            assert!(st.flags.contains(Flag::OnLine), "{file}");
            assert!(st.flags.contains(Flag::Charging), "{file}");
            assert!(!st.flags.contains(Flag::OnBattery), "{file}");
            assert!(!st.flags.contains(Flag::Discharging), "{file}");
        }
        for f in [Flag::LowBattery, Flag::ShutdownImminent] {
            assert!(!st.flags.contains(f), "{file}: {f:?}");
            assert!(!st.unknown.contains(f), "{file}: {f:?} unknown");
        }
        assert_eq!(st.power, gen_.status.power, "{file}");
        for f in Flag::ALL {
            if !gen_.status.unknown.contains(f) {
                assert!(!st.unknown.contains(f), "{file} {f:?} lost");
                assert_eq!(
                    st.flags.contains(f),
                    gen_.status.flags.contains(f),
                    "{file} {f:?}"
                );
            }
        }
    }
    // What generic-pdc reads on battery: an output current no 800 VA unit
    // carries at 67 W.
    let gen_ = evaluate(&d, "generic-pdc", &fixture_file(KEOR_SP_PF), &[]);
    assert_eq!(number(&gen_, "output.current"), Some(20.0));
    assert_eq!(number(&gen_, "ups.realpower"), Some(67.0));
}

/// The patches land on their path and report only: every patched field
/// is 16 bits wide and ends up declared 0..65535, voltages at exponent 6
/// (0.1 V), frequencies at -1 (0.1 Hz), the transfer point and active
/// power keep exponent 7 (whole volts and watts).
#[test]
fn legrand_keor_sp_patches_land_where_declared() {
    for file in [KEOR_SP, KEOR_SP_PF] {
        liebert_patches_land(file, "legrand-keor-sp", 8, |b, a| {
            let path = b.path().as_str().to_owned();
            assert_eq!(a.bit_size, 16, "{path}");
            assert_eq!((a.logical_min, a.logical_max), (0, 65535), "{path}");
            let want = match path.as_str() {
                "UPS.PowerConverter.Input.Voltage"
                | "UPS.PowerConverter.Output.Voltage"
                | "UPS.PowerSummary.Input.Voltage"
                | "UPS.BatterySystem.Battery.Voltage" => (1, 6),
                "UPS.PowerConverter.Input.Frequency" | "UPS.PowerConverter.Output.Frequency" => {
                    (1, -1)
                }
                "UPS.PowerConverter.Output.HighVoltageTransfer"
                | "UPS.PowerConverter.Output.ActivePower" => (7, 7),
                other => panic!("{other}"),
            };
            assert_eq!((b.unit_exponent, a.unit_exponent), want, "{path}");
        });
    }
}

/// Bounds on the patched fields: 300 V on the input (report 0x18) and
/// 60 V on the battery (report 0x20) read, one step above is no value.
#[test]
fn legrand_keor_sp_bound_edges() {
    let d = db();
    let base = fixture_file(KEOR_SP);
    let read = |input: u16, battery: u16| {
        let mut fx = base.clone();
        fx.feature.get_mut(&0x18).unwrap()[1..3].copy_from_slice(&input.to_le_bytes());
        fx.feature.get_mut(&0x20).unwrap()[1..3].copy_from_slice(&battery.to_le_bytes());
        let s = evaluate(&d, "legrand-keor-sp", &fx, &[]);
        (number(&s, "input.voltage"), number(&s, "battery.voltage"))
    };
    assert_eq!(read(2371, 136), (Some(237.1), Some(13.6)));
    assert_eq!(read(3000, 600), (Some(300.0), Some(60.0)));
    assert_eq!(read(3001, 601), (None, None));
}

/// `legrand-keor-sp` claims 1cb0:0032 only with the 825-byte descriptor:
/// another layout on the PID, the PDU (0038) and the serial-protocol
/// unit (0035) run generic-pdc.
#[test]
fn legrand_keor_sp_match_needs_its_descriptor() {
    let d = db();
    let base = ident(&fixture_file(KEOR_SP));
    let pick = |i: HidIdentity| {
        let s = select(&d, &HidMatcher::new(i), None);
        assert!(s.error.is_none(), "{:?}", s.error);
        (s.profile.unwrap().id.clone(), s.how)
    };
    assert_eq!(pick(base.clone()).0, "legrand-keor-sp");
    let generic = ("generic-pdc".to_owned(), How::Generic);
    let mut i = base.clone();
    i.descriptor_sha256 = Some("00".repeat(32));
    assert_eq!(pick(i), generic);
    let mut i = base.clone();
    i.descriptor_sha256 = None;
    assert_eq!(pick(i), generic);
    for pid in [0x0035, 0x0038] {
        let mut i = base.clone();
        i.pid = pid;
        assert_eq!(pick(i), generic, "{pid:#06x}");
    }
}

const GOLDENMATE: &[&str] = &[
    "fixtures/idowell/075d-0300-goldenmate-1500-1000w/replay.dump",
    "fixtures/idowell/075d-0300-goldenmate-1500-1200w/replay.dump",
];

/// Both GoldenMate units select `goldenmate-bms`. Charge (100 %) and the
/// status (on line, not charging, not discharging, not low) read as on
/// generic-pdc. Runtime (0 s on mains at full charge), battery voltage
/// (2.2 V), its nominal (3.7 V on one unit, 0 on the other) and the delay
/// timers (1 s and 257 s, never counting down) have no value; generic-pdc
/// shows them. The battery-page bits where ShutdownImminent would sit
/// stay unmapped: shutdown imminent is unknown, not false.
#[test]
fn goldenmate_reads_charge_and_status_and_drops_fixed_figures() {
    use rupsd_types::{Flag, Power};
    let d = db();
    let dropped = [
        "battery.runtime",
        "battery.voltage",
        "battery.voltage.nominal",
        "ups.timer.shutdown",
        "ups.timer.start",
    ];
    let mut nominals = Vec::new();
    for file in GOLDENMATE {
        let fx = fixture_file(file);
        let sel = select(&d, &HidMatcher::new(ident(&fx)), None);
        assert!(sel.error.is_none(), "{file}: {:?}", sel.error);
        assert_eq!(sel.how, How::Matched, "{file}");
        assert_eq!(sel.profile.unwrap().id, "goldenmate-bms", "{file}");
        let now = evaluate(&d, "goldenmate-bms", &fx, &[]);
        let gen_ = evaluate(&d, "generic-pdc", &fx, &[]);
        assert_eq!(number(&gen_, "battery.runtime"), Some(0.0), "{file}");
        assert_eq!(number(&gen_, "battery.voltage"), Some(2.2), "{file}");
        assert_eq!(number(&gen_, "ups.timer.shutdown"), Some(1.0), "{file}");
        assert_eq!(number(&gen_, "ups.timer.start"), Some(257.0), "{file}");
        nominals.push(number(&gen_, "battery.voltage.nominal").unwrap());
        for key in dropped {
            assert!(!now.values.contains_key(key), "{file} {key}");
        }
        for (key, g) in gen_.values.iter().filter(|(x, _)| !x.starts_with("raw.")) {
            if dropped.contains(&&**key) {
                continue;
            }
            assert_eq!(
                now.values.get(key).map(|v| &v.v),
                Some(&g.v),
                "{file} {key}"
            );
        }
        assert_eq!(number(&now, "battery.charge"), Some(100.0), "{file}");
        let st = &now.status;
        assert_eq!(st.power, Power::OnLine, "{file}");
        assert!(st.flags.contains(Flag::OnLine), "{file}");
        for f in [
            Flag::OnBattery,
            Flag::Charging,
            Flag::Discharging,
            Flag::LowBattery,
        ] {
            assert!(!st.flags.contains(f), "{file} {f:?}");
            assert!(!st.unknown.contains(f), "{file} {f:?} unknown");
        }
        assert!(st.unknown.contains(Flag::ShutdownImminent), "{file}");
        assert_eq!(st, &gen_.status, "{file}");
    }
    // Two units of one pack size disagree on the nominal.
    assert_eq!(nominals, [3.7, 0.0]);
}

/// The charge bound: 100 % reads, 101 is no value. RemainingCapacity is
/// 8 bit at bit 72 of Feature 0x01.
#[test]
fn goldenmate_charge_bound_edge() {
    let d = db();
    let base = fixture_file(GOLDENMATE[0]);
    let read = |pct: u8| {
        let mut fx = base.clone();
        let r = fx.feature.get_mut(&0x01).unwrap();
        assert_eq!(r[10], 100);
        r[10] = pct;
        number(&evaluate(&d, "goldenmate-bms", &fx, &[]), "battery.charge")
    };
    assert_eq!(read(100), Some(100.0));
    assert_eq!(read(0), Some(0.0));
    assert_eq!(read(101), None);
}

/// `goldenmate-bms` claims 075d:0300 only with both strings and the
/// 270-byte descriptor: the 291-byte layout, a unit without the strings
/// and another product on the vendor id run generic-pdc.
#[test]
fn goldenmate_match_needs_strings_and_descriptor() {
    let d = db();
    let base = ident(&fixture_file(GOLDENMATE[1]));
    let pick = |i: HidIdentity| {
        let s = select(&d, &HidMatcher::new(i), None);
        assert!(s.error.is_none(), "{:?}", s.error);
        (s.profile.unwrap().id.clone(), s.how)
    };
    assert_eq!(pick(base.clone()).0, "goldenmate-bms");
    let generic = ("generic-pdc".to_owned(), How::Generic);
    let mut i = base.clone();
    i.descriptor_sha256 = Some("00".repeat(32));
    assert_eq!(pick(i), generic);
    for key in ["manufacturer", "product"] {
        let mut i = base.clone();
        i.strings.remove(key);
        assert_eq!(pick(i), generic, "{key}");
    }
    let mut i = base;
    i.pid = 0x0201;
    assert_eq!(pick(i), generic);
}
