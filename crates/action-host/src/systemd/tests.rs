use std::sync::{Arc, Mutex};

use super::*;

/// How the fake's job ends.
#[derive(Clone)]
enum Job {
    /// `JobRemoved` with this result, sent after the reply to `StartUnit`.
    After(&'static str),
    /// `JobRemoved` sent before `StartUnit` returns: a fast job.
    Before(&'static str),
    /// Never ends.
    Hang,
    /// `StartUnit` is refused by polkit.
    Denied,
}

/// A fake system bus: no connection is ever made.
struct Fake {
    props: Result<UnitProps, String>,
    job: Job,
    subs: Mutex<Vec<mpsc::UnboundedSender<JobRemoved>>>,
    calls: Mutex<Vec<String>>,
}

impl Fake {
    fn new(job: Job) -> Arc<Fake> {
        Arc::new(Fake {
            props: Ok(props("loaded", 5, 5)),
            job,
            subs: Mutex::new(Vec::new()),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn with(props: Result<UnitProps, String>) -> Arc<Fake> {
        Arc::new(Fake {
            props,
            job: Job::Hang,
            subs: Mutex::new(Vec::new()),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn signal(&self, job: &str, result: &str) {
        for s in self.subs.lock().unwrap().iter() {
            let _ = s.send(JobRemoved {
                job: job.to_owned(),
                unit: "x.service".to_owned(),
                result: result.to_owned(),
            });
        }
    }
}

fn props(load: &str, start_s: u64, stop_s: u64) -> UnitProps {
    let us = |s: u64| {
        if s == u64::MAX {
            USEC_INFINITY
        } else {
            s * 1_000_000
        }
    };
    UnitProps {
        load_state: load.to_owned(),
        timeout_start_usec: us(start_s),
        timeout_stop_usec: us(stop_s),
    }
}

const JOB: &str = "/org/freedesktop/systemd1/job/42";

impl Systemd for Arc<Fake> {
    fn job_removed(&self) -> BusFuture<'_, Result<mpsc::UnboundedReceiver<JobRemoved>, String>> {
        Box::pin(async {
            self.calls.lock().unwrap().push("subscribe".into());
            let (tx, rx) = mpsc::unbounded_channel();
            self.subs.lock().unwrap().push(tx);
            Ok(rx)
        })
    }
    fn start_unit<'a>(&'a self, unit: &'a str) -> BusFuture<'a, Result<String, StartError>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(format!("start {unit}"));
            if let Job::Denied = self.job {
                return Err(StartError::Denied(
                    "org.freedesktop.DBus.Error.AccessDenied: Access denied".into(),
                ));
            }
            // Someone else's job ends first: it must not be taken for ours.
            self.signal("/org/freedesktop/systemd1/job/41", "failed");
            match self.job {
                Job::Before(r) => self.signal(JOB, r),
                Job::After(r) => {
                    let me = self.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        me.signal(JOB, r);
                    });
                }
                Job::Hang | Job::Denied => {}
            }
            Ok(JOB.to_owned())
        })
    }
    fn unit_props<'a>(&'a self, unit: &'a str) -> BusFuture<'a, Result<UnitProps, String>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(format!("props {unit}"));
            self.props.clone()
        })
    }
}

const T: Duration = Duration::from_secs(10);

#[tokio::test]
async fn a_job_that_is_done_is_ok() {
    let f = Fake::new(Job::After("done"));
    let r = run_unit(&f, "h", "x.service", T).await.report;
    assert_eq!(r.result, HookResult::Ok, "{r:?}");
    assert_eq!(r.unit_result.as_deref(), Some("done"));
    assert_eq!(
        f.calls(),
        ["subscribe", "start x.service"],
        "subscribed first"
    );
}

#[tokio::test]
async fn every_other_job_result_is_failed_and_named() {
    for res in ["failed", "timeout", "canceled", "dependency", "skipped"] {
        let f = Fake::new(Job::After(res));
        let r = run_unit(&f, "h", "x.service", T).await.report;
        assert_eq!(r.result, HookResult::Failed, "{res}: {r:?}");
        assert_eq!(r.unit_result.as_deref(), Some(res));
        assert!(r.note.unwrap().contains(res));
    }
}

#[tokio::test]
async fn a_job_removed_before_the_start_reply_is_not_missed() {
    let f = Fake::new(Job::Before("done"));
    let r = run_unit(&f, "h", "x.service", T).await.report;
    assert_eq!(r.result, HookResult::Ok, "{r:?}");
}

#[tokio::test(start_paused = true)]
async fn a_job_past_the_timeout_is_timed_out_and_not_stopped() {
    let f = Fake::new(Job::Hang);
    let r = run_unit(&f, "h", "x.service", T).await.report;
    assert_eq!(r.result, HookResult::Timeout, "{r:?}");
    assert_eq!(r.unit_result, None);
    assert!(r.note.unwrap().contains("left to systemd"));
    assert_eq!(f.calls(), ["subscribe", "start x.service"], "no stop");
}

#[tokio::test]
async fn a_start_the_bus_refuses_is_failed() {
    struct Refuses;
    impl Systemd for Refuses {
        fn job_removed(
            &self,
        ) -> BusFuture<'_, Result<mpsc::UnboundedReceiver<JobRemoved>, String>> {
            Box::pin(async { Ok(mpsc::unbounded_channel().1) })
        }
        fn start_unit<'a>(&'a self, _: &'a str) -> BusFuture<'a, Result<String, StartError>> {
            Box::pin(async { Err(StartError::Other("No such unit".to_owned())) })
        }
        fn unit_props<'a>(&'a self, _: &'a str) -> BusFuture<'a, Result<UnitProps, String>> {
            Box::pin(async { Err("x".to_owned()) })
        }
    }
    let r = run_unit(&Refuses, "h", "x.service", T).await;
    assert_eq!(r.report.result, HookResult::Failed);
    assert!(r.report.note.unwrap().contains("No such unit"));
    assert_eq!(r.denied, None, "not a polkit refusal");
}

#[tokio::test]
async fn the_check_passes_a_loaded_allowed_unit_with_short_timeouts() {
    let f = Fake::with(Ok(props("loaded", 10, 10)));
    assert_eq!(check_unit(&f, "x.service", T).await, Ok(()));
    assert_eq!(f.calls(), ["props x.service"], "no polkit, no start");
    assert!(
        !f.calls()
            .iter()
            .any(|c| c.starts_with("start") || c == "subscribe"),
        "the check starts nothing: {:?}",
        f.calls()
    );
}

#[tokio::test]
async fn the_check_fails_a_unit_that_does_not_load() {
    for state in ["not-found", "masked", "error", "bad-setting"] {
        let f = Fake::with(Ok(props(state, 1, 1)));
        let e = check_unit(&f, "x.service", T).await.unwrap_err();
        assert!(e.contains(state) && e.contains("x.service"), "{e}");
    }
    let f = Fake::with(Err("bus gone".into()));
    let e = check_unit(&f, "x.service", T).await.unwrap_err();
    assert!(e.contains("bus gone"), "{e}");
}

#[tokio::test]
async fn a_start_polkit_refuses_is_a_failed_run_that_names_the_rule() {
    let f = Fake::new(Job::Denied);
    let r = run_unit(&f, "stop-vms", "x.service", T).await;
    assert_eq!(r.report.result, HookResult::Failed);
    let why = r.denied.expect("told apart from other failures");
    for want in [
        "polkit",
        "AccessDenied",
        "rupsd hook scaffold stop-vms",
        "rupsd hook test stop-vms --yes",
    ] {
        assert!(why.contains(want), "{want}: {why}");
    }
    assert_eq!(r.report.note.as_deref(), Some(why.as_str()));
}

#[tokio::test]
async fn the_check_fails_timeouts_above_the_hook_timeout_and_infinity() {
    for (start, stop, key) in [
        (11, 5, "TimeoutStartSec=11s"),
        (5, 11, "TimeoutStopSec=11s"),
        (u64::MAX, 5, "TimeoutStartSec=infinity"),
        (5, u64::MAX, "TimeoutStopSec=infinity"),
    ] {
        let f = Fake::with(Ok(props("loaded", start, stop)));
        let e = check_unit(&f, "x.service", T).await.unwrap_err();
        assert!(e.contains(key) && e.contains("10s"), "{key}: {e}");
    }
}

#[test]
fn unit_names_are_plain_services() {
    for ok in [
        "stop-vms.service",
        "a.service",
        "x:y_z.b-c.service",
        "A9.service",
    ] {
        assert!(valid_unit_name(ok), "{ok}");
    }
    let long = format!("{}.service", "x".repeat(250));
    for bad in [
        "",
        ".service",
        "stop-vms",
        "stop-vms.timer",
        "vm@1.service",
        "vm@.service",
        "../x.service",
        "a b.service",
        "x.service ",
        "ä.service",
        "-x.service",
        "--force.service",
        "a..b.service",
        long.as_str(),
    ] {
        assert!(!valid_unit_name(bad), "{bad:?}");
    }
}

#[test]
fn a_refusal_is_told_apart_by_the_error_name() {
    for name in [
        "org.freedesktop.DBus.Error.AccessDenied",
        "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired",
        "org.freedesktop.PolicyKit1.Error.Failed",
        "org.freedesktop.PolicyKit1.Error.NotAuthorized",
    ] {
        assert!(is_denial(name), "{name}");
    }
    for name in [
        "org.freedesktop.systemd1.NoSuchUnit",
        "org.freedesktop.systemd1.UnitMasked",
        "org.freedesktop.DBus.Error.ServiceUnknown",
        "org.freedesktop.DBus.Error.NoReply",
        "",
    ] {
        assert!(!is_denial(name), "{name}");
    }
}

#[tokio::test]
async fn a_refusal_hint_names_polkit_and_the_other_policies() {
    let f = Fake::new(Job::Denied);
    let why = run_unit(&f, "h", "x.service", T).await.denied.unwrap();
    for want in ["polkit", "D-Bus", "SELinux"] {
        assert!(why.contains(want), "{want}: {why}");
    }
}

#[tokio::test]
async fn a_start_that_was_accepted_says_so_whatever_the_job_did() {
    for (job, started) in [
        (Job::After("done"), true),
        (Job::After("failed"), true),
        (Job::Denied, false),
    ] {
        let f = Fake::new(job);
        assert_eq!(run_unit(&f, "h", "x.service", T).await.started, started);
    }
}

#[tokio::test(start_paused = true)]
async fn a_start_accepted_then_timed_out_was_started() {
    let f = Fake::new(Job::Hang);
    let r = run_unit(&f, "h", "x.service", T).await;
    assert_eq!(r.report.result, HookResult::Timeout);
    assert!(r.started);
}

/// zbus reports a reply whose name it knows (`AccessDenied`,
/// `InteractiveAuthorizationRequired`) as `Error::FDO`, not as
/// `MethodError`. systemd answers an unauthorised `StartUnit` with
/// `InteractiveAuthorizationRequired` (seen on a real host), so both
/// shapes must count as a refusal.
#[test]
fn a_refusal_reported_as_a_known_fdo_error_is_a_refusal() {
    use zbus::fdo;
    for e in [
        fdo::Error::InteractiveAuthorizationRequired("Interactive authentication required.".into()),
        fdo::Error::AccessDenied("no".into()),
    ] {
        let got = start_error(zbus::Error::FDO(Box::new(e)));
        assert!(matches!(got, StartError::Denied(_)), "{got:?}");
    }
    let got = start_error(zbus::Error::FDO(Box::new(fdo::Error::NoReply("x".into()))));
    assert!(matches!(got, StartError::Other(_)), "{got:?}");
}
