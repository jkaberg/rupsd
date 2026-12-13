//! RTC wake alarm and `wake.json`.
use core::time::Duration;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Arms the RTC wake alarm before power-off. Paths are injected; the
/// binary passes `/sys/class/rtc/rtc0/wakealarm` and
/// `/var/lib/rupsd/wake.json`.
#[derive(Debug, Clone)]
pub struct WakeAlarm {
    alarm: PathBuf,
    wake_json: PathBuf,
}

impl WakeAlarm {
    pub fn new(alarm: PathBuf, wake_json: PathBuf) -> Self {
        Self { alarm, wake_json }
    }

    /// Read-only probe: the alarm file exists and the daemon may write it.
    /// Opens nothing for writing, so the alarm is never touched.
    pub fn check(&self) -> Result<(), String> {
        let shown = self.alarm.display();
        let m = std::fs::metadata(&self.alarm)
            .map_err(|e| format!("rtc wakealarm {shown} is not available: {e}"))?;
        if !m.is_file() {
            return Err(format!("rtc wakealarm {shown} is not a file"));
        }
        rustix::fs::access(&self.alarm, rustix::fs::Access::WRITE_OK)
            .map_err(|e| format!("rtc wakealarm {shown} is not writable by the daemon user: {e}"))
    }

    /// Arm the alarm `after` from now and persist `wake.json`.
    /// Returns `Ok(false)` without touching anything while `wake.json`
    /// exists (never re-arm).
    ///
    /// Kernel interface: writing `0` clears the alarm, then `+<secs>`
    /// sets it relative to the RTC. `now_epoch` is only for the caller's
    /// logging and is unused here.
    pub fn arm(&self, _now_epoch: u64, after: Duration, armed_at: &str) -> std::io::Result<bool> {
        if self.wake_json.try_exists().unwrap_or(true) {
            return Ok(false);
        }
        // wake.json first: a failed write means no alarm is armed.
        let body = format!("{{\"v\":1,\"armed_at\":\"{armed_at}\"}}");
        write_atomic(&self.wake_json, body.as_bytes())?;
        // sysfs: `0` clears, `+<secs>` sets relative to the RTC clock.
        // Separate writes, each its own command.
        write_file(&self.alarm, "0\n")?;
        write_file(&self.alarm, &format!("+{}\n", after.as_secs()))?;
        Ok(true)
    }

    /// Delete `wake.json` if present. Idempotent.
    pub fn clear_on_online(&self) -> std::io::Result<()> {
        match std::fs::remove_file(&self.wake_json) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

fn write_file(path: &Path, text: &str) -> std::io::Result<()> {
    let mut f = std::fs::OpenOptions::new().append(true).open(path)?;
    f.write_all(text.as_bytes())
}

/// Temp in the same dir, fsync, rename, fsync dir.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let tmp = path.with_extension("json.tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)?;
    std::fs::File::open(dir)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rupsd-wake-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn setup(name: &str) -> (WakeAlarm, PathBuf, PathBuf) {
        let d = tmp(name);
        let (a, w) = (d.join("wakealarm"), d.join("wake.json"));
        std::fs::write(&a, "").unwrap();
        (WakeAlarm::new(a.clone(), w.clone()), a, w)
    }

    const AT: &str = "2026-12-09T10:21:05Z";

    #[test]
    fn arm_writes_alarm_and_wake_json() {
        let (wa, alarm, wj) = setup("arm");
        assert!(wa.arm(1000, Duration::from_secs(600), AT).unwrap());
        assert_eq!(std::fs::read_to_string(&alarm).unwrap(), "0\n+600\n");
        assert_eq!(
            std::fs::read_to_string(&wj).unwrap(),
            r#"{"v":1,"armed_at":"2026-12-09T10:21:05Z"}"#
        );
        let v: serde_like::V = serde_like::parse(&std::fs::read_to_string(&wj).unwrap());
        assert_eq!(v.v, 1);
    }

    #[test]
    fn failed_wake_json_write_means_no_arm() {
        let d = tmp("nojson");
        let alarm = d.join("wakealarm");
        std::fs::write(&alarm, "").unwrap();
        let wa = WakeAlarm::new(alarm.clone(), d.join("missing-dir").join("wake.json"));
        assert!(wa.arm(1000, Duration::from_secs(600), AT).is_err());
        assert_eq!(std::fs::read_to_string(&alarm).unwrap(), "");
    }

    #[test]
    fn unreadable_wake_json_state_counts_as_present() {
        let d = tmp("tryexists");
        let alarm = d.join("wakealarm");
        std::fs::write(&alarm, "").unwrap();
        let blocker = d.join("file");
        std::fs::write(&blocker, "x").unwrap();
        let wa = WakeAlarm::new(alarm.clone(), blocker.join("wake.json"));
        assert!(!wa.arm(1000, Duration::from_secs(600), AT).unwrap());
        assert_eq!(std::fs::read_to_string(&alarm).unwrap(), "");
    }

    #[test]
    fn second_arm_while_wake_json_exists_does_nothing() {
        let (wa, alarm, wj) = setup("rearm");
        assert!(wa.arm(1000, Duration::from_secs(600), AT).unwrap());
        std::fs::write(&alarm, "").unwrap();
        let before = std::fs::read_to_string(&wj).unwrap();
        assert!(
            !wa.arm(5000, Duration::from_secs(60), "2030-01-01T00:00:00Z")
                .unwrap()
        );
        assert_eq!(std::fs::read_to_string(&alarm).unwrap(), "");
        assert_eq!(std::fs::read_to_string(&wj).unwrap(), before);
    }

    #[test]
    fn clear_deletes_and_is_idempotent() {
        let (wa, _alarm, wj) = setup("clear");
        wa.clear_on_online().unwrap();
        wa.arm(1, Duration::from_secs(60), AT).unwrap();
        assert!(wj.exists());
        wa.clear_on_online().unwrap();
        assert!(!wj.exists());
        wa.clear_on_online().unwrap();
        assert!(
            wa.arm(1, Duration::from_secs(60), AT).unwrap(),
            "re-armable"
        );
    }

    #[test]
    fn check_is_read_only_and_names_the_problem() {
        let (wa, alarm, _wj) = setup("check");
        std::fs::write(&alarm, "keep").unwrap();
        wa.check().unwrap();
        assert_eq!(std::fs::read_to_string(&alarm).unwrap(), "keep");
        let missing = WakeAlarm::new(alarm.with_file_name("nope"), alarm.with_file_name("w.json"));
        let e = missing.check().unwrap_err();
        assert!(e.contains("wakealarm") && e.contains("nope"), "{e}");
    }

    /// Minimal JSON shape check without a serde dependency.
    mod serde_like {
        pub struct V {
            pub v: u32,
        }
        pub fn parse(s: &str) -> V {
            assert!(s.starts_with(r#"{"v":1,"armed_at":""#) && s.ends_with("\"}"));
            V { v: 1 }
        }
    }
}
