//! Packaging files: the udev and modprobe files are rendered from
//! the embedded profiles; the rest are hand-written and checked as text.
//! `RUPSD_BLESS=1 cargo test -p rupsd-driver-hid --test packaging` rewrites
//! the generated files.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use rupsd_driver_hid::profiles::{EMBEDDED, driver_spec};
use rupsd_model::profile::{Autosuspend, KernelDriver};
use rupsd_model::profile_db::{Origin, ProfileDb};
use serde_json::Value;

const ROOT: &str = env!("CARGO_MANIFEST_DIR");

fn path(rel: &str) -> String {
    format!("{ROOT}/../../packaging/{rel}")
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(path(rel)).unwrap_or_else(|e| panic!("packaging/{rel}: {e}"))
}

fn num16(v: &Value) -> u16 {
    u16::try_from(v.as_u64().unwrap()).unwrap()
}

#[derive(Default)]
struct Dev {
    ids: Vec<String>,
    ignore: bool,
    no_autosuspend: bool,
}

/// `(vid, pid)` to the non-abstract profiles that match it and the host
/// setup they ask for (inherited through `extends`).
fn devices(extra: &[(&str, &str)]) -> BTreeMap<(u16, u16), Dev> {
    let srcs: Vec<(Origin, &str, &str)> = EMBEDDED
        .iter()
        .chain(extra.iter())
        .map(|(n, t)| (Origin::Embedded, *n, *t))
        .collect();
    let db = ProfileDb::new(&[driver_spec()], &srcs);
    let mut out: BTreeMap<(u16, u16), Dev> = BTreeMap::new();
    for p in db.profiles().filter(|p| !p.is_abstract) {
        let Some(m) = p.own_match() else { continue };
        let usb = &m["usb"];
        let Some(vid) = usb.get("vid").map(num16) else {
            continue;
        };
        let pids: Vec<u16> = match &usb["pid"] {
            Value::Array(a) => a.iter().map(num16).collect(),
            Value::Null => vec![],
            v => vec![num16(v)],
        };
        let host = db.effective_host(&p.id).unwrap();
        for pid in pids {
            let d = out.entry((vid, pid)).or_default();
            d.ids.push(p.id.clone());
            d.ignore |= host.kernel_driver == Some(KernelDriver::Ignore);
            d.no_autosuspend |= host.autosuspend == Some(Autosuspend::Off);
        }
    }
    for d in out.values_mut() {
        d.ids.sort();
    }
    out
}

fn render_udev() -> String {
    let mut s = String::new();
    s.push_str(
        "# Generated from the embedded profiles by crates/driver-hid/tests/packaging.rs.\n\
         # Regenerate with RUPSD_BLESS=1; do not edit by hand. Install as\n\
         # /etc/udev/rules.d/70-rupsd.rules.\n\
         #\n\
         # USB: node owned by group rupsd, mode 0660; autosuspend off only where a\n\
         # profile says so (hid.host.autosuspend).\n",
    );
    for ((vid, pid), d) in devices(&[]) {
        let _ = writeln!(s, "# {}", d.ids.join(", "));
        let tail = if d.no_autosuspend {
            ", TEST==\"power/control\", ATTR{power/control}=\"on\""
        } else {
            ""
        };
        let _ = writeln!(
            s,
            "SUBSYSTEM==\"usb\", ENV{{DEVTYPE}}==\"usb_device\", ATTR{{idVendor}}==\"{vid:04x}\", ATTR{{idProduct}}==\"{pid:04x}\", GROUP=\"rupsd\", MODE=\"0660\"{tail}"
        );
    }
    s.push_str(
        "#\n\
         # RTC: let group rupsd write the wake alarm (actions.poweroff.wake_after).\n\
         ACTION==\"add|change\", SUBSYSTEM==\"rtc\", KERNEL==\"rtc0\", RUN+=\"/bin/chgrp rupsd /sys%p/wakealarm\", RUN+=\"/bin/chmod 0664 /sys%p/wakealarm\"\n",
    );
    s
}

/// One comma-joined `quirks=` list: a later `options usbhid` line would
/// override an earlier one.
fn render_modprobe(extra: &[(&str, &str)]) -> String {
    let mut s = String::new();
    s.push_str(
        "# Generated from the embedded profiles by crates/driver-hid/tests/packaging.rs.\n\
         # Regenerate with RUPSD_BLESS=1; do not edit by hand. Install as\n\
         # /etc/modprobe.d/rupsd.conf.\n\
         #\n\
         # Keeps the kernel HID driver off devices whose profile says\n\
         # hid.host.kernel_driver: ignore (0x4 = HID_QUIRK_IGNORE). Reload usbhid\n\
         # or reboot after installing. With usbhid built into the kernel this\n\
         # file has no effect: put usbhid.quirks=0x06da:0xffff:0x4 (the same\n\
         # entries, comma-separated) on the kernel command line instead.\n",
    );
    let mut quirks = Vec::new();
    for ((vid, pid), d) in devices(extra) {
        if d.ignore {
            let _ = writeln!(s, "# {}", d.ids.join(", "));
            quirks.push(format!("0x{vid:04x}:0x{pid:04x}:0x00000004"));
        }
    }
    if quirks.is_empty() {
        s.push_str("# (no profile asks for it)\n");
    } else {
        let _ = writeln!(s, "options usbhid quirks={}", quirks.join(","));
    }
    s
}

fn check_generated(rel: &str, want: &str) {
    if std::env::var_os("RUPSD_BLESS").is_some() {
        std::fs::write(path(rel), want).unwrap();
    }
    assert_eq!(
        read(rel),
        want,
        "packaging/{rel} is stale; run with RUPSD_BLESS=1"
    );
}

#[test]
fn udev_rules_are_generated_from_profiles() {
    let want = render_udev();
    assert!(want.contains("ATTR{idVendor}==\"06da\""), "{want}");
    // Autosuspend off only for the profile that asks (06da:ffff), not APC.
    let apc = want.lines().find(|l| l.contains("\"051d\"")).unwrap();
    assert!(!apc.contains("power/control"), "{apc}");
    let pw = want.lines().find(|l| l.contains("\"06da\"")).unwrap();
    assert!(pw.contains("power/control"), "{pw}");
    check_generated("udev/70-rupsd.rules", &want);
}

const EXTRA: &[(&str, &str)] = &[
    (
        "t-a.yaml",
        "schema: 1\nprofile_version: 1\nid: t-a\ndriver: hid\nmatch:\n  hid:\n    usb: { vid: 0x1234, pid: [0x0001] }\nhid:\n  host:\n    kernel_driver: { value: ignore }\n",
    ),
    (
        "t-b.yaml",
        "schema: 1\nprofile_version: 1\nid: t-b\ndriver: hid\nmatch:\n  hid:\n    usb: { vid: 0x1234, pid: [0x0002] }\nhid:\n  host:\n    kernel_driver: { value: ignore }\n",
    ),
];

#[test]
fn modprobe_snippet_is_generated_from_profiles() {
    let want = render_modprobe(&[]);
    assert!(want.contains("options usbhid quirks=0x06da:0xffff:0x00000004\n"));
    assert!(!want.contains("051d"));
    assert!(want.contains("usbhid.quirks=0x06da:0xffff:0x4"));
    check_generated("modprobe/rupsd.conf", &want);
}

#[test]
fn modprobe_joins_several_devices_on_one_options_line() {
    let m = render_modprobe(EXTRA);
    let opts: Vec<&str> = m.lines().filter(|l| l.starts_with("options ")).collect();
    assert_eq!(
        opts,
        [
            "options usbhid quirks=0x06da:0xffff:0x00000004,0x1234:0x0001:0x00000004,0x1234:0x0002:0x00000004"
        ]
    );
}

#[test]
fn polkit_rule_grants_exactly_three_actions_to_rupsd() {
    let r = read("polkit/50-rupsd.rules");
    let code: String = r
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .flat_map(|l| l.chars().filter(|c| !c.is_whitespace()))
        .collect();
    let want = "polkit.addRule(function(action,subject){\
        if(subject.user==\"rupsd\"&&(\
        action.id==\"org.freedesktop.login1.power-off\"||\
        action.id==\"org.freedesktop.login1.power-off-multiple-sessions\"||\
        action.id==\"org.freedesktop.login1.power-off-ignore-inhibit\")){\
        returnpolkit.Result.YES;}});";
    assert_eq!(code, want);
}

fn hardened_lines() -> Vec<String> {
    [
        "NoNewPrivileges=yes",
        "ProtectSystem=strict",
        "ProtectHome=yes",
        "PrivateTmp=yes",
        "CapabilityBoundingSet=",
        "DevicePolicy=closed",
        "DeviceAllow=char-usb_device rw",
        "RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK",
        "StateDirectory=rupsd",
        "RuntimeDirectory=rupsd",
    ]
    .map(String::from)
    .to_vec()
}

/// Keys of one section, in file order, comments dropped.
fn section(unit: &str, name: &str) -> Vec<(String, String)> {
    let mut cur = "";
    let mut out = Vec::new();
    for l in unit.lines().map(str::trim) {
        if l.is_empty() || l.starts_with('#') || l.starts_with(';') {
            continue;
        }
        if let Some(n) = l.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
            cur = n;
        } else if cur == name {
            let (k, v) = l.split_once('=').unwrap();
            out.push((k.to_string(), v.to_string()));
        }
    }
    out
}

/// Every key once, exactly the wanted set and values: a later duplicate
/// would override an earlier line, and an extra key could weaken a line.
fn assert_section(unit: &str, name: &str, want: &[(String, String)]) {
    let got = section(unit, name);
    let mut seen = BTreeSet::new();
    for (k, _) in &got {
        assert!(seen.insert(k.clone()), "[{name}] repeats {k}");
    }
    let got: BTreeMap<_, _> = got.into_iter().collect();
    let want: BTreeMap<_, _> = want.iter().cloned().collect();
    assert_eq!(got, want, "[{name}]");
}

fn kv(l: &str) -> (String, String) {
    let (k, v) = l.split_once('=').unwrap();
    (k.to_string(), v.to_string())
}

#[test]
fn unit_has_every_hardening_line_and_the_service_contract() {
    let u = read("systemd/rupsd.service");
    let mut service: Vec<(String, String)> = hardened_lines().iter().map(|l| kv(l)).collect();
    for l in [
        "Type=notify",
        "WatchdogSec=30",
        "Restart=always",
        "RestartSec=1",
        "User=rupsd",
        "Group=rupsd",
        "ExecStart=/usr/bin/rupsd daemon",
        "StateDirectoryMode=0750",
        "RuntimeDirectoryMode=0750",
    ] {
        service.push(kv(l));
    }
    assert_section(&u, "Service", &service);
    let unit: Vec<(String, String)> = [
        "Description=rupsd UPS monitoring daemon",
        "Documentation=https://github.com/jkaberg/rupsd",
        "After=network-online.target",
        "Wants=network-online.target",
        "StartLimitIntervalSec=0",
    ]
    .iter()
    .map(|l| kv(l))
    .collect();
    assert_section(&u, "Unit", &unit);
}

#[test]
fn sysusers_leaves_the_ids_to_the_host() {
    let s = read("systemd/sysusers.d/rupsd.conf");
    let lines: Vec<&str> = s
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .collect();
    // A fixed ID could collide with an account already on the host.
    assert_eq!(lines, [r#"u rupsd - "rupsd daemon" /var/lib/rupsd"#]);
}

#[test]
fn tmpfiles_creates_the_state_dir_for_the_container() {
    let s = read("systemd/tmpfiles.d/rupsd.conf");
    let lines: Vec<&str> = s
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .collect();
    assert_eq!(lines, ["d /var/lib/rupsd 0750 rupsd rupsd -"]);
}

#[test]
fn dockerfile_is_scratch_with_exec_healthcheck_and_matching_user() {
    let d = read("docker/Dockerfile");
    let ins: Vec<&str> = d
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    assert!(ins.contains(&"FROM scratch"), "{ins:?}");
    assert_eq!(ins.iter().filter(|l| l.starts_with("FROM ")).count(), 1);
    assert!(ins.iter().any(|l| l.starts_with("ARG TARGETARCH")));
    assert!(d.contains("dist/${TARGETARCH}/rupsd"));
    assert!(d.contains("dist/ca-certificates.crt"));
    assert!(d.contains("ENTRYPOINT [\"/rupsd\", \"daemon\"]"));
    let hc = ins.iter().find(|l| l.starts_with("HEALTHCHECK")).unwrap();
    assert!(hc.ends_with("CMD [\"/rupsd\", \"status\"]"), "{hc}");
    // The default user owns the empty state dir, so a named volume works
    // with it; compose overrides both.
    let user = ins.iter().find_map(|l| l.strip_prefix("USER ")).unwrap();
    let (uid, gid) = user.split_once(':').unwrap();
    assert!(uid.parse::<u32>().unwrap() > 0 && gid.parse::<u32>().unwrap() > 0);
    assert!(ins.iter().any(|l| l.starts_with("LABEL ")));
    assert!(
        ins.contains(&format!("COPY --chown={uid}:{gid} dist/state/ /var/lib/rupsd/").as_str()),
        "{ins:?}"
    );
}

fn strs(v: &Value) -> Vec<&str> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap())
        .collect()
}

#[test]
fn compose_has_every_runtime_mount() {
    let c: Value = rupsd_model::yaml::from_yaml_str(&read("docker/compose.yaml")).unwrap();
    let svc = &c["services"]["rupsd"];
    assert_eq!(svc["restart"], "always");
    // The host's rupsd user, whatever IDs sysusers gave it; no default.
    assert_eq!(
        svc["user"],
        "${RUPSD_UID:?see .env above}:${RUPSD_GID:?see .env above}"
    );
    assert_eq!(strs(&svc["device_cgroup_rules"]), ["c 189:* rwm"]);
    assert_eq!(
        strs(&svc["volumes"]),
        [
            "/dev/bus/usb:/dev/bus/usb",
            "/etc/rupsd:/etc/rupsd:ro",
            "/var/lib/rupsd:/var/lib/rupsd",
            "/run/udev:/run/udev:ro",
        ],
        "the D-Bus socket stays commented out"
    );
    let tmpfs = strs(&svc["tmpfs"]);
    assert_eq!(tmpfs.len(), 1);
    assert_eq!(
        tmpfs[0],
        "/run/rupsd:uid=${RUPSD_UID},gid=${RUPSD_GID},mode=0750"
    );
    assert!(c.get("volumes").is_none(), "no named volumes");
    // The node name is configuration in /etc/rupsd, never a compose setting.
    for k in ["environment", "command", "hostname"] {
        assert!(svc.get(k).is_none(), "{k}");
    }
}

fn check_image(listing: &str) -> bool {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let mut child = Command::new("sh")
        .arg(format!("{ROOT}/../../scripts/ci/check-image.sh"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(listing.as_bytes())
        .unwrap();
    child.wait().unwrap().success()
}

const GOOD: &str = "\
drwxr-xr-x 0/0 0 2026-01-01 00:00 etc/
drwxr-xr-x 0/0 0 2026-01-01 00:00 etc/ssl/
drwxr-xr-x 0/0 0 2026-01-01 00:00 etc/ssl/certs/
-rw-r--r-- 0/0 100 2026-01-01 00:00 etc/ssl/certs/ca-certificates.crt
drwxr-xr-x 0/0 0 2026-01-01 00:00 var/
drwxr-xr-x 0/0 0 2026-01-01 00:00 var/lib/
drwxr-xr-x 970/970 0 2026-01-01 00:00 var/lib/rupsd/
-rwxr-xr-x 0/0 5000 2026-01-01 00:00 rupsd
";

#[test]
fn image_check_script_accepts_exactly_the_expected_tree() {
    assert!(check_image(GOOD));
    let bad = [
        GOOD.replace("970/970", "0/0"),
        GOOD.replace("970/970", "970/0"),
        GOOD.replace("drwxr-xr-x 970/970 0 2026-01-01 00:00 var/lib/rupsd/\n", ""),
        format!("{GOOD}-rw-r--r-- 0/0 1 2026-01-01 00:00 extra\n"),
        format!("{GOOD}drwxr-xr-x 0/0 0 2026-01-01 00:00 tmp/\n"),
        format!("{GOOD}-rw-r--r-- 970/970 1 2026-01-01 00:00 var/lib/rupsd/state.json\n"),
        GOOD.replace("-rwxr-xr-x 0/0 5000 2026-01-01 00:00 rupsd\n", ""),
        GOOD.replace(
            "-rw-r--r-- 0/0 100 2026-01-01 00:00 etc/ssl/certs/ca-certificates.crt\n",
            "",
        ),
        String::new(),
    ];
    for (i, b) in bad.iter().enumerate() {
        assert!(!check_image(b), "case {i} was accepted:\n{b}");
    }
}

#[test]
fn ci_builds_and_inspects_the_image() {
    let ci = std::fs::read_to_string(format!("{ROOT}/../../.github/workflows/ci.yaml")).unwrap();
    let lines: Vec<&str> = ci.lines().map(str::trim).collect();
    for want in [
        "docker buildx build --platform linux/amd64,linux/arm64 \\",
        "tar --numeric-owner -tvf image-$arch.tar > files-$arch.txt",
        "sh scripts/ci/check-image.sh < files-$arch.txt",
        "mkdir -p dist/state",
        "out=$(systemd-analyze verify packaging/systemd/rupsd.service 2>&1) || status=$?",
    ] {
        assert!(lines.contains(&want), "ci lacks line: {want}");
    }
    assert!(!ci.contains("|| true"), "a step swallows its failure");
    assert!(!ci.contains("grep -v -e 'rupsd'"));
}

#[test]
fn release_inspects_the_image_before_pushing() {
    let rel =
        std::fs::read_to_string(format!("{ROOT}/../../.github/workflows/release.yaml")).unwrap();
    let check = rel
        .find("sh scripts/ci/check-image.sh < files-$arch.txt")
        .expect("release does not check the image");
    let push = rel.find("--push").expect("release does not push the image");
    assert!(check < push, "the image is pushed before it is checked");
    assert!(!rel.contains("|| true"), "a step swallows its failure");
}
