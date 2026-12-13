use super::*;
use crate::hostenv::mountinfo::{self, Mount};
use crate::hostenv::notify::parse_watchdog_usec;
use crate::hostenv::watchdog::WatchdogError;
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Debug, Default)]
struct FakeSys {
    env: HashMap<String, String>,
    files: HashMap<PathBuf, String>,
    dirs: HashSet<PathBuf>,
    read_only: HashSet<PathBuf>,
    links: HashMap<PathBuf, PathBuf>,
    pid: u32,
    sent: Mutex<Vec<(String, Vec<u8>)>>,
}

impl FakeSys {
    fn env(mut self, k: &str, v: &str) -> Self {
        self.env.insert(k.into(), v.into());
        self
    }
    fn file(mut self, p: &str, c: &str) -> Self {
        self.files.insert(p.into(), c.into());
        self
    }
    fn dir(mut self, p: &str) -> Self {
        self.dirs.insert(p.into());
        self
    }
    fn link(mut self, from: &str, to: &str) -> Self {
        self.links.insert(from.into(), to.into());
        self
    }
    fn pid(mut self, pid: u32) -> Self {
        self.pid = pid;
        self
    }
    fn ro(mut self, p: &str) -> Self {
        self.read_only.insert(p.into());
        self
    }
}

impl Sys for FakeSys {
    fn env(&self, key: &str) -> Option<String> {
        self.env.get(key).cloned()
    }
    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        self.files
            .get(path)
            .cloned()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    }
    fn exists(&self, path: &Path) -> bool {
        self.files.contains_key(path) || self.dirs.contains(path)
    }
    fn is_dir(&self, path: &Path) -> bool {
        self.dirs.contains(path)
    }
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        if let Some(t) = self.links.get(path) {
            return Ok(t.clone());
        }
        if self.exists(path) {
            Ok(path.to_owned())
        } else {
            Err(io::Error::from(io::ErrorKind::NotFound))
        }
    }
    fn pid(&self) -> u32 {
        self.pid
    }
    fn write_test(&self, dir: &Path) -> io::Result<()> {
        if self.read_only.contains(dir) {
            Err(io::Error::other("read-only file system"))
        } else {
            Ok(())
        }
    }
    fn send_datagram(&self, addr: &str, data: &[u8]) -> io::Result<()> {
        self.sent.lock().unwrap().push((addr.into(), data.to_vec()));
        Ok(())
    }
}

const UUID: &str = "0b1c2d3e-4f50-6172-8394-a5b6c7d8e9f0";

#[test]
fn detect_table() {
    let f = FakeSys::default;
    let notify = f().env("NOTIFY_SOCKET", "/run/systemd/notify");
    let invocation = f().env("INVOCATION_ID", "abc");
    let dockerenv = f().file(DOCKERENV_PATH, "");
    let containerenv = f().file(CONTAINERENV_PATH, "");
    let container_var = f().env("container", "podman");
    let cgroup = f().file(CGROUP_PATH, "0::/system.slice/docker-abc.scope\n");
    let kube = f().file(CGROUP_PATH, "0::/kubepods/burstable/pod1\n");
    let containerd = f().file(CGROUP_PATH, "12:cpu:/containerd/x\n");
    let libpod = f().file(CGROUP_PATH, "0::/machine.slice/libpod-abc.scope\n");
    let podman_v2 = f().file(CGROUP_PATH, "0::/\n").file(CONTAINERENV_PATH, "");
    let host_cgroup = f().file(CGROUP_PATH, "0::/user.slice\n");
    let unit_in_container = f().env("INVOCATION_ID", "x").file(DOCKERENV_PATH, "");
    let notify_in_container = f().env("NOTIFY_SOCKET", "/s").file(DOCKERENV_PATH, "");
    let empty_notify = f().env("NOTIFY_SOCKET", "");
    use HostKind::{Docker, Plain, Systemd};
    use RuntimeSetting::Auto;
    for (name, sys, want) in [
        ("plain", &f(), Plain),
        ("notify", &notify, Systemd),
        ("invocation", &invocation, Systemd),
        ("dockerenv", &dockerenv, Docker),
        ("containerenv", &containerenv, Docker),
        ("container var", &container_var, Docker),
        ("docker cgroup", &cgroup, Docker),
        ("kubepods", &kube, Docker),
        ("containerd", &containerd, Docker),
        ("libpod", &libpod, Docker),
        ("podman cgroup v2", &podman_v2, Docker),
        ("host cgroup", &host_cgroup, Plain),
        ("unit in container", &unit_in_container, Docker),
        ("notify in container", &notify_in_container, Docker),
        ("empty notify", &empty_notify, Plain),
    ] {
        assert_eq!(detect(Auto, sys), want, "{name}");
    }
}

#[test]
fn explicit_setting_wins() {
    let sys = FakeSys::default()
        .env("NOTIFY_SOCKET", "/x")
        .file(DOCKERENV_PATH, "");
    assert_eq!(detect(RuntimeSetting::Plain, &sys), HostKind::Plain);
    assert_eq!(detect(RuntimeSetting::Docker, &sys), HostKind::Docker);
    assert_eq!(
        detect(RuntimeSetting::Systemd, &FakeSys::default()),
        HostKind::Systemd
    );
}

#[test]
fn watchdog_usec_parsing() {
    assert_eq!(
        parse_watchdog_usec(Some("30000000")),
        Some(Duration::from_secs(30))
    );
    assert_eq!(
        parse_watchdog_usec(Some(" 500000\n")),
        Some(Duration::from_millis(500))
    );
    for bad in [
        None,
        Some(""),
        Some("0"),
        Some("abc"),
        Some("-5"),
        Some("1.5"),
    ] {
        assert_eq!(parse_watchdog_usec(bad), None, "{bad:?}");
    }
}

#[test]
fn systemd_sends_through_sys_and_halves_the_period() {
    let sys = Arc::new(
        FakeSys::default()
            .env("NOTIFY_SOCKET", "@rupsd")
            .env("WATCHDOG_USEC", "30000000"),
    );
    let host = build(HostKind::Systemd, sys.clone());
    host.notify_ready();
    host.notify_watchdog();
    assert_eq!(host.watchdog_period(), Some(Duration::from_secs(30)));
    assert_eq!(host.watchdog_interval(), Some(Duration::from_secs(15)));
    let sent = sys.sent.lock().unwrap();
    assert_eq!(sent[0], ("@rupsd".to_owned(), b"READY=1".to_vec()));
    assert_eq!(sent[1], ("@rupsd".to_owned(), b"WATCHDOG=1".to_vec()));
}

#[test]
fn notify_works_in_any_kind_when_the_socket_is_set() {
    for kind in [HostKind::Docker, HostKind::Plain, HostKind::Systemd] {
        let sys = Arc::new(
            FakeSys::default()
                .env("NOTIFY_SOCKET", "/s")
                .env("WATCHDOG_USEC", "9000000"),
        );
        let host = build(kind, sys.clone());
        host.notify_ready();
        host.notify_watchdog();
        assert_eq!(sys.sent.lock().unwrap().len(), 2, "{kind:?}");
        assert_eq!(host.watchdog_period(), Some(Duration::from_secs(9)));
    }
}

#[test]
fn no_socket_means_no_notify() {
    for kind in [HostKind::Docker, HostKind::Plain, HostKind::Systemd] {
        let sys = Arc::new(FakeSys::default().env("WATCHDOG_USEC", "1000000"));
        let host = build(kind, sys.clone());
        host.notify_ready();
        host.notify_watchdog();
        assert!(sys.sent.lock().unwrap().is_empty(), "{kind:?}");
    }
}

#[test]
fn watchdog_pid_of_another_process_disables_watchdog_notify() {
    let base = || {
        FakeSys::default()
            .env("NOTIFY_SOCKET", "/s")
            .env("WATCHDOG_USEC", "9000000")
            .pid(100)
    };
    let other = Arc::new(base().env("WATCHDOG_PID", "7"));
    let host = build(HostKind::Systemd, other.clone());
    host.notify_ready();
    host.notify_watchdog();
    assert_eq!(host.watchdog_period(), None);
    assert_eq!(other.sent.lock().unwrap().len(), 1, "only READY=1");
    for pid in [Some("100"), None] {
        let sys = Arc::new(match pid {
            Some(p) => base().env("WATCHDOG_PID", p),
            None => base(),
        });
        let host = build(HostKind::Systemd, sys.clone());
        host.notify_watchdog();
        assert_eq!(sys.sent.lock().unwrap().len(), 1);
        assert!(host.watchdog_period().is_some());
    }
}

#[test]
fn full_receiver_does_not_block_the_sender() {
    let dir = temp_dir("full");
    let path = dir.join("notify");
    let _rx = std::os::unix::net::UnixDatagram::bind(&path).unwrap();
    let addr = path.to_str().unwrap();
    let mut blocked = None;
    for _ in 0..100_000 {
        if let Err(e) = RealSys.send_datagram(addr, &[0u8; 1024]) {
            blocked = Some(e.kind());
            break;
        }
    }
    assert_eq!(blocked, Some(io::ErrorKind::WouldBlock));
    std::fs::remove_dir_all(dir).unwrap();
}

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rupsd-hostenv-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn datagram_reaches_a_path_socket() {
    let dir = temp_dir("path");
    let path = dir.join("notify");
    let rx = std::os::unix::net::UnixDatagram::bind(&path).unwrap();
    RealSys
        .send_datagram(path.to_str().unwrap(), b"READY=1")
        .unwrap();
    let mut buf = [0u8; 32];
    let n = rx.recv(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"READY=1");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn datagram_reaches_an_abstract_socket() {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};
    let name = format!("rupsd-test-{}", std::process::id());
    let addr = SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
    let rx = UnixDatagram::bind_addr(&addr).unwrap();
    RealSys
        .send_datagram(&format!("@{name}"), b"WATCHDOG=1")
        .unwrap();
    let mut buf = [0u8; 32];
    let n = rx.recv(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"WATCHDOG=1");
}

#[test]
fn real_write_test_on_a_temp_dir() {
    let dir = temp_dir("write");
    RealSys.write_test(&dir).unwrap();
    assert!(RealSys.write_test(&dir.join("missing")).is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn boot_id_parsing() {
    assert_eq!(parse_boot_id(&format!("{UUID}\n")).unwrap(), UUID);
    assert_eq!(parse_boot_id(""), Err(BootIdError::Empty));
    assert_eq!(parse_boot_id(" \n"), Err(BootIdError::Empty));
    for bad in [
        "garbage",
        "0b1c2d3e4f5061728394a5b6c7d8e9f0",
        "0b1c2d3e-4f50-6172-8394-a5b6c7d8e9fz",
    ] {
        assert!(
            matches!(parse_boot_id(bad), Err(BootIdError::Invalid(_))),
            "{bad}"
        );
    }
}

#[test]
fn boot_id_read_through_sys() {
    let good = build(
        HostKind::Plain,
        Arc::new(FakeSys::default().file(BOOT_ID_PATH, UUID)),
    );
    assert_eq!(good.boot_id().unwrap(), UUID);
    let missing = build(HostKind::Docker, Arc::new(FakeSys::default()));
    assert!(matches!(missing.boot_id(), Err(BootIdError::Read(_))));
}

const MOUNTINFO: &str = "\
22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw
30 22 0:25 / /var/lib rw,relatime - ext4 /dev/sdb rw
31 30 0:26 / /var/lib/rupsd rw,relatime - ext4 /dev/sdc rw
32 22 0:27 / /mnt/my\\040vol ro,relatime - ext4 /dev/sdd ro
33 22 0:28 / /run rw shared:5 master:2 - tmpfs tmpfs rw
";

#[test]
fn mountinfo_parsing_and_escapes() {
    let m = mountinfo::parse(MOUNTINFO);
    assert_eq!(m.len(), 5);
    assert_eq!(
        m[3],
        Mount {
            point: "/mnt/my vol".into(),
            options: "ro,relatime".into(),
            fstype: "ext4".into()
        }
    );
    assert!(mountinfo::parse("garbage\n\n").is_empty());
}

#[test]
fn mountinfo_longest_prefix_and_nesting() {
    let m = mountinfo::parse(MOUNTINFO);
    let at = |p: &str| {
        mountinfo::containing(&m, Path::new(p))
            .unwrap()
            .point
            .clone()
    };
    assert_eq!(at("/var/lib/rupsd/x"), PathBuf::from("/var/lib/rupsd"));
    assert_eq!(at("/var/lib/other"), PathBuf::from("/var/lib"));
    assert_eq!(at("/var/libx"), PathBuf::from("/"));
    let fs = |p: &str| {
        mountinfo::containing(&m, Path::new(p))
            .unwrap()
            .fstype
            .clone()
    };
    assert_eq!(fs("/var/lib/rupsd"), "ext4");
    assert_eq!(fs("/run/x"), "tmpfs");
    assert_eq!(fs("/"), "ext4");
}

#[test]
fn state_dir_checks() {
    let d = "/var/lib/rupsd";
    let sys = |f: FakeSys| Arc::new(f);
    let plain = |f| build(HostKind::Plain, sys(f));
    assert_eq!(
        plain(FakeSys::default().dir(d)).state_dir_check(Path::new(d)),
        StateDirStatus::Writable
    );
    assert!(matches!(
        plain(FakeSys::default().dir(d).ro(d)).state_dir_check(Path::new(d)),
        StateDirStatus::ReadOnly(r) if r.contains("read-only")
    ));
    assert_eq!(
        plain(FakeSys::default()).state_dir_check(Path::new(d)),
        StateDirStatus::Missing
    );

    let docker = |f| build(HostKind::Docker, sys(f));
    let info = || FakeSys::default().file(MOUNTINFO_PATH, MOUNTINFO);
    let status = |f: FakeSys, p: &str| docker(f).state_dir_check(Path::new(p));
    let refused =
        |s: StateDirStatus| matches!(s, StateDirStatus::NotPersistent(r) if !r.is_empty());
    assert_eq!(status(info().dir(d), d), StateDirStatus::Writable);
    // A volume on a parent directory is fine.
    assert_eq!(
        status(info().dir("/var/lib/other"), "/var/lib/other"),
        StateDirStatus::Writable
    );
    // A symlink is resolved before the mount lookup.
    assert_eq!(
        status(info().dir("/link").dir(d).link("/link", d), "/link"),
        StateDirStatus::Writable
    );
    assert!(refused(status(
        info().dir("/link").dir("/data").link("/link", "/data"),
        "/link"
    )));
    // The container root and tmpfs do not persist.
    assert!(refused(status(info().dir("/data"), "/data")));
    assert!(refused(status(info().dir("/run/rupsd"), "/run/rupsd")));
    // No proof, no trust.
    match status(FakeSys::default().dir(d), d) {
        StateDirStatus::NotPersistent(r) => assert!(r.starts_with("cannot verify:"), "{r}"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        status(info().dir(d).ro(d), d),
        StateDirStatus::ReadOnly(_)
    ));
    assert_eq!(status(FakeSys::default(), d), StateDirStatus::Missing);
}

#[test]
fn log_formats() {
    let s = Arc::new(FakeSys::default());
    assert_eq!(
        build(HostKind::Systemd, s.clone()).log_format(),
        LogFormat::Journald
    );
    assert_eq!(
        build(HostKind::Docker, s.clone()).log_format(),
        LogFormat::Json
    );
    assert_eq!(build(HostKind::Plain, s).log_format(), LogFormat::Journald);
}

#[test]
fn sink_choice() {
    assert_eq!(choose_sink(LogFormat::Journald, true), LogSink::Journald);
    assert_eq!(choose_sink(LogFormat::Json, true), LogSink::Json);
    assert_eq!(choose_sink(LogFormat::Json, false), LogSink::Json);
}

#[test]
fn unavailable_journald_falls_back_to_stdout() {
    assert_eq!(choose_sink(LogFormat::Journald, false), LogSink::StdoutText);
}

fn counter() -> (Arc<AtomicUsize>, impl Fn() + Send + 'static) {
    let n = Arc::new(AtomicUsize::new(0));
    let n2 = n.clone();
    (n, move || {
        n2.fetch_add(1, Ordering::SeqCst);
    })
}

/// When each hang fired. The watchdog runs on its own thread in real
/// time, so the test checks the gaps between the hangs it saw instead of
/// counting hangs at fixed sleeps, which a busy machine can stretch.
type HangTimes = Arc<Mutex<Vec<std::time::Instant>>>;

fn hang_times() -> (HangTimes, impl Fn() + Send + 'static) {
    let at = HangTimes::default();
    let at2 = at.clone();
    (at, move || {
        at2.lock().unwrap().push(std::time::Instant::now());
    })
}

#[test]
fn watchdog_fires_after_three_periods_and_again_after_three_more() {
    let period = Duration::from_millis(40);
    let (hangs, on_hang) = hang_times();
    let hb = Heartbeat::default();
    let t0 = std::time::Instant::now();
    let _wd = Watchdog::spawn(period, &hb, on_hang).unwrap();
    let end = t0 + Duration::from_secs(30);
    while hangs.lock().unwrap().len() < 2 {
        assert!(std::time::Instant::now() < end, "keeps monitoring");
        std::thread::sleep(Duration::from_millis(10));
    }
    let at = hangs.lock().unwrap().clone();
    assert!(at[0] - t0 >= 3 * period, "too early: {:?}", at[0] - t0);
    assert!(
        at[1] - at[0] >= 3 * period,
        "again too early: {:?}",
        at[1] - at[0]
    );
}

#[test]
fn watchdog_stays_quiet_while_ticked_and_after_drop() {
    let (hangs, on_hang) = counter();
    let hb = Heartbeat::default();
    // Ticks every 20 ms against a 6 s limit: a busy machine stretches a
    // sleep, but not that far.
    let wd = Watchdog::spawn(Duration::from_secs(2), &hb, on_hang).unwrap();
    for _ in 0..20 {
        hb.tick();
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(hangs.load(Ordering::SeqCst), 0);
    drop(wd);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        hangs.load(Ordering::SeqCst),
        0,
        "dropped watchdog is silent"
    );
}

#[test]
fn watchdog_rejects_a_zero_period() {
    let hb = Heartbeat::default();
    assert_eq!(
        Watchdog::spawn(Duration::ZERO, &hb, || {}).err(),
        Some(WatchdogError::ZeroPeriod)
    );
}
