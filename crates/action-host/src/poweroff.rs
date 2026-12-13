//! The `poweroff` action.
use crate::logind::{Logind, LogindAnswer};
use crate::wake::WakeAlarm;
use core::time::Duration;
use rupsd_types::{Action, ActionError, BootTime, CheckResult, Rfc3339, Stage};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// Failed `PowerOff` attempts before the fallback runs.
const LOGIND_ATTEMPTS: u32 = 3;
const HOST_STOP_GRACE: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// Called with the new attempt number BEFORE each attempt, so the
/// caller can persist `attempts + 1`.
pub type AttemptHook = Box<
    dyn Fn(u32) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync,
>;

/// Called after an attempt failed: the attempt number, the error, and
/// what follows (`"retry"` or `"fallback"`), so the caller can publish
/// `action_attempt_failed`.
pub type FailureHook = Box<dyn Fn(u32, &str, &str) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Logind,
    Command,
}

/// What `execute` returned. Live never returns: it cycles until the
/// process dies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    /// Dry-run: nothing was called.
    DryRun,
}

/// `actions.poweroff.*`. The default is dry-run.
#[derive(Debug, Clone)]
pub struct PowerOffConfig {
    pub enabled: bool,
    pub backend: Backend,
    /// argv for the `command` backend and the fallback.
    pub command: Option<Vec<String>>,
    /// Use `systemctl poweroff --no-block` as fallback when no command
    /// is set. Off by default in the library (absent in Docker): the
    /// binary sets it from runtime detection (settings.md, actions.poweroff.command)
    /// and `explain` shows the result.
    pub systemctl_fallback: bool,
    /// Absolute path of systemctl, never resolved through `PATH`.
    pub systemctl_path: PathBuf,
    /// Time the host needs to stop; an attempt that reported success
    /// counts as failed if the process lives this + 30 s later.
    pub host_stop_time: Duration,
    pub attempt_timeout: Duration,
    /// First retry delay; doubles up to 60 s.
    pub retry_base: Duration,
    /// Attempts already persisted for this commit (resume).
    pub attempts_done: u32,
}

impl Default for PowerOffConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            backend: Backend::Logind,
            command: None,
            systemctl_fallback: false,
            systemctl_path: PathBuf::from("/usr/bin/systemctl"),
            host_stop_time: Duration::from_secs(60),
            attempt_timeout: Duration::from_secs(15),
            retry_base: Duration::from_secs(1),
            attempts_done: 0,
        }
    }
}

/// The host power-off action.
pub struct PowerOffAction<L: Logind> {
    cfg: PowerOffConfig,
    logind: L,
    hook: AttemptHook,
    on_failure: Option<FailureHook>,
    live: AtomicBool,
    attempts: AtomicU32,
    wake: Option<(WakeAlarm, Duration)>,
}

impl<L: Logind> std::fmt::Debug for PowerOffAction<L> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PowerOffAction")
            .field("cfg", &self.cfg)
            .field("live", &self.live)
            .finish_non_exhaustive()
    }
}

enum Step {
    Logind,
    Command(Vec<String>),
}

impl<L: Logind> PowerOffAction<L> {
    pub fn new(cfg: PowerOffConfig, logind: L, hook: AttemptHook) -> Self {
        Self {
            live: AtomicBool::new(false),
            attempts: AtomicU32::new(cfg.attempts_done),
            cfg,
            logind,
            hook,
            on_failure: None,
            wake: None,
        }
    }

    /// Report each failed attempt (see [`FailureHook`]).
    #[must_use]
    pub fn with_failure_hook(mut self, hook: FailureHook) -> Self {
        self.on_failure = Some(hook);
        self
    }

    /// What follows failed attempt `n`: the fallback when the next
    /// attempt is the one that switches to it, else a retry.
    fn next_after(&self, n: u32) -> &'static str {
        let to_fallback = self.cfg.backend == Backend::Logind
            && n % (LOGIND_ATTEMPTS + 1) == LOGIND_ATTEMPTS
            && self.fallback().is_some();
        if to_fallback { "fallback" } else { "retry" }
    }

    fn failed(&self, n: u32, error: &str) {
        if let Some(h) = &self.on_failure {
            h(n, error, self.next_after(n));
        }
    }

    /// Opt in to `wake_after`: arm the RTC alarm before the first live
    /// attempt (never in dry-run, never while `wake.json` exists).
    #[must_use]
    pub fn with_wake(mut self, alarm: WakeAlarm, after: Duration) -> Self {
        self.wake = Some((alarm, after));
        self
    }

    /// Runner mode. Starts in dry-run; the caller sets it live only after
    /// the first passing check. Never live while `enabled` is false.
    pub fn set_live(&self, live: bool) {
        self.live.store(live && self.cfg.enabled, Ordering::SeqCst);
    }

    fn fallback(&self) -> Option<Vec<String>> {
        self.cfg.command.clone().or_else(|| {
            self.cfg.systemctl_fallback.then(|| {
                vec![
                    self.cfg.systemctl_path.display().to_string(),
                    "poweroff".into(),
                    "--no-block".into(),
                ]
            })
        })
    }

    /// The backend for attempt `n` (1-based), chosen from the count so a
    /// crash mid-attempt still moves on. Cycles after the fallback.
    fn step(&self, n: u32) -> Result<Step, String> {
        match self.cfg.backend {
            Backend::Command => self
                .cfg
                .command
                .clone()
                .map(Step::Command)
                .ok_or_else(|| "backend command but no command configured".to_string()),
            Backend::Logind => {
                if (n - 1) % (LOGIND_ATTEMPTS + 1) < LOGIND_ATTEMPTS {
                    return Ok(Step::Logind);
                }
                Ok(self.fallback().map_or(Step::Logind, Step::Command))
            }
        }
    }

    async fn attempt(&self, step: Step) -> Result<(), String> {
        let work = async {
            match step {
                Step::Logind => self.logind.power_off().await,
                Step::Command(argv) => run_command(&argv).await,
            }
        };
        match tokio::time::timeout(self.cfg.attempt_timeout, work).await {
            Ok(r) => r,
            Err(_) => Err(format!("timed out after {:?}", self.cfg.attempt_timeout)),
        }
    }

    /// Dry-run: log and return. Live: attempt, retrying with backoff and
    /// cycling through the fallback; an attempt that reported success
    /// counts as failed after `host_stop_time` + 30 s, and the chain
    /// continues.
    ///
    /// The deadline is ignored for the power_off stage: it cycles until
    /// the process dies.
    pub async fn execute(&self, _deadline: BootTime) -> Result<RunOutcome, ActionError> {
        if !self.live.load(Ordering::SeqCst) {
            tracing::info!("poweroff: dry-run, would power off the host");
            return Ok(RunOutcome::DryRun);
        }
        if let Some((alarm, after)) = &self.wake {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            match alarm.arm(now, *after, &now_rfc3339()) {
                Ok(true) => {
                    tracing::warn!(after = ?after, wake_at = %rfc3339_at(now + after.as_secs()), "wake alarm armed")
                }
                Ok(false) => tracing::info!("wake.json exists, not re-arming"),
                Err(e) => tracing::error!(error = %e, "arming the wake alarm failed"),
            }
        }
        let mut backoff = self.cfg.retry_base;
        loop {
            let n = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
            (self.hook)(n).await;
            let res = match self.step(n) {
                Ok(step) => self.attempt(step).await,
                Err(e) => Err(e),
            };
            match res {
                Ok(()) => {
                    tracing::warn!(
                        attempt = n,
                        "poweroff reported success, waiting for the host"
                    );
                    tokio::time::sleep(self.cfg.host_stop_time + HOST_STOP_GRACE).await;
                    tracing::error!(attempt = n, "host still running after host_stop_time");
                    self.failed(n, "host still running after host_stop_time");
                    backoff = self.cfg.retry_base;
                }
                Err(e) => {
                    tracing::error!(attempt = n, error = %e, "poweroff attempt failed");
                    self.failed(n, &e);
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
            }
        }
    }

    async fn check_inner(&self) -> Result<String, String> {
        let mut detail = self.check_backend().await?;
        if let Some((alarm, _)) = &self.wake {
            alarm.check()?;
            detail.push_str("; rtc wakealarm writable");
        }
        Ok(detail)
    }

    async fn check_backend(&self) -> Result<String, String> {
        let main = match self.cfg.backend {
            Backend::Logind => {
                let ans =
                    tokio::time::timeout(self.cfg.attempt_timeout, self.logind.can_power_off())
                        .await
                        .unwrap_or_else(|_| {
                            LogindAnswer::Error(format!(
                                "timed out after {:?}",
                                self.cfg.attempt_timeout
                            ))
                        });
                match ans {
                    LogindAnswer::Yes => "logind CanPowerOff yes".to_string(),
                    LogindAnswer::No => {
                        return Err("logind CanPowerOff is no: a polkit rule must allow \
                             org.freedesktop.login1.power-off for the rupsd user"
                            .into());
                    }
                    LogindAnswer::Challenge => {
                        return Err("logind CanPowerOff is challenge: interactive \
                             authentication is not allowed; add a polkit rule for \
                             org.freedesktop.login1.power-off"
                            .into());
                    }
                    LogindAnswer::Na => {
                        return Err("logind CanPowerOff is na: the host cannot power off".into());
                    }
                    LogindAnswer::Inhibited => {
                        return Err(
                            "logind CanPowerOff is inhibited: an inhibitor lock is held".into()
                        );
                    }
                    LogindAnswer::Error(e) => {
                        return Err(format!("logind CanPowerOff failed: {e}"));
                    }
                }
            }
            Backend::Command => match &self.cfg.command {
                Some(argv) => {
                    check_argv(argv)?;
                    "command executable".to_string()
                }
                None => return Err("backend command but no command configured".into()),
            },
        };
        if self.cfg.backend == Backend::Logind {
            match self.fallback() {
                Some(argv) => {
                    check_argv(&argv).map_err(|e| format!("fallback: {e}"))?;
                    return Ok(format!("{main}; fallback: {}", argv[0]));
                }
                None => return Ok(format!("{main}; fallback: none")),
            }
        }
        Ok(main)
    }
}

impl<L: Logind> Action for PowerOffAction<L> {
    fn name(&self) -> &str {
        "poweroff"
    }

    fn stage(&self) -> Stage {
        Stage::PowerOff
    }

    async fn check(&self) -> CheckResult {
        let (ok, detail) = match self.check_inner().await {
            Ok(d) => (true, d),
            Err(d) => (false, d),
        };
        CheckResult {
            ok,
            detail,
            checked_at: Rfc3339(now_rfc3339()),
        }
    }

    async fn run(&self, deadline: BootTime) -> Result<(), ActionError> {
        self.execute(deadline).await.map(|_| ())
    }
}

fn check_argv(argv: &[String]) -> Result<(), String> {
    let first = argv.first().ok_or("empty command")?;
    let p = Path::new(first);
    if !p.is_absolute() {
        return Err(format!("argv[0] {first:?} is not absolute"));
    }
    match std::fs::metadata(p) {
        Ok(m) if m.is_file() => {}
        Ok(_) => return Err(format!("{first} is not an executable file")),
        Err(e) => return Err(format!("{first} is not an executable file: {e}")),
    }
    rustix::fs::access(p, rustix::fs::Access::EXEC_OK)
        .map_err(|e| format!("{first} is not executable by the daemon user: {e}"))
}

/// The child must not inherit the daemon's sd_notify identity.
fn command_for(prog: &str, args: &[String]) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(prog);
    cmd.args(args)
        .env_remove("NOTIFY_SOCKET")
        .env_remove("WATCHDOG_USEC")
        .env_remove("WATCHDOG_PID")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    cmd
}

async fn run_command(argv: &[String]) -> Result<(), String> {
    let (prog, args) = argv.split_first().ok_or("empty command")?;
    let status = command_for(prog, args)
        .status()
        .await
        .map_err(|e| format!("spawn {prog}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{prog} exited with {status}"))
    }
}

/// UTC wall clock as RFC 3339 (seconds).
fn now_rfc3339() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    rfc3339_at(secs)
}

fn rfc3339_at(secs: u64) -> String {
    let (days, rem) = ((secs / 86400) as i64, secs % 86400);
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Logind, LogindAnswer};
    use core::time::Duration;
    use rupsd_types::{Action, BootTime};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};

    #[test]
    fn command_child_does_not_inherit_supervisor_notify_vars() {
        let cmd = command_for("/bin/true", &[]);
        let envs: Vec<_> = cmd.as_std().get_envs().collect();
        for key in ["NOTIFY_SOCKET", "WATCHDOG_USEC", "WATCHDOG_PID"] {
            assert!(
                envs.iter()
                    .any(|(k, v)| *k == std::ffi::OsStr::new(key) && v.is_none()),
                "{key} not removed"
            );
        }
    }

    struct Fake {
        answer: LogindAnswer,
        calls: AtomicU32,
        fail_first: u32,
        hang: bool,
        hang_check: bool,
    }
    impl Fake {
        fn raw(answer: LogindAnswer) -> Self {
            Self {
                answer,
                calls: AtomicU32::new(0),
                fail_first: 0,
                hang: false,
                hang_check: false,
            }
        }
        fn new(answer: LogindAnswer) -> Arc<Self> {
            Arc::new(Self::raw(answer))
        }
        fn failing(n: u32) -> Arc<Self> {
            Arc::new(Self {
                fail_first: n,
                ..Self::raw(LogindAnswer::Yes)
            })
        }
        fn hanging() -> Arc<Self> {
            Arc::new(Self {
                hang: true,
                ..Self::raw(LogindAnswer::Yes)
            })
        }
        fn hanging_check() -> Arc<Self> {
            Arc::new(Self {
                hang_check: true,
                ..Self::raw(LogindAnswer::Yes)
            })
        }
        fn calls(&self) -> u32 {
            self.calls.load(Ordering::SeqCst)
        }
    }
    impl Logind for Arc<Fake> {
        async fn can_power_off(&self) -> LogindAnswer {
            if self.hang_check {
                std::future::pending::<()>().await;
            }
            self.answer.clone()
        }
        async fn power_off(&self) -> Result<(), String> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if self.hang {
                std::future::pending::<()>().await;
            }
            if n <= self.fail_first {
                Err("denied".into())
            } else {
                Ok(())
            }
        }
    }

    type Act = PowerOffAction<Arc<Fake>>;

    fn deadline() -> BootTime {
        BootTime(Duration::from_secs(1000))
    }

    fn nop() -> AttemptHook {
        Box::new(|_| Box::pin(async {}))
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rupsd-ah-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn script(dir: &Path, name: &str, body: &str, mode: u32) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        p
    }

    fn cfg(enabled: bool) -> PowerOffConfig {
        PowerOffConfig {
            enabled,
            attempt_timeout: Duration::from_secs(5),
            retry_base: Duration::from_millis(1),
            ..PowerOffConfig::default()
        }
    }

    fn cmd_cfg(argv: Vec<String>) -> PowerOffConfig {
        PowerOffConfig {
            backend: Backend::Command,
            command: Some(argv),
            ..cfg(true)
        }
    }

    fn live(c: PowerOffConfig, f: Arc<Fake>, hook: AttemptHook) -> Act {
        let a = PowerOffAction::new(c, f, hook);
        a.set_live(true);
        a
    }

    /// Drive `execute` for `secs` of (paused) time; live it never returns.
    async fn drive(a: &Act, secs: u64) {
        let r = tokio::time::timeout(Duration::from_secs(secs), a.execute(deadline())).await;
        assert!(r.is_err(), "live execute must keep going");
    }

    /// Run `execute` in the background (real time) until `done` holds.
    async fn until(a: Arc<Act>, done: impl Fn() -> bool) {
        let h = tokio::spawn({
            let a = a.clone();
            async move { a.execute(deadline()).await }
        });
        // A deadline, not a count of sleeps: a busy machine can take
        // seconds for the real work behind `done`.
        let end = std::time::Instant::now() + Duration::from_secs(30);
        while !done() && std::time::Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        h.abort();
        assert!(done(), "condition not reached");
    }

    fn hook_log() -> (Arc<Mutex<Vec<String>>>, AttemptHook) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let l = log.clone();
        (
            log,
            Box::new(move |n| {
                let l = l.clone();
                Box::pin(async move { l.lock().unwrap().push(format!("hook{n}")) })
            }),
        )
    }

    #[test]
    fn default_config_is_dry_run() {
        assert!(!PowerOffConfig::default().enabled);
    }

    #[tokio::test]
    async fn dry_run_never_calls_power_off() {
        let f = Fake::new(LogindAnswer::Yes);
        let a = PowerOffAction::new(cfg(false), f.clone(), nop());
        assert_eq!(a.execute(deadline()).await.unwrap(), RunOutcome::DryRun);
        assert!(a.run(deadline()).await.is_ok());
        assert_eq!(f.calls(), 0);
    }

    #[tokio::test]
    async fn enabled_but_no_check_passed_is_dry_run() {
        let f = Fake::new(LogindAnswer::Yes);
        let a = PowerOffAction::new(cfg(true), f.clone(), nop());
        assert_eq!(a.execute(deadline()).await.unwrap(), RunOutcome::DryRun);
        assert_eq!(f.calls(), 0);
    }

    #[tokio::test]
    async fn set_live_cannot_override_disabled() {
        let f = Fake::new(LogindAnswer::Yes);
        let a = PowerOffAction::new(cfg(false), f.clone(), nop());
        a.set_live(true);
        assert_eq!(a.execute(deadline()).await.unwrap(), RunOutcome::DryRun);
        assert_eq!(f.calls(), 0);
    }

    #[tokio::test]
    async fn dry_run_never_runs_the_command_either() {
        let d = tmp("dry-cmd");
        let marker = d.join("m");
        let s = script(&d, "c.sh", &format!("touch {}", marker.display()), 0o755);
        let a = PowerOffAction::new(
            cmd_cfg(vec![s.display().to_string()]),
            Fake::new(LogindAnswer::Yes),
            nop(),
        );
        a.execute(deadline()).await.unwrap();
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn check_passes_only_on_yes_and_each_failure_has_its_own_message() {
        let a = PowerOffAction::new(cfg(true), Fake::new(LogindAnswer::Yes), nop());
        assert!(a.check().await.ok);
        let mut seen = std::collections::BTreeSet::new();
        for (ans, word) in [
            (LogindAnswer::No, "polkit"),
            (LogindAnswer::Challenge, "interactive"),
            (LogindAnswer::Na, "cannot power off"),
            (LogindAnswer::Inhibited, "inhibitor lock"),
            (LogindAnswer::Error("bus gone".into()), "bus gone"),
        ] {
            let a = PowerOffAction::new(cfg(true), Fake::new(ans), nop());
            let r = a.check().await;
            assert!(!r.ok, "{word}");
            assert!(r.detail.contains(word), "{word}: {}", r.detail);
            assert!(seen.insert(r.detail), "messages are distinct");
        }
        let a = PowerOffAction::new(cfg(true), Fake::new(LogindAnswer::Challenge), nop());
        assert!(a.check().await.detail.contains("polkit"));
    }

    #[tokio::test(start_paused = true)]
    async fn hanging_can_power_off_times_out_as_error() {
        let mut c = cfg(true);
        c.attempt_timeout = Duration::from_secs(2);
        let a = PowerOffAction::new(c, Fake::hanging_check(), nop());
        let r = a.check().await;
        assert!(!r.ok && r.detail.contains("timed out"), "{}", r.detail);
    }

    #[tokio::test(start_paused = true)]
    async fn live_calls_power_off_once_per_attempt_and_retries() {
        let f = Fake::failing(2);
        let (log, hook) = hook_log();
        let a = live(cfg(true), f.clone(), hook);
        drive(&a, 80).await;
        assert_eq!(f.calls(), 3);
        assert_eq!(*log.lock().unwrap(), ["hook1", "hook2", "hook3"]);
    }

    #[tokio::test(start_paused = true)]
    async fn done_is_not_final_until_host_stop_time_plus_30_s() {
        let f = Fake::new(LogindAnswer::Yes);
        let a = live(cfg(true), f.clone(), nop());
        drive(&a, 89).await;
        assert_eq!(f.calls(), 1, "still waiting for the host to stop");
        let f = Fake::new(LogindAnswer::Yes);
        let a = live(cfg(true), f.clone(), nop());
        drive(&a, 91).await;
        assert_eq!(f.calls(), 2, "counted as failed, chain continues");
    }

    #[tokio::test(start_paused = true)]
    async fn failure_hook_reports_each_failed_attempt_and_what_follows() {
        let f = Fake::failing(3);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        let mut c = cfg(true);
        c.systemctl_fallback = true;
        let a = live(c, f, nop()).with_failure_hook(Box::new(move |n, err, next| {
            s.lock()
                .unwrap()
                .push((n, err.to_string(), next.to_string()));
        }));
        drive(&a, 3).await;
        let got = seen.lock().unwrap().clone();
        assert_eq!(got[0], (1, "denied".into(), "retry".into()));
        assert_eq!(got[1], (2, "denied".into(), "retry".into()));
        assert_eq!(got[2], (3, "denied".into(), "fallback".into()));
    }

    #[tokio::test(start_paused = true)]
    async fn hook_runs_before_each_attempt() {
        let f = Fake::new(LogindAnswer::Yes);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (s, f2) = (seen.clone(), f.clone());
        let a = live(
            cfg(true),
            f,
            Box::new(move |n| {
                let (s, f2) = (s.clone(), f2.clone());
                Box::pin(async move { s.lock().unwrap().push((n, f2.calls())) })
            }),
        );
        drive(&a, 1).await;
        assert_eq!(*seen.lock().unwrap(), [(1, 0)]);
    }

    #[tokio::test(start_paused = true)]
    async fn resumed_attempts_continue_the_count() {
        let (log, hook) = hook_log();
        let mut c = cfg(true);
        c.attempts_done = 4;
        let a = live(c, Fake::new(LogindAnswer::Yes), hook);
        drive(&a, 1).await;
        assert_eq!(*log.lock().unwrap(), ["hook5"]);
    }

    #[tokio::test]
    async fn fallback_command_runs_once_after_three_failures() {
        let d = tmp("fallback");
        let marker = d.join("count");
        let s = script(
            &d,
            "fb.sh",
            &format!("echo x >> {}", marker.display()),
            0o755,
        );
        let f = Fake::failing(u32::MAX);
        let mut c = cfg(true);
        c.command = Some(vec![s.display().to_string()]);
        let a = Arc::new(live(c, f.clone(), nop()));
        // `>>` creates the file before the line is in it: wait for the line.
        until(a, || {
            std::fs::read_to_string(&marker).is_ok_and(|s| s.ends_with('\n'))
        })
        .await;
        assert_eq!(f.calls(), 3);
        assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 1);
    }

    #[tokio::test]
    async fn command_backend_runs_the_script() {
        let d = tmp("cmd");
        let marker = d.join("m");
        let s = script(&d, "c.sh", &format!("touch {}", marker.display()), 0o755);
        let f = Fake::new(LogindAnswer::Yes);
        let a = Arc::new(live(
            cmd_cfg(vec![s.display().to_string()]),
            f.clone(),
            nop(),
        ));
        until(a, || marker.exists()).await;
        assert_eq!(f.calls(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn attempt_timeout_is_enforced() {
        let f = Fake::hanging();
        let mut c = cfg(true);
        c.attempt_timeout = Duration::from_secs(2);
        let a = live(c, f.clone(), nop());
        drive(&a, 10).await;
        assert!(
            f.calls() >= 2,
            "each hang was cut at the timeout: {}",
            f.calls()
        );
    }

    #[tokio::test]
    async fn command_check_rejects_relative_and_non_executable() {
        let d = tmp("check");
        let ok = script(&d, "ok.sh", "true", 0o755);
        let noexec = script(&d, "no.sh", "true", 0o644);
        let mk =
            |p: String| PowerOffAction::new(cmd_cfg(vec![p]), Fake::new(LogindAnswer::Yes), nop());
        assert!(mk(ok.display().to_string()).check().await.ok);
        let r = mk("poweroff".into()).check().await;
        assert!(!r.ok && r.detail.contains("absolute"), "{}", r.detail);
        let r = mk(noexec.display().to_string()).check().await;
        assert!(!r.ok && r.detail.contains("executable"), "{}", r.detail);
        assert!(!mk(d.join("missing").display().to_string()).check().await.ok);
        assert!(!mk(d.display().to_string()).check().await.ok, "a directory");
        let mut c = cfg(true);
        c.backend = Backend::Command;
        let r = PowerOffAction::new(c, Fake::new(LogindAnswer::Yes), nop())
            .check()
            .await;
        assert!(!r.ok && r.detail.contains("no command"));
    }

    #[tokio::test]
    async fn logind_check_also_checks_the_fallback() {
        let mut c = cfg(true);
        c.command = Some(vec!["relative".into()]);
        let a = PowerOffAction::new(c, Fake::new(LogindAnswer::Yes), nop());
        let r = a.check().await;
        assert!(!r.ok && r.detail.contains("fallback"), "{}", r.detail);
        let a = PowerOffAction::new(cfg(true), Fake::new(LogindAnswer::Yes), nop());
        assert!(a.check().await.detail.contains("fallback: none"));
    }

    #[tokio::test]
    async fn systemctl_fallback_uses_the_injected_absolute_path() {
        let d = tmp("systemctl");
        let stand_in = script(&d, "systemctl", "true", 0o755);
        let mut c = cfg(true);
        c.systemctl_fallback = true;
        c.systemctl_path = stand_in.clone();
        let r = PowerOffAction::new(c, Fake::new(LogindAnswer::Yes), nop())
            .check()
            .await;
        assert!(r.ok, "{}", r.detail);
        assert!(r.detail.contains(&stand_in.display().to_string()));
        assert!(PowerOffConfig::default().systemctl_path.is_absolute());
        assert!(!PowerOffConfig::default().systemctl_fallback);
        let mut c = cfg(true);
        c.systemctl_fallback = true;
        c.systemctl_path = d.join("absent");
        let r = PowerOffAction::new(c, Fake::new(LogindAnswer::Yes), nop())
            .check()
            .await;
        assert!(!r.ok && r.detail.contains("fallback"));
    }

    fn wake_paths(name: &str) -> (WakeAlarm, PathBuf, PathBuf) {
        let d = tmp(name);
        let (a, w) = (d.join("wakealarm"), d.join("wake.json"));
        std::fs::write(&a, "").unwrap();
        (WakeAlarm::new(a.clone(), w.clone()), a, w)
    }

    #[tokio::test(start_paused = true)]
    async fn live_arms_once_before_the_first_attempt() {
        let (wa, alarm, wj) = wake_paths("live-arm");
        let f = Fake::failing(2);
        let a = PowerOffAction::new(cfg(true), f.clone(), nop())
            .with_wake(wa, Duration::from_secs(600));
        a.set_live(true);
        drive(&a, 80).await;
        assert_eq!(f.calls(), 3);
        assert!(wj.exists());
        assert_ne!(std::fs::read_to_string(&alarm).unwrap(), "");
    }

    #[tokio::test]
    async fn dry_run_never_arms() {
        let (wa, alarm, wj) = wake_paths("dry-arm");
        let a = PowerOffAction::new(cfg(true), Fake::new(LogindAnswer::Yes), nop())
            .with_wake(wa, Duration::from_secs(600));
        assert_eq!(a.execute(deadline()).await.unwrap(), RunOutcome::DryRun);
        assert!(!wj.exists());
        assert_eq!(std::fs::read_to_string(&alarm).unwrap(), "");
    }

    #[tokio::test]
    async fn live_does_not_rearm_while_wake_json_exists() {
        let (wa, alarm, wj) = wake_paths("no-rearm");
        std::fs::write(&wj, "old").unwrap();
        let a = PowerOffAction::new(cfg(true), Fake::new(LogindAnswer::Yes), nop())
            .with_wake(wa, Duration::from_secs(600));
        a.set_live(true);
        let _ = tokio::time::timeout(Duration::from_millis(50), a.execute(deadline())).await;
        assert_eq!(std::fs::read_to_string(&wj).unwrap(), "old");
        assert_eq!(std::fs::read_to_string(&alarm).unwrap(), "");
    }

    #[tokio::test]
    async fn check_fails_on_missing_alarm_only_when_wake_after_is_set() {
        let d = tmp("wake-check");
        let wa = WakeAlarm::new(d.join("absent"), d.join("wake.json"));
        let a = PowerOffAction::new(cfg(true), Fake::new(LogindAnswer::Yes), nop())
            .with_wake(wa, Duration::from_secs(600));
        let r = a.check().await;
        assert!(!r.ok && r.detail.contains("wakealarm"), "{}", r.detail);
        let a = PowerOffAction::new(cfg(true), Fake::new(LogindAnswer::Yes), nop());
        assert!(a.check().await.ok, "unset: no RTC requirement");
        let (wa, _, _) = wake_paths("wake-check-ok");
        let a = PowerOffAction::new(cfg(true), Fake::new(LogindAnswer::Yes), nop())
            .with_wake(wa, Duration::from_secs(600));
        assert!(a.check().await.ok);
    }

    #[test]
    fn name_and_stage() {
        let a = PowerOffAction::new(cfg(false), Fake::new(LogindAnswer::Yes), nop());
        assert_eq!(a.name(), "poweroff");
        assert_eq!(a.stage(), rupsd_types::Stage::PowerOff);
    }
}
