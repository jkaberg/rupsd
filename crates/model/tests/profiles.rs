//! Profile schema, database, chains and matching dispatch, with a fake driver.
use rupsd_model::profile::{Autosuspend, KernelDriver, Profile};
use rupsd_model::profile_db::{
    DriverSpec, How, Origin, ProfileDb, ProfileMatcher, SelectionError, pre_match_contributions,
    select,
};
use serde_json::{Value, json};

fn p(id: &str, extra: &str) -> String {
    format!("schema: 1\nprofile_version: 1\nid: {id}\ndriver: fake\n{extra}\n")
}

fn specs() -> Vec<DriverSpec> {
    vec![DriverSpec::new(
        "fake",
        "generic-fake",
        &["fake.pace", "fake.other", "fake.sub.*"],
    )]
}

fn db(srcs: &[(&str, String)]) -> ProfileDb {
    let v: Vec<_> = srcs
        .iter()
        .map(|(a, b)| (Origin::Embedded, *a, b.clone()))
        .collect();
    dbo(&v)
}

fn dbo(srcs: &[(Origin, &str, String)]) -> ProfileDb {
    let pairs: Vec<(Origin, &str, &str)> =
        srcs.iter().map(|(o, a, b)| (*o, *a, b.as_str())).collect();
    ProfileDb::new(&specs(), &pairs)
}

fn ver(id: &str, v: u32) -> String {
    format!("schema: 1\nprofile_version: {v}\nid: {id}\ndriver: fake\n")
}

struct FakeMatcher {
    device: Value,
}

impl ProfileMatcher for FakeMatcher {
    fn driver(&self) -> &str {
        "fake"
    }
    fn specificity(&self, b: &Value) -> Result<Option<Vec<u32>>, String> {
        let Some(map) = b.as_object() else {
            return Err("not a map".into());
        };
        let mut n = 0;
        for (k, v) in map {
            if self.device.get(k) != Some(v) {
                return Ok(None);
            }
            n += 1;
        }
        Ok(Some(vec![n]))
    }
    fn pre_match_applies(&self, b: &Value) -> bool {
        b.get("model") == self.device.get("model")
    }
}

fn dev(model: &str, rev: u32) -> FakeMatcher {
    FakeMatcher {
        device: json!({"model": model, "rev": rev}),
    }
}

#[test]
fn schema_2_rejected() {
    let d = db(&[(
        "a",
        "schema: 2\nprofile_version: 1\nid: a\ndriver: fake\n".into(),
    )]);
    assert!(d.profile("a").is_none());
    assert_eq!(d.errors().len(), 1);
    assert_eq!(d.errors()[0].source, "a");
    assert!(d.errors()[0].message.contains("unsupported schema 2"));
}

#[test]
fn unknown_top_level_key_rejected() {
    let d = db(&[("a", p("a", "bogus: 1"))]);
    assert!(d.profile("a").is_none());
    assert_eq!(d.errors().len(), 1);
}

#[test]
fn driver_data_opaque_and_x_keys_ignored() {
    let d = db(&[("a", p("a", "fake: { patches: [1, 2] }\nx-note: hello"))]);
    let pr: &Profile = d.profile("a").unwrap();
    assert_eq!(pr.driver_data, Some(json!({"patches": [1, 2]})));
    assert!(d.errors().is_empty());
}

/// A driver's data check runs at load: a failing block makes the profile
/// a load error, a passing one (or none) loads.
#[test]
fn the_driver_data_check_runs_at_load() {
    fn no_bad(v: &Value) -> Result<(), String> {
        match v.get("bad") {
            Some(_) => Err("bad: refused".into()),
            None => Ok(()),
        }
    }
    let sp: Vec<DriverSpec> = specs()
        .into_iter()
        .map(|s| s.with_data_check(no_bad))
        .collect();
    let srcs = [
        (Origin::Embedded, "a", p("a", "fake: { ok: 1 }")),
        (Origin::Embedded, "b", p("b", "fake: { bad: 1 }")),
        (Origin::Embedded, "c", p("c", "")),
    ];
    let pairs: Vec<(Origin, &str, &str)> =
        srcs.iter().map(|(o, a, b)| (*o, *a, b.as_str())).collect();
    let d = ProfileDb::new(&sp, &pairs);
    assert!(d.profile("a").is_some() && d.profile("c").is_some());
    assert!(d.profile("b").is_none());
    assert_eq!(d.errors().len(), 1);
    assert_eq!(d.errors()[0].message, "profile b: fake.bad: refused");
}

#[test]
fn removed_keys_are_load_errors_naming_the_removal() {
    for (extra, at) in [
        ("profile_status: verified", "profile_status"),
        ("evidence: [fixtures/x/]", "evidence"),
        (
            "pre_match:\n  fake.delay: { value: 1s, reason: r }",
            "pre_match.fake.delay.reason",
        ),
        (
            "pre_match:\n  fake.delay: { value: 1s, evidence: [e] }",
            "pre_match.fake.delay.evidence",
        ),
        (
            "fake:\n  host:\n    autosuspend: { value: \"off\", reason: r }",
            "host.autosuspend.reason",
        ),
        (
            "fake:\n  host:\n    kernel_driver: { value: ignore, evidence: [e] }",
            "host.kernel_driver.evidence",
        ),
        (
            "settings:\n  fake.depth: { value: 5, reason: r }",
            "settings.fake.depth.reason",
        ),
        (
            "settings:\n  fake:\n    depth: { value: 5, evidence: [e] }",
            "settings.fake.depth.evidence",
        ),
        (
            "status:\n  lb_debounce: { value: 3s, reason: r }",
            "status.lb_debounce.reason",
        ),
        (
            "variables:\n  ups.load: { value: 5, reason: r }",
            "variables.ups.load.reason",
        ),
    ] {
        let e = Profile::from_yaml(&p("a", extra)).unwrap_err().to_string();
        assert!(e.contains(&format!("{at}: removed")), "{extra}: {e}");
    }
}

#[test]
fn a_profiles_d_profile_with_a_settings_reason_is_skipped_at_load() {
    use Origin::{Embedded as E, ProfilesD as D};
    let bad = p(
        "m",
        "match: { fake: { x: 1 } }\nsettings:\n  fake.depth: { value: 5, reason: r }",
    );
    let d = dbo(&[(E, "g", p("generic-fake", "")), (D, "m.yaml", bad)]);
    assert!(d.profile("m").is_none());
    assert_eq!(d.errors().len(), 1, "{:?}", d.errors());
    let e = format!("{:?}", d.errors()[0]);
    assert!(e.contains("settings.fake.depth.reason: removed"), "{e}");
}

#[test]
fn chain_root_first_with_implicit_generic() {
    let d = db(&[
        ("g", p("generic-fake", "")),
        ("f", p("fam", "abstract: true\nextends: generic-fake")),
        ("m", p("model", "extends: fam")),
        ("n", p("lonely", "")),
    ]);
    let ids: Vec<_> = d
        .chain("model")
        .unwrap()
        .iter()
        .map(|x| x.id.clone())
        .collect();
    assert_eq!(ids, ["generic-fake", "fam", "model"]);
    let ids: Vec<_> = d
        .chain("lonely")
        .unwrap()
        .iter()
        .map(|x| x.id.clone())
        .collect();
    assert_eq!(ids, ["generic-fake", "lonely"]);
}

#[test]
fn cycle_is_error_for_that_profile_only() {
    let d = db(&[
        ("g", p("generic-fake", "")),
        ("a", p("a", "extends: b")),
        ("b", p("b", "extends: a")),
        ("ok", p("ok", "")),
    ]);
    assert!(d.chain("a").is_err());
    assert!(d.chain("ok").is_ok());
    assert!(d.profile("a").is_none() && d.profile("b").is_none());
    let srcs: Vec<_> = d.errors().iter().map(|e| e.source.as_str()).collect();
    assert_eq!(srcs, ["a", "b"]);
}

#[test]
fn missing_parent_is_error() {
    let d = db(&[
        ("g", p("generic-fake", "")),
        ("a", p("a", "extends: nope")),
        ("c", p("c", "extends: a")),
    ]);
    assert!(d.chain("generic-fake").is_ok());
    assert!(d.profile("a").is_none() && d.profile("c").is_none());
    let srcs: Vec<_> = d.errors().iter().map(|e| e.source.as_str()).collect();
    assert_eq!(srcs, ["a", "c"]);
}

#[test]
fn mixed_driver_chain_is_error() {
    let other = "schema: 1\nprofile_version: 1\nid: o\ndriver: other\n".to_string();
    let mut sp = specs();
    sp.push(DriverSpec::new("other", "generic-other", &[]));
    let a = p("a", "extends: o");
    let srcs = [
        (Origin::Embedded, "g", p("generic-fake", "")),
        (Origin::Embedded, "o", other),
        (Origin::Embedded, "a", a),
    ];
    let pairs: Vec<_> = srcs.iter().map(|(o, a, b)| (*o, *a, b.as_str())).collect();
    let d = ProfileDb::new(&sp, &pairs);
    assert!(d.profile("a").is_none());
    assert!(d.profile("o").is_some());
    assert_eq!(d.errors().len(), 1);
    assert_eq!(d.errors()[0].source, "a");
}

#[test]
fn unregistered_driver_is_error() {
    let d = db(&[(
        "v",
        "schema: 1\nprofile_version: 1\nid: v\ndriver: variables\n".into(),
    )]);
    assert!(d.profile("v").is_none());
    assert_eq!(d.errors().len(), 1);
}

#[test]
fn undeclared_keys_are_errors() {
    let d = db(&[
        ("g", p("generic-fake", "")),
        (
            "ok",
            p(
                "ok",
                "pre_match:\n  fake.pace: { value: 1 }\nsettings:\n  poll.interval: 2s\n  fake.sub.x: 1",
            ),
        ),
        ("pm", p("pm", "pre_match:\n  fake.bogus: { value: 1 }")),
        (
            "pm2",
            p("pm2", "pre_match:\n  hid.claim_deadline: { value: 1 }"),
        ),
        ("st", p("st", "settings:\n  fake.bogus: 1")),
        ("child", p("child", "extends: st")),
    ]);
    assert!(d.profile("ok").is_some());
    for id in ["pm", "pm2", "st", "child"] {
        assert!(d.profile(id).is_none(), "{id}");
    }
    assert_eq!(d.errors().len(), 4);
}

#[test]
fn same_id_across_origins() {
    use Origin::{Embedded as E, ProfilesD as D};
    for order in [false, true] {
        // profiles.d newer: wins; equal or older: embedded stays.
        for (dv, want) in [(2, 2), (1, 1), (0, 1)] {
            let mut v = vec![(E, "emb", ver("a", 1)), (D, "d", ver("a", dv))];
            if order {
                v.reverse();
            }
            let d = dbo(&v);
            assert_eq!(d.profile("a").unwrap().profile_version, want);
            assert_eq!(d.warnings().len(), 1);
        }
    }
}

#[test]
fn same_id_equal_version_across_origins_keeps_embedded() {
    use Origin::{Embedded as E, ProfilesD as D};
    for order in [false, true] {
        let mut v = vec![
            (E, "emb", ver("a", 1) + "x-n: e\n"),
            (D, "d", ver("a", 1) + "identity: { model_name: from-d }\n"),
        ];
        if order {
            v.reverse();
        }
        let d = dbo(&v);
        assert!(d.profile("a").unwrap().identity.model_name.is_none());
    }
}

#[test]
fn same_id_same_origin() {
    use Origin::ProfilesD as D;
    for order in [false, true] {
        let mut v = vec![(D, "lo", ver("a", 1)), (D, "hi", ver("a", 3))];
        if order {
            v.reverse();
        }
        let d = dbo(&v);
        assert_eq!(d.profile("a").unwrap().profile_version, 3);
        assert_eq!(d.warnings().len(), 1);
    }
    // equal: first wins, with a warning
    let v = vec![
        (D, "first", ver("a", 2) + "identity: { model_name: one }\n"),
        (D, "second", ver("a", 2) + "identity: { model_name: two }\n"),
    ];
    let d = dbo(&v);
    assert_eq!(
        d.profile("a").unwrap().identity.model_name.as_deref(),
        Some("one")
    );
    assert_eq!(d.warnings().len(), 1);
}

fn sel_db() -> ProfileDb {
    db(&[
        ("g", p("generic-fake", "")),
        (
            "fam",
            p("fam", "abstract: true\nmatch: { fake: { model: x } }"),
        ),
        ("m1", p("m1", "extends: fam\nmatch: { fake: { model: x } }")),
        (
            "m2",
            p("m2", "extends: fam\nmatch: { fake: { model: x, rev: 3 } }"),
        ),
        ("t1", p("t1", "match: { fake: { model: y } }")),
        ("t2", p("t2", "match: { fake: { model: y } }")),
        ("t3", p("t3", "match: { fake: { model: y } }")),
        ("lo", p("lo", "match: { fake: { model: y, zzz: 1 } }")),
        ("ab", p("ab", "abstract: true")),
        ("cy1", p("cy1", "extends: cy2")),
        ("cy2", p("cy2", "extends: cy1")),
    ])
}

#[test]
fn most_specific_wins_and_abstract_never() {
    let d = sel_db();
    let s = select(&d, &dev("x", 3), None);
    assert_eq!(s.profile.unwrap().id, "m2");
    assert_eq!(s.how, How::Matched);
    let s = select(&d, &dev("x", 1), None);
    assert_eq!(s.profile.unwrap().id, "m1");
}

#[test]
fn tie_runs_generic() {
    let d = sel_db();
    let s = select(&d, &dev("y", 1), None);
    assert_eq!(s.profile.unwrap().id, "generic-fake");
    assert_eq!(s.how, How::Generic);
    assert_eq!(
        s.error,
        Some(SelectionError::Tie {
            a: "t1".into(),
            b: "t2".into()
        })
    );
}

#[test]
fn no_match_generic_and_pinning() {
    let d = sel_db();
    let s = select(&d, &dev("z", 1), None);
    assert_eq!(
        (s.profile.unwrap().id.as_str(), s.how),
        ("generic-fake", How::Generic)
    );
    assert!(s.error.is_none());
    let s = select(&d, &dev("z", 1), Some("m2"));
    assert_eq!((s.profile.unwrap().id.as_str(), s.how), ("m2", How::Pinned));
    let s = select(&d, &dev("x", 3), Some("nope"));
    assert_eq!(s.profile.unwrap().id, "generic-fake");
    assert_eq!(s.how, How::Generic);
    assert!(matches!(s.error, Some(SelectionError::PinnedUnknown(_))));
}

#[test]
fn pin_abstract_and_broken_fall_back_with_error() {
    let d = sel_db();
    let s = select(&d, &dev("x", 3), Some("fam"));
    assert_eq!(
        (s.profile.unwrap().id.as_str(), s.how),
        ("generic-fake", How::Generic)
    );
    assert!(matches!(s.error, Some(SelectionError::PinnedAbstract(_))));
    let s = select(&d, &dev("x", 3), Some("cy1"));
    assert_eq!(
        (s.profile.unwrap().id.as_str(), s.how),
        ("generic-fake", How::Generic)
    );
    assert!(matches!(s.error, Some(SelectionError::PinnedBroken(_))));
}

#[test]
fn broken_chain_excluded_from_matching() {
    let d = db(&[
        ("g", p("generic-fake", "")),
        (
            "bad",
            p(
                "bad",
                "extends: gone\nmatch: { fake: { model: x, rev: 1 } }",
            ),
        ),
        ("good", p("good", "match: { fake: { model: x } }")),
    ]);
    let s = select(&d, &dev("x", 1), None);
    assert_eq!(s.profile.unwrap().id, "good");
    assert_eq!(s.how, How::Matched);
}

#[test]
fn bad_match_block_next_to_valid_match() {
    let d = db(&[
        ("g", p("generic-fake", "")),
        ("bad", p("bad", "match: { fake: 5 }")),
        ("good", p("good", "match: { fake: { model: x } }")),
    ]);
    let s = select(&d, &dev("x", 1), None);
    assert_eq!(s.profile.unwrap().id, "good");
    assert_eq!(s.how, How::Matched);
    assert!(matches!(s.error, Some(SelectionError::BadMatch { ref id, .. }) if id == "bad"));
}

#[test]
fn unregistered_matcher_driver_is_generic_free() {
    struct M;
    impl ProfileMatcher for M {
        fn driver(&self) -> &str {
            "nope"
        }
        fn specificity(&self, _: &Value) -> Result<Option<Vec<u32>>, String> {
            Ok(None)
        }
        fn pre_match_applies(&self, _: &Value) -> bool {
            true
        }
    }
    let d = sel_db();
    let s = select(&d, &M, None);
    assert!(s.profile.is_none());
    assert!(s.error.is_some());
}

#[test]
fn pre_match_inherited_through_models() {
    let d = db(&[
        (
            "g",
            p(
                "generic-fake",
                "match: { fake: { model: x } }\npre_match:\n  fake.sub.z: { value: 9 }",
            ),
        ),
        (
            "fam",
            p(
                "fam",
                "abstract: true\nmatch: { fake: { model: x } }\npre_match:\n  fake.pace: { value: 50 }",
            ),
        ),
        ("m1", p("m1", "extends: fam\nmatch: { fake: { model: x } }")),
        (
            "m2",
            p(
                "m2",
                "extends: fam\nmatch: { fake: { model: q } }\npre_match:\n  fake.pace: { value: 80 }",
            ),
        ),
        (
            "o",
            p(
                "o",
                "match: { fake: { model: x } }\npre_match:\n  fake.other: { value: 1 }",
            ),
        ),
    ]);
    let mut got = pre_match_contributions(&d, &dev("x", 1));
    got.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    assert_eq!(
        got,
        vec![
            ("m1".to_string(), "fake.pace".to_string(), json!(50)),
            ("m1".to_string(), "fake.sub.z".to_string(), json!(9)),
            ("o".to_string(), "fake.other".to_string(), json!(1)),
            ("o".to_string(), "fake.sub.z".to_string(), json!(9)),
        ]
    );
}

#[test]
fn status_holds_status_semantics_only() {
    let text =
        "schema: 1\nprofile_version: 1\nid: both\ndriver: fake\nstatus:\n  lb_debounce: 3s\n";
    let p = rupsd_model::profile::Profile::from_yaml(text).unwrap();
    assert!(p.status_flags.contains_key("lb_debounce"));
    // A trust level under `status:` is a type error, not a silent no-op.
    let old = "schema: 1\nprofile_version: 1\nid: old\ndriver: fake\nstatus: verified\n";
    assert!(rupsd_model::profile::Profile::from_yaml(old).is_err());
}

const HOST_OK: &str =
    "fake:\n  host:\n    kernel_driver: { value: ignore }\n    autosuspend: { value: \"off\" }";

#[test]
fn host_block_parses_and_is_inherited() {
    let d = db(&[
        ("g", p("generic-fake", "")),
        (
            "fam",
            format!("{}abstract: true\n{HOST_OK}\n", p("fam", "")),
        ),
        ("kid", p("kid", "extends: fam\nmatch: { fake: { x: 1 } }")),
    ]);
    assert!(d.errors().is_empty(), "{:?}", d.errors());
    let own = &d.profile("fam").unwrap().host;
    assert_eq!(
        own.kernel_driver.as_ref().unwrap().value,
        KernelDriver::Ignore
    );
    assert_eq!(own.autosuspend.as_ref().unwrap().value, Autosuspend::Off);
    let eff = d.effective_host("kid").unwrap();
    assert_eq!(eff.kernel_driver, Some(KernelDriver::Ignore));
    assert_eq!(eff.autosuspend, Some(Autosuspend::Off));
    assert_eq!(d.effective_host("fam").unwrap(), eff);
}

#[test]
fn host_block_without_keys_is_empty() {
    let d = db(&[("a", p("a", "")), ("g", p("generic-fake", ""))]);
    let eff = d.effective_host("a").unwrap();
    assert_eq!((eff.kernel_driver, eff.autosuspend), (None, None));
}

#[test]
fn host_block_rejects_bad_input() {
    for bad in [
        "fake:\n  host:\n    kernel_driver: { value: bind }",
        "fake:\n  host:\n    autosuspend: { value: \"on\" }",
        "fake:\n  host:\n    autosuspend: { value: \"off\", evidence: [e] }",
        "fake:\n  host:\n    autosuspend: { value: \"off\", reason: r }",
        "fake:\n  host:\n    autosuspend: {}",
        "fake:\n  host:\n    reset: { value: \"off\" }",
        "fake:\n  host: 3",
    ] {
        let d = db(&[("a", p("a", bad))]);
        assert!(d.profile("a").is_none(), "{bad}");
        assert_eq!(d.errors().len(), 1, "{bad}");
    }
}

#[test]
fn out_of_list_enum_literals_are_load_errors() {
    let cases = [
        (
            "transform output",
            "variables:\n  ups.test.result:\n    from: [x]\n    transform: [{ enum: { 1: passed, 2: Done and error } }]",
            "Done and error",
        ),
        (
            "default",
            "variables:\n  ups.beeper.status:\n    from: [x]\n    transform: [{ enum: { 1: enabled, default: unknown } }]",
            "unknown",
        ),
        ("value", "variables:\n  ups.type:\n    value: ups", "ups"),
        (
            "fallback",
            "variables:\n  battery.type:\n    from: [x]\n    fallback: plutonium",
            "plutonium",
        ),
        (
            "per-source transform",
            "variables:\n  ups.test.result:\n    from:\n      - { path: x, transform: [{ enum: { 1: nope } }] }",
            "nope",
        ),
        (
            "appended transform",
            "variables:\n  ups.test.result:\n    transform+: [{ enum: { 1: nope } }]",
            "nope",
        ),
    ];
    for (what, body, token) in cases {
        let d = db(&[("g", p("generic-fake", "")), ("bad", p("bad", body))]);
        assert!(d.profile("bad").is_none(), "{what}: loaded");
        let msg = &d.errors()[0].message;
        assert!(msg.contains("bad") && msg.contains(token), "{what}: {msg}");
    }
    let d = db(&[
        ("g", p("generic-fake", "")),
        (
            "good",
            p(
                "good",
                "variables:\n  ups.test.result:\n    from: [x]\n    transform: [{ enum: { 1: passed, 6: not_run } }]\n  ups.status:\n    value: anything",
            ),
        ),
    ]);
    assert!(d.profile("good").is_some(), "{:?}", d.errors());
    // Spellings are normalised to the token and stored as such.
    let d = db(&[
        ("g", p("generic-fake", "")),
        (
            "norm",
            p(
                "norm",
                "variables:\n  battery.type:\n    from: [x]\n    fallback: PbAc",
            ),
        ),
    ]);
    assert_eq!(
        d.profile("norm").unwrap().variables["battery.type"]["fallback"],
        "lead_acid"
    );
}
