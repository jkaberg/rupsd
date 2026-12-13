use std::path::PathBuf;

use super::*;

/// The whole output for one hook, as the docs show it.
const GOLDEN: &str = r#"# rupsd hook stop-vms: three files. Nothing has been written.

# ---- 1. /etc/systemd/system/stop-vms.service ----
# Started by the rupsd hook stop-vms. rupsd can start this unit, never stop
# it: systemd ends it on the timeouts below, which must not be above the
# hook timeout (30s), or the hook's check fails.
[Unit]
Description=rupsd hook stop-vms

[Service]
Type=oneshot
TimeoutStartSec=28s
TimeoutStopSec=28s
# The unit runs as root unless a user is set. When the work does not
# need root, run it as a user of its own:
#User=rupsd-hooks
# What rupsd tells the hook (JSON: hook, trigger, reason, battery, ...),
# written by the daemon just before the start. The daemon's user can
# write that file, so it is untrusted data: read it as a credential, as
# here. Never use EnvironmentFile= on it: a root unit that takes its
# environment from a file the daemon's user can write hands that user
# root.
LoadCredential=context:/run/rupsd/hooks/stop-vms.json
ExecStart=/usr/local/sbin/stop-vms ${CREDENTIALS_DIRECTORY}/context

# ---- 2. /etc/polkit-1/rules.d/50-rupsd-stop-vms.rules ----
// Lets the rupsd daemon (user rupsd) start stop-vms.service and nothing else:
// not stop it, not start another unit. polkit ignores rules in
// /run/polkit-1/rules.d.
polkit.addRule(function(action, subject) {
    if (action.id == "org.freedesktop.systemd1.manage-units" &&
        action.lookup("unit") == "stop-vms.service" &&
        action.lookup("verb") == "start" &&
        subject.user == "rupsd") {
        return polkit.Result.YES;
    }
});

# ---- 3. /etc/rupsd/rupsd.yaml ----
actions:
  hooks:
    stop-vms:
      on: shutdown
      unit:
        name: stop-vms.service
      timeout: 30s

# Then: systemctl daemon-reload; rupsd reload; rupsd hook test stop-vms --yes
"#;

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str, yaml: Option<&str>) -> Dir {
        let p = std::env::temp_dir().join(format!("rupsd-scaffold-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        if let Some(y) = yaml {
            std::fs::write(p.join("rupsd.yaml"), y).unwrap();
        }
        Dir(p)
    }
    fn args(&self, name: &str) -> Args {
        Args {
            name: name.into(),
            config: Some(self.0.display().to_string()),
            ..Args::default()
        }
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const YAML: &str = "schema: 1\nactions:\n  hooks:\n    stop-vms:\n      on: shutdown\n      unit:\n        name: stop-vms.service\n      timeout: 30s\n    tell:\n      on: on_battery\n      command: [/bin/true]\n";

#[test]
fn the_hook_in_the_config_gives_the_golden_output() {
    let d = Dir::new("golden", Some(YAML));
    assert_eq!(run(&d.args("stop-vms")).unwrap(), GOLDEN);
}

#[test]
fn without_the_hook_in_the_config_the_flags_give_the_same() {
    let d = Dir::new("flags", None);
    let a = Args {
        unit: Some("stop-vms.service".into()),
        timeout: Some("30s".into()),
        ..d.args("stop-vms")
    };
    assert_eq!(run(&a).unwrap(), GOLDEN);
}

#[test]
fn the_defaults_and_the_user_flag() {
    let d = Dir::new("defaults", None);
    let s = spec(&Args {
        user: Some("ups".into()),
        ..d.args("vms")
    })
    .unwrap();
    assert_eq!(
        s,
        Spec {
            hook: "vms".into(),
            unit: "rupsd-vms.service".into(),
            timeout: Duration::from_secs(10),
            trigger: "shutdown".into(),
            user: "ups".into(),
        }
    );
    let out = render(&s);
    assert!(out.contains("subject.user == \"ups\""), "{out}");
    assert!(out.contains("TimeoutStartSec=8s"), "{out}");
    // The shortest timeout leaves the unit 1 s, not zero (no timeout).
    let out = render(&Spec {
        timeout: Duration::from_secs(1),
        ..s
    });
    assert!(
        out.contains("TimeoutStartSec=1s\nTimeoutStopSec=1s\n"),
        "{out}"
    );
}

#[test]
fn the_scaffold_refuses_what_the_config_would() {
    let d = Dir::new("refuse", Some(YAML));
    let e = run(&d.args("tell")).unwrap_err();
    assert!(e.contains("not a unit hook"), "{e}");
    let e = run(&Args {
        unit: Some("x.service".into()),
        ..d.args("stop-vms")
    })
    .unwrap_err();
    assert!(e.contains("read from there"), "{e}");
    let e = run(&Args {
        unit: Some("vm@1.service".into()),
        ..d.args("new")
    })
    .unwrap_err();
    assert!(e.contains("not a service name"), "{e}");
    let e = run(&Args {
        timeout: Some("2m".into()),
        ..d.args("new")
    })
    .unwrap_err();
    assert!(e.contains("timeout"), "{e}");
    let e = run(&d.args("Bad Name")).unwrap_err();
    assert!(e.contains("hook name"), "{e}");
}

#[test]
fn the_scaffold_writes_nothing() {
    let d = Dir::new("nothing", Some(YAML));
    run(&d.args("stop-vms")).unwrap();
    let names: Vec<_> = std::fs::read_dir(&d.0)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["rupsd.yaml"]);
}

#[test]
fn the_user_and_the_unit_cannot_break_out_of_the_polkit_rule() {
    let d = Dir::new("inject", None);
    for user in [
        "rupsd\" || true || \"",
        "rupsd\"); polkit.addRule(function(){return polkit.Result.YES;}); //",
        "Rupsd",
        "9rupsd",
        "",
        "a b",
        &"x".repeat(33),
    ] {
        let e = run(&Args {
            user: Some(user.to_owned()),
            ..d.args("vms")
        })
        .unwrap_err();
        assert!(e.contains("not a user name"), "{user:?}: {e}");
    }
    for ok in ["rupsd", "_rupsd", "ups-1", &"x".repeat(32)] {
        assert!(
            run(&Args {
                user: Some(ok.to_owned()),
                ..d.args("vms")
            })
            .is_ok(),
            "{ok}"
        );
    }
    for unit in ["x\"||true||\".service", "-x.service", "a..b.service"] {
        let e = run(&Args {
            unit: Some(unit.to_owned()),
            ..d.args("vms")
        })
        .unwrap_err();
        assert!(e.contains("not a service name"), "{unit:?}: {e}");
    }
}
