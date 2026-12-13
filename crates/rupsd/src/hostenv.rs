//! `HostEnv`: what differs between systemd, Docker and a plain supervisor
//!. Every OS touchpoint goes through
//! [`Sys`].

mod mountinfo;
mod notify;
mod sys;
mod watchdog;

#[cfg(test)]
mod tests;

pub use sys::{RealSys, Sys};
pub use watchdog::{Heartbeat, Watchdog, abort_on_hang};

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub const BOOT_ID_PATH: &str = "/proc/sys/kernel/random/boot_id";
pub const MOUNTINFO_PATH: &str = "/proc/self/mountinfo";
pub const DOCKERENV_PATH: &str = "/.dockerenv";
pub const CONTAINERENV_PATH: &str = "/run/.containerenv";
pub const CGROUP_PATH: &str = "/proc/1/cgroup";

/// The `runtime` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeSetting {
    Auto,
    Systemd,
    Docker,
    Plain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostKind {
    Systemd,
    Docker,
    Plain,
}

/// Native journald records or JSON lines on stdout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    Journald,
    Json,
}

/// Where log lines go once the format and the journal are known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogSink {
    Journald,
    Json,
    /// Plain text on stdout, no timestamps: the journal-less fallback.
    StdoutText,
}

/// The sink for `format`; `journald_available` is whether the journal
/// socket could be opened. Pure, so the fallback is testable.
pub fn choose_sink(format: LogFormat, journald_available: bool) -> LogSink {
    match format {
        LogFormat::Json => LogSink::Json,
        LogFormat::Journald if journald_available => LogSink::Journald,
        LogFormat::Journald => LogSink::StdoutText,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateDirStatus {
    Writable,
    ReadOnly(String),
    /// Container only: the state dir would not survive a restart.
    NotPersistent(String),
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BootIdError {
    #[error("cannot read the boot id: {0}")]
    Read(String),
    #[error("the boot id is empty")]
    Empty,
    #[error("the boot id is not a UUID: {0:?}")]
    Invalid(String),
}

pub trait HostEnv: Send + Sync + std::fmt::Debug {
    fn kind(&self) -> HostKind;
    fn notify_ready(&self);
    fn notify_watchdog(&self);
    /// The supervisor's watchdog period (`WATCHDOG_USEC`), if any.
    fn watchdog_period(&self) -> Option<Duration>;
    fn boot_id(&self) -> Result<String, BootIdError>;
    fn state_dir_check(&self, path: &Path) -> StateDirStatus;
    fn log_format(&self) -> LogFormat;

    /// Notify at half the period, as sd_watchdog_enabled(3) advises.
    fn watchdog_interval(&self) -> Option<Duration> {
        self.watchdog_period().map(|p| p / 2)
    }
}

/// Trimmed and validated as a UUID (8-4-4-4-12 hex).
pub fn parse_boot_id(raw: &str) -> Result<String, BootIdError> {
    let id = raw.trim();
    if id.is_empty() {
        return Err(BootIdError::Empty);
    }
    let groups: Vec<&str> = id.split('-').collect();
    let shape = [8, 4, 4, 4, 12];
    let ok = groups.len() == shape.len()
        && groups
            .iter()
            .zip(shape)
            .all(|(g, n)| g.len() == n && g.bytes().all(|b| b.is_ascii_hexdigit()));
    if ok {
        Ok(id.to_owned())
    } else {
        Err(BootIdError::Invalid(id.to_owned()))
    }
}

fn read_boot_id(sys: &dyn Sys) -> Result<String, BootIdError> {
    let raw = sys
        .read_to_string(Path::new(BOOT_ID_PATH))
        .map_err(|e| BootIdError::Read(e.to_string()))?;
    parse_boot_id(&raw)
}

/// Container markers win over systemd's: a unit can run a container, and
/// the container rules (state dir, JSON logs) then apply.
pub fn detect(setting: RuntimeSetting, sys: &dyn Sys) -> HostKind {
    match setting {
        RuntimeSetting::Systemd => return HostKind::Systemd,
        RuntimeSetting::Docker => return HostKind::Docker,
        RuntimeSetting::Plain => return HostKind::Plain,
        RuntimeSetting::Auto => {}
    }
    let set = |k| sys.env(k).is_some_and(|v| !v.is_empty());
    let in_cgroup = sys.read_to_string(Path::new(CGROUP_PATH)).is_ok_and(|t| {
        ["docker", "containerd", "kubepods", "libpod"]
            .iter()
            .any(|w| t.contains(w))
    });
    if sys.exists(Path::new(DOCKERENV_PATH))
        || sys.exists(Path::new(CONTAINERENV_PATH))
        || set("container")
        || in_cgroup
    {
        HostKind::Docker
    } else if set("NOTIFY_SOCKET") || set("INVOCATION_ID") {
        HostKind::Systemd
    } else {
        HostKind::Plain
    }
}

pub fn build(kind: HostKind, sys: Arc<dyn Sys>) -> Box<dyn HostEnv> {
    let notifier = Notifier::new(sys.clone());
    match kind {
        HostKind::Systemd => Box::new(Systemd { sys, notifier }),
        HostKind::Docker => Box::new(Docker { sys, notifier }),
        HostKind::Plain => Box::new(Plain { sys, notifier }),
    }
}

fn dir_status(sys: &dyn Sys, path: &Path) -> StateDirStatus {
    if !sys.is_dir(path) {
        return StateDirStatus::Missing;
    }
    match sys.write_test(path) {
        Ok(()) => StateDirStatus::Writable,
        Err(e) => StateDirStatus::ReadOnly(e.to_string()),
    }
}

/// sd_notify, whatever the kind: a container can have a socket too
/// (`podman --sdnotify=container`).
#[derive(Debug)]
struct Notifier {
    sys: Arc<dyn Sys>,
    socket: Option<String>,
    period: Option<Duration>,
}

impl Notifier {
    fn new(sys: Arc<dyn Sys>) -> Self {
        let socket = sys.env("NOTIFY_SOCKET").filter(|s| !s.is_empty());
        // The watchdog belongs to another process when WATCHDOG_PID says so.
        let ours = sys
            .env("WATCHDOG_PID")
            .is_none_or(|p| p.trim().parse().ok() == Some(sys.pid()));
        let period = notify::parse_watchdog_usec(sys.env("WATCHDOG_USEC").as_deref())
            .filter(|_| ours && socket.is_some());
        Self {
            sys,
            socket,
            period,
        }
    }

    fn send(&self, msg: &str) {
        let Some(addr) = &self.socket else { return };
        match self.sys.send_datagram(addr, msg.as_bytes()) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                tracing::warn!(msg, "sd_notify dropped: the socket is full");
            }
            Err(e) => tracing::warn!(error = %e, "sd_notify failed"),
        }
    }

    fn watchdog(&self) {
        if self.period.is_some() {
            self.send("WATCHDOG=1");
        }
    }
}

/// Container state dirs must outlive the container: a mount that is
/// neither the container root nor memory-backed (a volume on a parent
/// directory is fine).
fn persistence_check(sys: &dyn Sys, path: &Path) -> Option<String> {
    let real = match sys.canonicalize(path) {
        Ok(p) => p,
        Err(e) => return Some(format!("cannot resolve {}: {e}", path.display())),
    };
    let text = match sys.read_to_string(Path::new(MOUNTINFO_PATH)) {
        Ok(t) => t,
        Err(e) => return Some(format!("cannot verify: {e}")),
    };
    let mounts = mountinfo::parse(&text);
    let Some(m) = mountinfo::containing(&mounts, &real) else {
        return Some("cannot verify: no mount holds the path".to_owned());
    };
    if m.point == Path::new("/") {
        Some("it is on the container's root filesystem, not a volume".to_owned())
    } else if matches!(m.fstype.as_str(), "tmpfs" | "ramfs") {
        Some(format!("it is on a {} mount, lost on restart", m.fstype))
    } else {
        None
    }
}

macro_rules! host_env {
    ($name:ident, $kind:expr, $log:expr, $state:expr) => {
        #[derive(Debug)]
        pub struct $name {
            sys: Arc<dyn Sys>,
            notifier: Notifier,
        }

        impl HostEnv for $name {
            fn kind(&self) -> HostKind {
                $kind
            }
            fn notify_ready(&self) {
                self.notifier.send("READY=1");
            }
            fn notify_watchdog(&self) {
                self.notifier.watchdog();
            }
            fn watchdog_period(&self) -> Option<Duration> {
                self.notifier.period
            }
            fn boot_id(&self) -> Result<String, BootIdError> {
                read_boot_id(&*self.sys)
            }
            fn state_dir_check(&self, path: &Path) -> StateDirStatus {
                $state(&*self.sys, path)
            }
            fn log_format(&self) -> LogFormat {
                $log
            }
        }
    };
}

fn docker_state_dir(sys: &dyn Sys, path: &Path) -> StateDirStatus {
    if !sys.is_dir(path) {
        return StateDirStatus::Missing;
    }
    match persistence_check(sys, path) {
        Some(reason) => StateDirStatus::NotPersistent(reason),
        None => dir_status(sys, path),
    }
}

host_env!(Systemd, HostKind::Systemd, LogFormat::Journald, dir_status);
host_env!(Docker, HostKind::Docker, LogFormat::Json, docker_state_dir);
host_env!(Plain, HostKind::Plain, LogFormat::Journald, dir_status);
