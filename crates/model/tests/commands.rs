//! Device command mappings in profiles: compiled-in names only,
//! inheritance.
use rupsd_model::profile::{COMMAND_NAMES, CommandMapping, Profile, ProfileError, ReadBack};
use rupsd_model::profile_db::{DriverSpec, Origin, ProfileDb};

fn p(id: &str, extra: &str) -> String {
    format!("schema: 1\nprofile_version: 1\nid: {id}\ndriver: fake\n{extra}\n")
}

fn load(cmds: &str) -> Result<Profile, ProfileError> {
    Profile::from_yaml(&p("c", &format!("commands:\n{cmds}")))
}

#[test]
fn five_names_are_compiled_in() {
    assert_eq!(
        COMMAND_NAMES,
        [
            "beeper.enable",
            "beeper.disable",
            "beeper.mute",
            "test.battery.start.quick",
            "test.battery.stop"
        ]
    );
}

#[test]
fn mapping_parses() {
    let pr = load(
        "  beeper.mute: { write: [UPS.A.B, UPS.C], value: 3 }\n  test.battery.stop: { write: [UPS.T], value: 3 }\n",
    )
    .unwrap();
    assert_eq!(
        pr.command_mappings(),
        vec![
            CommandMapping {
                name: "beeper.mute".into(),
                write: vec!["UPS.A.B".into(), "UPS.C".into()],
                value: 3,
                readback: ReadBack::Written,
            },
            CommandMapping {
                name: "test.battery.stop".into(),
                write: vec!["UPS.T".into()],
                value: 3,
                readback: ReadBack::Accept(vec![4, 6, 1, 2, 3]),
            },
        ]
    );
}

#[test]
fn unknown_name_is_a_profile_error() {
    for name in ["load.off.delay", "beeper.toggle", "shutdown.now", ""] {
        let e = load(&format!("  \"{name}\": {{ write: [UPS.A], value: 1 }}\n"));
        assert!(e.is_err(), "{name}");
    }
}

#[test]
fn bad_shapes_are_profile_errors() {
    for body in [
        "{ write: [], value: 1 }",
        "{ write: UPS.A, value: 1 }",
        "{ write: [UPS.A] }",
        "{ write: [UPS.A], value: \"x\" }",
        "{ write: [UPS.A], value: 1, extra: 1 }",
        "5",
    ] {
        let e = load(&format!("  beeper.mute: {body}\n"));
        assert!(e.is_err(), "{body}");
    }
}

#[test]
fn capability_is_a_removed_key() {
    for c in ["tested", "untested"] {
        let e = load(&format!(
            "  beeper.mute: {{ write: [UPS.A], value: 3, capability: {c} }}\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(
            e.contains("commands.beeper.mute.capability: removed"),
            "{e}"
        );
    }
}

#[test]
fn readback_defaults_by_name_and_can_be_overridden() {
    let pr = load(
        "  beeper.mute: { write: [A], value: 3 }\n  test.battery.start.quick: { write: [T], value: 1 }\n  test.battery.stop: { write: [T], value: 3 }\n  beeper.enable: { write: [A], value: 2, readback: none }\n  beeper.disable: { write: [A], value: 1, readback: [1, 7] }\n",
    )
    .unwrap();
    let by: std::collections::BTreeMap<_, _> = pr
        .command_mappings()
        .into_iter()
        .map(|c| (c.name, c.readback))
        .collect();
    assert_eq!(by["beeper.mute"], ReadBack::Written);
    assert_eq!(
        by["test.battery.start.quick"],
        ReadBack::Accept(vec![5, 1, 2, 3])
    );
    assert_eq!(
        by["test.battery.stop"],
        ReadBack::Accept(vec![4, 6, 1, 2, 3])
    );
    assert_eq!(by["beeper.enable"], ReadBack::Off);
    assert_eq!(by["beeper.disable"], ReadBack::Accept(vec![1, 7]));
    assert!(load("  beeper.mute: { write: [A], value: 3, readback: maybe }\n").is_err());
}

#[test]
fn a_profiles_d_mapping_counts_like_a_built_in_one() {
    let body = "commands:\n  beeper.mute: { write: [A], value: 3 }\n";
    let g = p("generic-fake", "");
    let m = p("m", body);
    for origin in [Origin::Embedded, Origin::ProfilesD] {
        let v = [
            (Origin::Embedded, "g", g.as_str()),
            (origin, "m", m.as_str()),
        ];
        let d = ProfileDb::new(&[DriverSpec::new("fake", "generic-fake", &[])], &v);
        assert!(d.errors().is_empty(), "{:?}", d.errors());
        assert_eq!(d.effective_commands("m").unwrap()[0].name, "beeper.mute");
        assert!(d.warnings().is_empty(), "{:?}", d.warnings());
    }
}

#[test]
fn effective_commands_children_override_parents() {
    let srcs = [
        (
            "g",
            p(
                "generic-fake",
                "commands:\n  beeper.mute: { write: [G], value: 3 }\n  beeper.enable: { write: [G], value: 2 }\n",
            ),
        ),
        (
            "m",
            p("m", "commands:\n  beeper.mute: { write: [M], value: 9 }\n"),
        ),
    ];
    let v: Vec<(Origin, &str, &str)> = srcs
        .iter()
        .map(|(a, b)| (Origin::Embedded, *a, b.as_str()))
        .collect();
    let d = ProfileDb::new(&[DriverSpec::new("fake", "generic-fake", &[])], &v);
    assert!(d.errors().is_empty(), "{:?}", d.errors());
    let eff = d.effective_commands("m").unwrap();
    let by: Vec<_> = eff
        .iter()
        .map(|c| (c.name.as_str(), c.write[0].as_str(), c.value))
        .collect();
    assert_eq!(by, vec![("beeper.enable", "G", 2), ("beeper.mute", "M", 9)]);
}

#[test]
fn a_child_drops_an_inherited_command() {
    let srcs = [
        (
            "g",
            p(
                "generic-fake",
                "commands:\n  beeper.mute: { write: [G], value: 3 }\n  beeper.enable: { write: [G], value: 2 }\n",
            ),
        ),
        ("m", p("m", "commands:\n  beeper.mute:\n    remove: true\n")),
        (
            "n",
            p(
                "n",
                "extends: m\ncommands:\n  beeper.mute: { write: [N], value: 3 }\n",
            ),
        ),
    ];
    let v: Vec<(Origin, &str, &str)> = srcs
        .iter()
        .map(|(a, b)| (Origin::Embedded, *a, b.as_str()))
        .collect();
    let d = ProfileDb::new(&[DriverSpec::new("fake", "generic-fake", &[])], &v);
    assert!(d.errors().is_empty(), "{:?}", d.errors());
    let names = |id: &str| -> Vec<String> {
        d.effective_commands(id)
            .unwrap()
            .into_iter()
            .map(|c| c.name)
            .collect()
    };
    assert_eq!(names("m"), vec!["beeper.enable"]);
    // A grandchild may map it again.
    assert_eq!(names("n"), vec!["beeper.enable", "beeper.mute"]);
    let dropped = load("  beeper.mute:\n    remove: true\n").unwrap();
    assert!(dropped.command_mappings().is_empty());
    assert_eq!(dropped.removed_commands(), vec!["beeper.mute"]);
    assert!(load("  beeper.mute:\n    remove: true\n    value: 3\n").is_err());
    assert!(load("  beeper.mute:\n    remove: false\n").is_err());
}
