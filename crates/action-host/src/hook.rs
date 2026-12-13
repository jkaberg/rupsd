//! The `command` backend of hooks: one argv run
//! with no shell, a cleared environment, captured output, its own process
//! group and a deadline. Process spawning stays in this crate.
//!
//! Two of the spawn rules cannot be written in safe Rust, which every
//! crate here forbids: closing the descriptors above 2 after the fork
//! (std, tokio and every dependency open theirs close-on-exec, so none
//! reaches the child), and a umask that applies to the child alone (the
//! umask is set around the spawn, under a lock, and put back).

use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rupsd_types::{Flag, HookEvent, HookReport, HookResult, Power};
use rustix::fs::Mode;
use rustix::process::{Pid, Signal, kill_process_group, umask};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};

/// Output kept of each of stdout and stderr.
pub const OUTPUT_CAP: usize = 16 * 1024;
/// SIGTERM to SIGKILL.
pub const KILL_GRACE: Duration = Duration::from_secs(2);
/// The `PATH` of a hook.
pub const HOOK_PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin";
/// How long the output of a command that has exited may still be read:
/// a child it left behind can hold the pipes open.
const DRAIN: Duration = Duration::from_millis(250);

/// The environment of a hook: `PATH` and the `RUPSD_*` set. A value that
/// is unknown is empty.
pub fn hook_env(name: &str, node: &str, ev: &HookEvent) -> Vec<(String, String)> {
    let num = |v: Option<String>| v.unwrap_or_default();
    let power = match ev.power {
        Some(Power::OnLine) => Flag::OnLine.as_str(),
        Some(Power::OnBattery) => Flag::OnBattery.as_str(),
        Some(Power::Unknown) | None => "",
    };
    let mut env = vec![
        ("PATH", HOOK_PATH.to_owned()),
        ("RUPSD_HOOK", name.to_owned()),
        ("RUPSD_TRIGGER", ev.trigger.as_str().to_owned()),
        ("RUPSD_NODE", node.to_owned()),
        (
            "RUPSD_DEVICE",
            ev.device.as_deref().unwrap_or("").to_owned(),
        ),
        ("RUPSD_REASON", ev.reason.clone()),
        (
            "RUPSD_DRY_RUN",
            if ev.dry_run { "1" } else { "0" }.to_owned(),
        ),
        (
            "RUPSD_DEADLINE_SECS",
            num(ev.deadline_secs.map(|n| n.to_string())),
        ),
        ("RUPSD_TIMESTAMP", ev.timestamp.clone()),
        ("RUPSD_POWER", power.to_owned()),
        (
            "RUPSD_BATTERY_CHARGE",
            num(ev.charge.map(|n| n.to_string())),
        ),
        (
            "RUPSD_BATTERY_RUNTIME",
            num(ev.runtime.map(|n| n.to_string())),
        ),
        (
            "RUPSD_ON_BATTERY_SECS",
            num(ev.on_battery_secs.map(|n| n.to_string())),
        ),
        ("RUPSD_AFTER_S", num(ev.after_s.map(|n| n.to_string()))),
    ];
    if ev.test {
        env.push(("RUPSD_TEST", "1".to_owned()));
    }
    env.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

/// Is `argv[0]` a command the daemon may run: see [`check_command_as`].
pub fn check_command(argv: &[String]) -> Result<(), String> {
    check_command_as(argv, rustix::process::geteuid().as_raw())
}

/// Where a hidden or missing path is most likely the sandbox's doing.
fn sandbox_hint() -> &'static str {
    " (the daemon runs in a sandbox: /home, /root and /run/user are hidden from it and \
     it sees only part of the file system; see Hooks in install.md)"
}

fn hidden_by_sandbox(path: &str) -> bool {
    ["/home/", "/root/", "/run/user/"]
        .iter()
        .any(|p| path.starts_with(p))
}

/// `argv[0]` is absolute, exists, is executable by the daemon user, and it
/// and every directory above it belong to root or `uid` and are not
/// writable by group or others. The chain is walked along the path as
/// written and along the path it resolves to, so a link cannot lead out
/// of it.
///
/// A group or world writable directory passes only when it is sticky and
/// the next component is a real entry owned by root or `uid` (see
/// [`entry_ok`]); that is what lets `/tmp` stand above a test's files.
pub fn check_command_as(argv: &[String], uid: u32) -> Result<(), String> {
    let first = argv.first().ok_or("empty command")?;
    let p = Path::new(first);
    if !p.is_absolute() {
        return Err(format!("{first}: not an absolute path"));
    }
    let hint = |why: String| {
        if hidden_by_sandbox(first) {
            format!("{first}: {why}{}", sandbox_hint())
        } else {
            format!("{first}: {why}")
        }
    };
    let canon = std::fs::canonicalize(p).map_err(|e| {
        let why = if e.kind() == io::ErrorKind::NotFound {
            format!("does not exist{}", sandbox_hint())
        } else {
            format!("{e}{}", sandbox_hint())
        };
        format!("{first}: {why}")
    })?;
    let meta = std::fs::metadata(&canon).map_err(|e| hint(e.to_string()))?;
    if !meta.is_file() {
        return Err(hint("not a regular file".into()));
    }
    rustix::fs::access(&canon, rustix::fs::Access::EXEC_OK)
        .map_err(|e| hint(format!("not executable by the daemon user: {e}")))?;
    for walk in [p, canon.as_path()] {
        let mut chain: Vec<&Path> = walk.ancestors().collect();
        chain.reverse();
        let mut ents = Vec::with_capacity(chain.len());
        for a in &chain {
            let m =
                std::fs::symlink_metadata(a).map_err(|e| hint(format!("{}: {e}", a.display())))?;
            ents.push(Ent::of(&m));
        }
        for (i, a) in chain.iter().enumerate() {
            entry_ok(&ents[i], ents.get(i + 1), uid)
                .map_err(|why| hint(format!("{}: {why}", a.display())))?;
        }
    }
    Ok(())
}

/// What the check looks at of one path component.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ent {
    pub uid: u32,
    pub mode: u32,
    pub dir: bool,
    pub link: bool,
}

impl Ent {
    fn of(m: &std::fs::Metadata) -> Ent {
        Ent {
            uid: m.uid(),
            mode: m.mode(),
            dir: m.is_dir(),
            link: m.file_type().is_symlink(),
        }
    }
}

/// One component of the chain. `next` is the component below it, if any.
/// Owned by root or `uid`; a link has no mode of its own. A directory
/// writable by group or others is acceptable only when it is sticky and
/// the entry below it is a real file or directory owned by root or `uid`:
/// nobody else can then remove or replace that entry.
pub(crate) fn entry_ok(e: &Ent, next: Option<&Ent>, uid: u32) -> Result<(), String> {
    let trusted = |u: u32| u == 0 || u == uid;
    if !trusted(e.uid) {
        return Err(format!(
            "owned by uid {}; only root and the daemon user may own it",
            e.uid
        ));
    }
    if e.link || e.mode & 0o022 == 0 {
        return Ok(());
    }
    let sticky = e.dir && e.mode & 0o1000 != 0;
    match next {
        Some(n) if sticky && !n.link && trusted(n.uid) => Ok(()),
        Some(n) if sticky && n.link => {
            Err("writable by group or others and the entry below it is a link".to_owned())
        }
        Some(n) if sticky => Err(format!(
            "writable by group or others and the entry below it is owned by uid {}",
            n.uid
        )),
        _ => Err(format!(
            "writable by group or others (mode {:o})",
            e.mode & 0o7777
        )),
    }
}

/// What the umask is while a hook is forked.
static UMASK: Mutex<()> = Mutex::new(());

/// `ETXTBSY`: the file is still open for writing in a thread that forked.
const ETXTBSY: i32 = 26;

/// Who owns a forked command's group while its spawn is off the runtime.
#[derive(Default)]
struct Handover {
    /// The run was dropped: the spawn kills what it forks.
    cancelled: bool,
    /// The group forked and not yet taken over by the run.
    group: Option<Pid>,
}

fn group_of(child: &Child) -> Option<Pid> {
    child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(Pid::from_raw)
}

fn lock(h: &Mutex<Handover>) -> std::sync::MutexGuard<'_, Handover> {
    h.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Set on drop: a run dropped while its spawn is on the blocking thread
/// kills the group the spawn forked, whichever side holds it then.
struct SpawnGuard(std::sync::Arc<Mutex<Handover>>);

impl Drop for SpawnGuard {
    fn drop(&mut self) {
        let mut h = lock(&self.0);
        h.cancelled = true;
        if let Some(pid) = h.group.take() {
            let _ = kill_process_group(pid, Signal::KILL);
        }
    }
}

/// Fork and exec off the runtime: a slow file system must not stall the
/// loops that share it. Returns the child and its group, which the
/// caller now owns.
async fn spawn(mut cmd: Command) -> io::Result<(Child, Option<Pid>)> {
    let handover = std::sync::Arc::new(Mutex::new(Handover::default()));
    let guard = SpawnGuard(handover.clone());
    let spawned = tokio::task::spawn_blocking(move || {
        let mut tries = 0;
        loop {
            let spawned = {
                let _one = UMASK
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let old = umask(Mode::from_raw_mode(0o077));
                let r = cmd.spawn();
                umask(old);
                r
            };
            #[cfg(test)]
            if spawned.is_ok() {
                spawn_gate::hold(&cmd);
            }
            match spawned {
                Err(e) if e.raw_os_error() == Some(ETXTBSY) && tries < 5 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(child) => {
                    let group = group_of(&child);
                    let mut h = lock(&handover);
                    if h.cancelled {
                        // Nobody waits for it: kill the group, and the
                        // child, dropped, is killed and reaped by tokio.
                        if let Some(pid) = group {
                            let _ = kill_process_group(pid, Signal::KILL);
                        }
                    } else {
                        h.group = group;
                    }
                    return Ok(child);
                }
                Err(e) => return Err(e),
            }
        }
    })
    .await
    .unwrap_or_else(|e| Err(io::Error::other(format!("the spawn did not run: {e}"))));
    let group = lock(&guard.0).group.take();
    spawned.map(|child| (child, group))
}

/// Holds a spawn on its blocking thread, after the fork, until a test
/// lets it go: the window in which a dropped run must still kill.
#[cfg(test)]
mod spawn_gate {
    use std::sync::{Condvar, Mutex};

    /// A command carrying this variable is held under its value.
    pub const KEY: &str = "RUPSD_TEST_SPAWN_GATE";

    struct State {
        held: Vec<String>,
        released: Vec<String>,
    }

    static STATE: Mutex<State> = Mutex::new(State {
        held: Vec::new(),
        released: Vec::new(),
    });
    static CHANGED: Condvar = Condvar::new();

    /// The longest a spawn is held: a test that panics before it lets
    /// go cannot leave the blocking thread stuck.
    const MOST: std::time::Duration = std::time::Duration::from_secs(60);

    fn lock() -> std::sync::MutexGuard<'static, State> {
        STATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn hold(cmd: &tokio::process::Command) {
        let Some(tag) = cmd
            .as_std()
            .get_envs()
            .find(|(k, _)| *k == KEY)
            .and_then(|(_, v)| v)
            .map(|v| v.to_string_lossy().into_owned())
        else {
            return;
        };
        let end = std::time::Instant::now() + MOST;
        let mut s = lock();
        s.held.push(tag.clone());
        CHANGED.notify_all();
        while !s.released.contains(&tag) {
            let left = end.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return;
            }
            s = CHANGED
                .wait_timeout(s, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }

    pub fn is_held(tag: &str) -> bool {
        lock().held.iter().any(|t| t == tag)
    }

    pub fn release(tag: &str) {
        lock().released.push(tag.to_owned());
        CHANGED.notify_all();
    }

    /// Lets its tag go when dropped, by a panicking test too.
    pub struct Release(pub String);

    impl Drop for Release {
        fn drop(&mut self) {
            release(&self.0);
        }
    }
}

/// Kills what is left of a process group when the run is dropped before
/// the command was reaped.
struct GroupGuard(Option<Pid>);

impl Drop for GroupGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            let _ = kill_process_group(pid, Signal::KILL);
        }
    }
}

#[derive(Default)]
struct Capture {
    buf: Vec<u8>,
    truncated: bool,
}

/// Read to the end, keeping the first [`OUTPUT_CAP`] bytes and draining
/// the rest so the writer never blocks.
async fn read_capped<R: AsyncRead + Unpin>(r: &mut Option<R>, cap: &mut Capture) {
    let Some(r) = r else { return };
    let mut chunk = [0u8; 4096];
    loop {
        match r.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                let room = OUTPUT_CAP.saturating_sub(cap.buf.len());
                let take = n.min(room);
                cap.buf.extend_from_slice(&chunk[..take]);
                if take < n {
                    cap.truncated = true;
                }
            }
        }
    }
}

/// Wait for the command; past `timeout` SIGTERM to its group, `grace`
/// later SIGKILL. The command is always reaped. `true` is a timeout.
async fn supervise(
    child: &mut Child,
    group: Option<Pid>,
    timeout: Duration,
    grace: Duration,
) -> (io::Result<std::process::ExitStatus>, bool) {
    let signal = |s: Signal| {
        if let Some(pid) = group {
            let _ = kill_process_group(pid, s);
        }
    };
    if let Ok(status) = tokio::time::timeout(timeout, child.wait()).await {
        // Whatever the command left running goes with it: a notify hook
        // must not daemonise.
        signal(Signal::KILL);
        return (status, false);
    }
    signal(Signal::TERM);
    let status = match tokio::time::timeout(grace, child.wait()).await {
        Ok(status) => {
            // What the command left behind goes too.
            signal(Signal::KILL);
            status
        }
        Err(_) => {
            signal(Signal::KILL);
            child.wait().await
        }
    };
    (status, true)
}

fn failed(note: String, started: Instant) -> HookReport {
    HookReport {
        result: HookResult::Failed,
        exit: None,
        duration: started.elapsed(),
        stdout: String::new(),
        stderr: String::new(),
        truncated: false,
        note: Some(note),
        http_status: None,
        unit_result: None,
    }
}

/// Run `argv` with `env` (and nothing else), for at most `timeout`, then
/// SIGTERM to the group, `grace` later SIGKILL. Dropping the future kills
/// the group.
pub async fn run_command(
    argv: &[String],
    env: &[(String, String)],
    timeout: Duration,
    grace: Duration,
) -> HookReport {
    let started = Instant::now();
    let Some((prog, args)) = argv.split_first() else {
        return failed("empty command".into(), started);
    };
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .current_dir("/")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    // The group leads with the command's own pid.
    let (mut child, group) = match spawn(cmd).await {
        Ok(c) => c,
        Err(e) => return failed(format!("cannot start {prog}: {e}"), started),
    };
    let mut guard = GroupGuard(group);
    let (mut out, mut err) = (child.stdout.take(), child.stderr.take());
    let (mut got_out, mut got_err) = (Capture::default(), Capture::default());
    let (status, timed_out) = {
        let mut readers = std::pin::pin!(async {
            tokio::join!(
                read_capped(&mut out, &mut got_out),
                read_capped(&mut err, &mut got_err)
            );
        });
        let mut sup = std::pin::pin!(supervise(&mut child, group, timeout, grace));
        let mut readers_done = false;
        let done = loop {
            tokio::select! {
                r = &mut sup => break r,
                () = &mut readers, if !readers_done => readers_done = true,
            }
        };
        if !readers_done {
            let _ = tokio::time::timeout(DRAIN, &mut readers).await;
        }
        done
    };
    guard.0 = None;
    let (result, exit, note) = match status {
        Ok(st) if timed_out => (HookResult::Timeout, st.code(), None),
        Ok(st) if st.success() => (HookResult::Ok, st.code(), None),
        Ok(st) => (
            HookResult::Failed,
            st.code(),
            st.signal().map(|s| format!("killed by signal {s}")),
        ),
        Err(e) => (HookResult::Failed, None, Some(format!("wait failed: {e}"))),
    };
    HookReport {
        result,
        exit,
        duration: started.elapsed(),
        stdout: String::from_utf8_lossy(&got_out.buf).into_owned(),
        stderr: String::from_utf8_lossy(&got_err.buf).into_owned(),
        truncated: got_out.truncated || got_err.truncated,
        note,
        http_status: None,
        unit_result: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rupsd_types::{HookTrigger, Power};
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(tag: &str) -> Tmp {
            let p = std::env::temp_dir().join(format!("rupsd-hook-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            Tmp(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
        fn file(&self, name: &str, text: &str, mode: u32) -> String {
            let p = self.0.join(name);
            std::fs::write(&p, text).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
            p.display().to_string()
        }
        fn dir(&self, name: &str, mode: u32) -> PathBuf {
            let p = self.0.join(name);
            std::fs::create_dir_all(&p).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
            p
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn sh(script: &str) -> Vec<String> {
        vec!["/bin/sh".into(), "-c".into(), script.into()]
    }

    fn event() -> HookEvent {
        HookEvent {
            trigger: HookTrigger::OnBattery,
            device: Some(Arc::from("rack")),
            timestamp: "2026-12-10T10:00:00Z".into(),
            reason: "r".into(),
            dry_run: true,
            deadline_secs: None,
            power: Some(Power::OnBattery),
            charge: Some(97),
            runtime: Some(1180),
            on_battery_secs: Some(12),
            after_s: Some(300),
            test: false,
        }
    }

    const SHORT: Duration = Duration::from_millis(300);
    const BRIEF: Duration = Duration::from_millis(200);
    const LONG: Duration = Duration::from_secs(20);

    fn env_map(text: &str) -> std::collections::BTreeMap<String, String> {
        text.lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
    }

    // ---- environment ---------------------------------------------------

    #[tokio::test]
    async fn the_environment_is_exactly_the_listed_set() {
        let env = hook_env("tell-me", "rack1", &event());
        let r = run_command(&["/usr/bin/env".into()], &env, LONG, BRIEF).await;
        assert_eq!(r.result, HookResult::Ok, "{r:?}");
        let got = env_map(&r.stdout);
        let want: std::collections::BTreeMap<String, String> = [
            ("PATH", HOOK_PATH),
            ("RUPSD_HOOK", "tell-me"),
            ("RUPSD_TRIGGER", "on_battery"),
            ("RUPSD_NODE", "rack1"),
            ("RUPSD_DEVICE", "rack"),
            ("RUPSD_REASON", "r"),
            ("RUPSD_DRY_RUN", "1"),
            ("RUPSD_DEADLINE_SECS", ""),
            ("RUPSD_TIMESTAMP", "2026-12-10T10:00:00Z"),
            ("RUPSD_POWER", "on_battery"),
            ("RUPSD_BATTERY_CHARGE", "97"),
            ("RUPSD_BATTERY_RUNTIME", "1180"),
            ("RUPSD_ON_BATTERY_SECS", "12"),
            ("RUPSD_AFTER_S", "300"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        assert_eq!(got, want);
    }

    #[test]
    fn unknown_values_are_empty_and_a_test_run_says_so() {
        let mut ev = event();
        ev.device = None;
        ev.power = None;
        ev.charge = None;
        ev.runtime = None;
        ev.on_battery_secs = None;
        ev.after_s = None;
        ev.dry_run = false;
        ev.deadline_secs = Some(30);
        ev.test = true;
        let env: std::collections::BTreeMap<_, _> = hook_env("h", "n", &ev).into_iter().collect();
        for k in [
            "RUPSD_DEVICE",
            "RUPSD_POWER",
            "RUPSD_BATTERY_CHARGE",
            "RUPSD_BATTERY_RUNTIME",
            "RUPSD_ON_BATTERY_SECS",
            "RUPSD_AFTER_S",
        ] {
            assert_eq!(env.get(k).map(String::as_str), Some(""), "{k}");
        }
        assert_eq!(env["RUPSD_DRY_RUN"], "0");
        assert_eq!(env["RUPSD_DEADLINE_SECS"], "30");
        assert_eq!(env["RUPSD_TEST"], "1");
        assert!(
            !hook_env("h", "n", &event())
                .iter()
                .any(|(k, _)| k == "RUPSD_TEST")
        );
    }

    // ---- spawn rules ---------------------------------------------------

    #[tokio::test]
    async fn stdin_is_null_cwd_is_root_umask_is_077_and_it_leads_its_group() {
        let script = "read x; echo \"stdin:[$x]\"; echo \"cwd:$(pwd)\"; echo \"umask:$(umask)\"; \
                      echo \"pid-pgrp:$$ $(cut -d' ' -f5 /proc/$$/stat)\"";
        let r = run_command(&sh(script), &[], LONG, BRIEF).await;
        assert_eq!(r.result, HookResult::Ok, "{r:?}");
        let out = r.stdout;
        assert!(out.contains("stdin:[]"), "{out}");
        assert!(out.contains("cwd:/\n"), "{out}");
        assert!(out.contains("umask:0077"), "{out}");
        let line = out.lines().find(|l| l.starts_with("pid-pgrp:")).unwrap();
        let (pid, pgrp) = line["pid-pgrp:".len()..].split_once(' ').unwrap();
        assert_eq!(pid, pgrp, "its own process group: {out}");
    }

    #[tokio::test]
    async fn the_daemons_descriptors_are_not_inherited() {
        use std::os::fd::AsRawFd;
        let tmp = Tmp::new("fds");
        let file = std::fs::File::open(tmp.path()).unwrap();
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        // By what each descriptor points at, not by number: other tests
        // open and close descriptors at the same time, so the shell's own
        // descriptor for reading the directory can have the number of one
        // of ours.
        let script = "for f in /proc/$$/fd/*; do echo \"fd:${f##*/}:$(readlink \"$f\")\"; done";
        let r = run_command(&sh(script), &[], LONG, BRIEF).await;
        let theirs: Vec<(i32, &str)> = r
            .stdout
            .lines()
            .filter_map(|l| {
                let (n, target) = l.strip_prefix("fd:")?.split_once(':')?;
                Some((n.parse().ok()?, target))
            })
            .collect();
        let fds: Vec<i32> = theirs.iter().map(|(n, _)| *n).collect();
        for mine in [file.as_raw_fd(), a.as_raw_fd(), b.as_raw_fd()] {
            let target = std::fs::read_link(format!("/proc/self/fd/{mine}")).unwrap();
            let target = target.to_string_lossy();
            assert!(
                !theirs.iter().any(|(_, t)| *t == target),
                "fd {mine} ({target}) leaked into {theirs:?}"
            );
        }
        assert!(
            fds.contains(&0) && fds.contains(&1) && fds.contains(&2),
            "{fds:?}"
        );
    }

    #[tokio::test]
    async fn exit_status_decides_the_result() {
        let r = run_command(&sh("exit 0"), &[], LONG, BRIEF).await;
        assert_eq!((r.result, r.exit), (HookResult::Ok, Some(0)));
        let r = run_command(&sh("exit 7"), &[], LONG, BRIEF).await;
        assert_eq!((r.result, r.exit), (HookResult::Failed, Some(7)));
        let r = run_command(&sh("kill -9 $$"), &[], LONG, BRIEF).await;
        assert_eq!((r.result, r.exit), (HookResult::Failed, None), "{r:?}");
        assert!(r.note.is_some());
    }

    #[tokio::test]
    async fn a_command_that_cannot_start_is_a_failure_with_a_note() {
        let r = run_command(&["/nonexistent/rupsd-hook".into()], &[], LONG, BRIEF).await;
        assert_eq!((r.result, r.exit), (HookResult::Failed, None));
        assert!(r.note.unwrap().contains("/nonexistent/rupsd-hook"));
    }

    // ---- output --------------------------------------------------------

    #[tokio::test]
    async fn each_stream_is_capped_at_16_kib_and_the_child_never_blocks() {
        let script = "i=0; while [ $i -lt 400 ]; do printf '%0256d' 0; i=$((i+1)); done; \
                      i=0; while [ $i -lt 100 ]; do printf '%0256d' 1 >&2; i=$((i+1)); done; \
                      echo done >&2";
        let r = run_command(&sh(script), &[], LONG, BRIEF).await;
        assert_eq!(r.result, HookResult::Ok, "{r:?}");
        assert_eq!(r.stdout.len(), OUTPUT_CAP);
        assert_eq!(r.stderr.len(), OUTPUT_CAP);
        assert!(r.truncated);
        assert!(r.stdout.starts_with("000"));
    }

    #[tokio::test]
    async fn short_output_is_kept_whole_and_not_marked_truncated() {
        let r = run_command(&sh("echo out; echo err >&2"), &[], LONG, BRIEF).await;
        assert_eq!((r.stdout.as_str(), r.stderr.as_str()), ("out\n", "err\n"));
        assert!(!r.truncated);
    }

    // ---- timeout and groups -------------------------------------------

    fn alive(pid: i32) -> bool {
        // A zombie nobody reaps (no init in a container) is dead.
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(s) => {
                s.rsplit(')')
                    .next()
                    .map(|r| r.trim_start().starts_with('Z'))
                    == Some(false)
            }
            Err(_) => false,
        }
    }

    /// How long a test waits for a process to act. The processes run in
    /// real time, so a busy machine can take seconds; the deadline only
    /// bounds a test that would otherwise hang.
    const PATIENCE: Duration = Duration::from_secs(30);

    async fn pid_in(path: &Path) -> i32 {
        let end = std::time::Instant::now() + PATIENCE;
        loop {
            if let Ok(s) = std::fs::read_to_string(path)
                && let Ok(p) = s.trim().parse()
            {
                return p;
            }
            assert!(
                std::time::Instant::now() < end,
                "no pid in {}",
                path.display()
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Waits for `pid` to die; fails with `why` if it outlives the deadline.
    async fn until_dead(pid: i32, why: &str) {
        let end = std::time::Instant::now() + PATIENCE;
        while alive(pid) {
            assert!(
                std::time::Instant::now() < end,
                "{why}: {:?}",
                std::fs::read_to_string(format!("/proc/{pid}/status"))
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn a_timeout_kills_the_whole_process_group() {
        let tmp = Tmp::new("group");
        let pidfile = tmp.path().join("sleeper.pid");
        let script = format!("sleep 60 & echo $! > {}; wait", pidfile.display());
        let r = run_command(&sh(&script), &[], SHORT, BRIEF).await;
        assert_eq!(r.result, HookResult::Timeout, "{r:?}");
        let sleeper = pid_in(&pidfile).await;
        until_dead(sleeper, "the sleeper outlived the hook").await;
    }

    #[tokio::test]
    async fn a_command_that_ignores_sigterm_is_killed_after_the_grace() {
        let t0 = std::time::Instant::now();
        let r = run_command(
            &sh("trap '' TERM; while :; do sleep 1; done"),
            &[],
            SHORT,
            BRIEF,
        )
        .await;
        assert_eq!(r.result, HookResult::Timeout, "{r:?}");
        let took = t0.elapsed();
        assert!(took >= SHORT + BRIEF, "killed too early: {took:?}");
        assert!(took < Duration::from_secs(5), "{took:?}");
    }

    #[tokio::test]
    async fn a_command_that_finishes_before_the_deadline_is_not_a_timeout() {
        let r = run_command(&sh("sleep 0.1"), &[], LONG, BRIEF).await;
        assert_eq!(r.result, HookResult::Ok);
        assert!(r.duration >= Duration::from_millis(90) && r.duration < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn dropping_the_run_kills_the_group() {
        let tmp = Tmp::new("drop");
        let pidfile = tmp.path().join("sleeper.pid");
        // More output than a pipe holds first: the write only finishes
        // once the run reads it, so the pid shows up after the run holds
        // the child, not while the spawn is still on its blocking thread.
        let script = format!(
            "head -c 200000 /dev/zero; sleep 60 & echo $! > {}; wait",
            pidfile.display()
        );
        let task = tokio::spawn(async move {
            run_command(&sh(&script), &[], LONG, BRIEF).await;
        });
        let sleeper = pid_in(&pidfile).await;
        assert!(alive(sleeper));
        task.abort();
        let _ = task.await;
        until_dead(sleeper, "the sleeper outlived a dropped run").await;
    }

    #[tokio::test]
    async fn a_run_dropped_while_the_spawn_is_off_the_runtime_kills_the_group() {
        let tmp = Tmp::new("drop-in-spawn");
        let pidfile = tmp.path().join("sleeper.pid");
        let tag = tmp.path().display().to_string();
        let script = format!("sleep 60 & echo $! > {}; wait", pidfile.display());
        let env = vec![(spawn_gate::KEY.to_owned(), tag.clone())];
        let gate = spawn_gate::Release(tag.clone());
        let task = tokio::spawn(async move {
            run_command(&sh(&script), &env, LONG, BRIEF).await;
        });
        let end = std::time::Instant::now() + PATIENCE;
        while !spawn_gate::is_held(&tag) {
            assert!(std::time::Instant::now() < end, "the spawn never forked");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // The command runs while its spawn is still held: the sleeper
        // starts, and the run is dropped before it holds the child.
        let sleeper = pid_in(&pidfile).await;
        task.abort();
        let _ = task.await;
        drop(gate);
        until_dead(sleeper, "the sleeper outlived a run dropped in its spawn").await;
    }

    #[tokio::test]
    async fn a_background_child_does_not_outlive_a_finished_hook() {
        let tmp = Tmp::new("outlive");
        let pidfile = tmp.path().join("bg.pid");
        let script = format!("sleep 60 & echo $! > {}; exit 0", pidfile.display());
        let r = run_command(&sh(&script), &[], LONG, BRIEF).await;
        assert_eq!(r.result, HookResult::Ok, "{r:?}");
        let bg = pid_in(&pidfile).await;
        until_dead(bg, "the background child outlived the hook").await;
    }

    #[tokio::test]
    async fn a_lingering_child_holding_the_pipe_does_not_hold_the_report_back() {
        let t0 = std::time::Instant::now();
        let r = run_command(&sh("echo hi; sleep 5 &"), &[], LONG, BRIEF).await;
        assert_eq!((r.result, r.stdout.as_str()), (HookResult::Ok, "hi\n"));
        assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
    }

    // ---- the command check --------------------------------------------

    fn me() -> u32 {
        rustix::process::geteuid().as_raw()
    }

    fn argv(p: &str) -> Vec<String> {
        vec![p.to_owned()]
    }

    #[test]
    fn a_good_command_passes() {
        let tmp = Tmp::new("good");
        let f = tmp.file("hook", "#!/bin/sh\n", 0o755);
        assert_eq!(check_command_as(&argv(&f), me()), Ok(()));
        assert_eq!(check_command(&argv("/bin/sh")), Ok(()));
    }

    #[test]
    fn empty_relative_missing_and_non_files_are_refused() {
        let tmp = Tmp::new("shape");
        assert!(check_command_as(&[], me()).unwrap_err().contains("empty"));
        let e = check_command_as(&argv("hook.sh"), me()).unwrap_err();
        assert!(e.contains("absolute"), "{e}");
        let missing = tmp.path().join("nope").display().to_string();
        let e = check_command_as(&argv(&missing), me()).unwrap_err();
        assert!(e.contains(&missing) && e.contains("sandbox"), "{e}");
        let dir = tmp.dir("d", 0o755).display().to_string();
        let e = check_command_as(&argv(&dir), me()).unwrap_err();
        assert!(e.contains("not a regular file"), "{e}");
    }

    #[test]
    fn a_file_the_daemon_cannot_execute_is_refused() {
        let tmp = Tmp::new("noexec");
        let f = tmp.file("hook", "x", 0o644);
        let e = check_command_as(&argv(&f), me()).unwrap_err();
        assert!(e.contains("not executable"), "{e}");
    }

    #[test]
    fn a_group_or_other_writable_file_is_refused() {
        let tmp = Tmp::new("fwrite");
        for mode in [0o775, 0o757, 0o777] {
            let f = tmp.file("hook", "x", mode);
            let e = check_command_as(&argv(&f), me()).unwrap_err();
            assert!(e.contains("writable by group or others"), "{mode:o}: {e}");
        }
    }

    #[test]
    fn a_world_writable_parent_or_ancestor_is_refused() {
        let tmp = Tmp::new("dwrite");
        let open = tmp.dir("open", 0o777);
        std::fs::write(open.join("hook"), "x").unwrap();
        std::fs::set_permissions(open.join("hook"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let f = open.join("hook").display().to_string();
        let e = check_command_as(&argv(&f), me()).unwrap_err();
        assert!(e.contains("writable by group or others"), "{e}");
        // The grandparent counts too.
        let inner = open.join("inner");
        std::fs::create_dir(&inner).unwrap();
        std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(inner.join("hook"), "x").unwrap();
        std::fs::set_permissions(inner.join("hook"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let g = inner.join("hook").display().to_string();
        let e = check_command_as(&argv(&g), me()).unwrap_err();
        assert!(e.contains("writable by group or others"), "{e}");
        // Group-writable is no better.
        let grp = tmp.dir("grp", 0o775);
        std::fs::write(grp.join("hook"), "x").unwrap();
        std::fs::set_permissions(grp.join("hook"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let h = grp.join("hook").display().to_string();
        assert!(check_command_as(&argv(&h), me()).is_err());
    }

    #[test]
    fn a_symlink_planted_in_a_sticky_directory_is_refused() {
        let tmp = Tmp::new("stickylink");
        let sticky = tmp.dir("sticky", 0o1777);
        let target = tmp.file("real", "x", 0o755);
        symlink(&target, sticky.join("link")).unwrap();
        let l = sticky.join("link").display().to_string();
        let e = check_command_as(&argv(&l), me()).unwrap_err();
        assert!(e.contains("link"), "{e}");
        // A real file of ours in the same directory is fine.
        let f = sticky.join("hook");
        std::fs::write(&f, "x").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            check_command_as(&argv(&f.display().to_string()), me()),
            Ok(())
        );
    }

    #[test]
    fn a_foreign_entry_in_a_sticky_directory_is_refused() {
        let dir = Ent {
            uid: 0,
            mode: 0o41777,
            dir: true,
            link: false,
        };
        let mine = Ent {
            uid: 1000,
            mode: 0o40755,
            dir: true,
            link: false,
        };
        let foreign = Ent {
            uid: 4242,
            mode: 0o40755,
            dir: true,
            link: false,
        };
        let link = Ent {
            uid: 1000,
            mode: 0o120777,
            dir: false,
            link: true,
        };
        assert_eq!(entry_ok(&dir, Some(&mine), 1000), Ok(()));
        assert_eq!(entry_ok(&dir, Some(&Ent { uid: 0, ..mine }), 1000), Ok(()));
        assert!(
            entry_ok(&dir, Some(&foreign), 1000)
                .unwrap_err()
                .contains("4242")
        );
        assert!(
            entry_ok(&dir, Some(&link), 1000)
                .unwrap_err()
                .contains("link")
        );
        // Not sticky: never acceptable.
        let open = Ent {
            mode: 0o40777,
            ..dir
        };
        assert!(entry_ok(&open, Some(&mine), 1000).is_err());
        // Group-writable and sticky counts the same.
        let grp = Ent {
            mode: 0o41775,
            ..dir
        };
        assert_eq!(entry_ok(&grp, Some(&mine), 1000), Ok(()));
        assert!(entry_ok(&grp, Some(&foreign), 1000).is_err());
        // A link needs a trusted owner and nothing else.
        assert_eq!(entry_ok(&link, None, 1000), Ok(()));
        assert!(entry_ok(&Ent { uid: 4242, ..link }, None, 1000).is_err());
    }

    #[test]
    fn a_symlink_in_an_unsafe_directory_is_refused() {
        let tmp = Tmp::new("link");
        let open = tmp.dir("open", 0o777);
        let target = tmp.file("real", "x", 0o755);
        symlink(&target, open.join("link")).unwrap();
        let l = open.join("link").display().to_string();
        assert!(check_command_as(&argv(&l), me()).is_err());
        // A link in a safe directory to a safe file is fine.
        let safe = tmp.dir("safe", 0o755);
        symlink(&target, safe.join("link")).unwrap();
        let l = safe.join("link").display().to_string();
        assert_eq!(check_command_as(&argv(&l), me()), Ok(()));
    }

    #[test]
    fn an_owner_other_than_root_or_the_daemon_is_refused() {
        let tmp = Tmp::new("owner");
        let f = tmp.file("hook", "x", 0o755);
        let e = if me() == 0 {
            // Root trusts only root: hand the directory to someone else.
            let uid = Some(rustix::fs::Uid::from_raw(12345));
            rustix::fs::chown(tmp.path(), uid, None).unwrap();
            check_command_as(&argv(&f), 0).unwrap_err()
        } else {
            check_command_as(&argv(&f), me() + 1).unwrap_err()
        };
        assert!(e.contains("owned by"), "{e}");
    }

    #[test]
    fn a_path_under_home_names_the_sandbox() {
        let e = check_command_as(&argv("/home/nobody-rupsd/hook"), me()).unwrap_err();
        assert!(e.contains("sandbox") && e.contains("/home"), "{e}");
    }
}
