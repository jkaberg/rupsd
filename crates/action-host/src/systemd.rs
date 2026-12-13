//! The `unit` hook backend: start a systemd unit
//! on the system bus and wait for its job. The daemon can start the
//! unit, never stop it. The real bus code is compiled but never run in
//! tests; they use fakes of [`Systemd`].
use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant};

use rupsd_types::{HookReport, HookResult};
use tokio::sync::mpsc;
use zbus::{Connection, MatchRule, OwnedObjectPath, OwnedVariant};

const DEST: &str = "org.freedesktop.systemd1";
const PATH: &str = "/org/freedesktop/systemd1";
const MANAGER: &str = "org.freedesktop.systemd1.Manager";
const UNIT: &str = "org.freedesktop.systemd1.Unit";
const SERVICE: &str = "org.freedesktop.systemd1.Service";
const PROPS: &str = "org.freedesktop.DBus.Properties";

/// systemd's "infinity" for a `usec` property.
pub const USEC_INFINITY: u64 = u64::MAX;

/// A boxed future: the trait is used as `dyn`.
pub type BusFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// `JobRemoved(id, job, unit, result)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRemoved {
    pub job: String,
    pub unit: String,
    pub result: String,
}

/// What the check reads of a unit, without starting it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitProps {
    /// `loaded`, `not-found`, `masked`, `error`, `bad-setting`.
    pub load_state: String,
    pub timeout_start_usec: u64,
    pub timeout_stop_usec: u64,
}

/// Why `StartUnit` failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartError {
    /// systemd refused the caller: polkit said no (`AccessDenied`,
    /// `InteractiveAuthorizationRequired`, or another polkit error).
    Denied(String),
    /// Anything else: the bus, a bad unit.
    Other(String),
}

/// One run of a unit: the report, and the reason when polkit refused the
/// start (which no check can see beforehand).
#[derive(Debug, Clone, PartialEq)]
pub struct UnitRun {
    pub report: HookReport,
    pub denied: Option<String>,
    /// systemd accepted the start (a job was queued), whatever the job
    /// did after: the polkit rule is proven.
    pub started: bool,
}

/// The calls the `unit` backend needs of the system bus.
pub trait Systemd: Send + Sync + 'static {
    /// Subscribe to `JobRemoved`; signals after this returns arrive on
    /// the receiver until it is dropped.
    fn job_removed(&self) -> BusFuture<'_, Result<mpsc::UnboundedReceiver<JobRemoved>, String>>;
    /// `StartUnit(unit, "fail")`: the job's object path.
    fn start_unit<'a>(&'a self, unit: &'a str) -> BusFuture<'a, Result<String, StartError>>;
    /// `LoadUnit` and the unit's load state and timeouts. Starts nothing.
    fn unit_props<'a>(&'a self, unit: &'a str) -> BusFuture<'a, Result<UnitProps, String>>;
}

/// A daemon with no system bus: every call fails with why.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoSystemd;

impl Systemd for NoSystemd {
    fn job_removed(&self) -> BusFuture<'_, Result<mpsc::UnboundedReceiver<JobRemoved>, String>> {
        Box::pin(async { Err("no system bus in this daemon".to_owned()) })
    }
    fn start_unit<'a>(&'a self, _: &'a str) -> BusFuture<'a, Result<String, StartError>> {
        Box::pin(async { Err(StartError::Other("no system bus in this daemon".to_owned())) })
    }
    fn unit_props<'a>(&'a self, _: &'a str) -> BusFuture<'a, Result<UnitProps, String>> {
        Box::pin(async { Err("no system bus in this daemon".to_owned()) })
    }
}

/// A unit name a hook may start: `[A-Za-z0-9:_.-]+\.service`, so no
/// template instance (`@`), no other unit type, no path; not starting
/// with `-` (it would read as an option) and without `..`.
pub fn valid_unit_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".service") else {
        return false;
    };
    !stem.is_empty()
        && !name.starts_with('-')
        && !name.contains("..")
        && name.len() <= 255
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'.' | b'-'))
}

fn secs(usec: u64) -> String {
    if usec == USEC_INFINITY {
        "infinity".to_owned()
    } else {
        format!("{}s", usec.div_ceil(1_000_000))
    }
}

/// The check of a `unit` hook (design 1.6): the unit loads and its start
/// and stop timeouts are not above the hook's `timeout` (the daemon cannot
/// stop it, so systemd must). Starts nothing. polkit is not asked: an
/// unprivileged caller may not pass the `unit` detail a rule needs, so
/// the start is proven at the first run.
pub async fn check_unit(bus: &dyn Systemd, unit: &str, timeout: Duration) -> Result<(), String> {
    let props = bus
        .unit_props(unit)
        .await
        .map_err(|e| format!("cannot read unit {unit} on the system bus: {e}"))?;
    if props.load_state != "loaded" {
        return Err(format!(
            "unit {unit} is {}, not loaded: install its unit file and run systemctl daemon-reload",
            props.load_state
        ));
    }
    let limit = u64::try_from(timeout.as_micros()).unwrap_or(u64::MAX);
    for (key, usec) in [
        ("TimeoutStartSec", props.timeout_start_usec),
        ("TimeoutStopSec", props.timeout_stop_usec),
    ] {
        if usec > limit {
            return Err(format!(
                "unit {unit} has {key}={}, above the hook timeout of {}s: the daemon cannot \
                 stop the unit, so systemd must end it within the timeout; set {key}= in the unit",
                secs(usec),
                timeout.as_secs()
            ));
        }
    }
    Ok(())
}

fn report(
    result: HookResult,
    note: Option<String>,
    unit_result: Option<String>,
    t: Instant,
) -> HookReport {
    HookReport {
        result,
        exit: None,
        duration: t.elapsed(),
        stdout: String::new(),
        stderr: String::new(),
        truncated: false,
        note,
        http_status: None,
        unit_result,
    }
}

/// `StartUnit(unit, "fail")` and wait for the job up to `timeout`. The
/// subscription to `JobRemoved` comes first, so a job that ends before
/// the reply to `StartUnit` is not missed. On our timeout the unit is
/// left to systemd: the daemon may not stop it.
pub async fn run_unit(bus: &dyn Systemd, hook: &str, unit: &str, timeout: Duration) -> UnitRun {
    let started = Instant::now();
    let mut denied = None;
    let mut started_ok = false;
    let job = async {
        let mut removed = bus
            .job_removed()
            .await
            .map_err(|e| format!("cannot watch systemd jobs: {e}"))?;
        let job = match bus.start_unit(unit).await {
            Ok(j) => {
                started_ok = true;
                j
            }
            Err(StartError::Other(e)) => return Err(format!("StartUnit {unit} failed: {e}")),
            Err(StartError::Denied(e)) => {
                let why = format!(
                    "systemd refused to let the daemon start {unit} ({e}); most likely \
                     polkit (or else the D-Bus or SELinux policy): install the rule \
                     `rupsd hook scaffold {hook}` prints in /etc/polkit-1/rules.d/ and prove it \
                     with `rupsd hook test {hook} --yes`"
                );
                denied = Some(why.clone());
                return Err(why);
            }
        };
        loop {
            match removed.recv().await {
                Some(j) if j.job == job => return Ok(j.result),
                Some(_) => {}
                None => return Err(format!("the system bus went away while {unit} ran")),
            }
        }
    };
    let report = match tokio::time::timeout(timeout, job).await {
        Err(_) => report(
            HookResult::Timeout,
            Some(format!(
                "the job of {unit} did not finish within {}s; the unit is left to systemd",
                timeout.as_secs()
            )),
            None,
            started,
        ),
        Ok(Err(e)) => report(HookResult::Failed, Some(e), None, started),
        Ok(Ok(r)) if r == "done" => report(HookResult::Ok, None, Some(r), started),
        Ok(Ok(r)) => report(
            HookResult::Failed,
            Some(format!("the job of {unit} ended {r}")),
            Some(r),
            started,
        ),
    };
    UnitRun {
        report,
        denied,
        started: started_ok,
    }
}

/// systemd on the system bus. Connects per call, so a
/// restarted bus does not leave a dead connection behind.
#[derive(Debug, Default, Clone, Copy)]
pub struct ZbusSystemd;

fn e2s(e: zbus::Error) -> String {
    e.to_string()
}

/// Is a D-Bus error name a refusal of the caller (polkit, or the D-Bus or
/// SELinux policy) rather than a failure of the start itself.
pub fn is_denial(name: &str) -> bool {
    name.ends_with(".AccessDenied")
        || name.ends_with(".InteractiveAuthorizationRequired")
        || name.starts_with("org.freedesktop.PolicyKit1.")
}

/// A refusal by polkit is told apart from the other failures of a start.
fn start_error(e: zbus::Error) -> StartError {
    let denied = match &e {
        zbus::Error::MethodError(name, _, _) => is_denial(name.as_str()),
        // zbus turns the names it knows into `FDO`; systemd's
        // `InteractiveAuthorizationRequired` arrives this way.
        zbus::Error::FDO(f) => is_denial(zbus::DBusError::name(f.as_ref()).as_str()),
        _ => false,
    };
    if denied {
        StartError::Denied(e.to_string())
    } else {
        StartError::Other(e.to_string())
    }
}

async fn property(
    conn: &Connection,
    path: &OwnedObjectPath,
    iface: &str,
    name: &str,
) -> zbus::Result<OwnedVariant> {
    conn.call_method(Some(DEST), path, Some(PROPS), "Get", &(iface, name))
        .await?
        .body()
        .deserialize::<OwnedVariant>()
}

impl Systemd for ZbusSystemd {
    fn job_removed(&self) -> BusFuture<'_, Result<mpsc::UnboundedReceiver<JobRemoved>, String>> {
        Box::pin(async {
            let conn = crate::bus::system().await.map_err(e2s)?;
            let rule = MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender(DEST)
                .path(PATH)
                .interface(MANAGER)
                .member("JobRemoved")
                .build()
                .map_err(e2s)?;
            let mut stream = zbus::MessageStream::for_match_rule(rule, &conn, None)
                .await
                .map_err(e2s)?;
            // systemd sends job signals only while a client subscribes;
            // the subscription ends with this connection.
            conn.call_method(Some(DEST), PATH, Some(MANAGER), "Subscribe", &())
                .await
                .map_err(e2s)?;
            let (tx, rx) = mpsc::unbounded_channel();
            tokio::spawn(async move {
                let _conn = conn;
                loop {
                    let next = std::future::poll_fn(|cx| {
                        futures_core::Stream::poll_next(Pin::new(&mut stream), cx)
                    });
                    let msg = tokio::select! {
                        () = tx.closed() => return,
                        m = next => m,
                    };
                    let Some(Ok(msg)) = msg else { return };
                    if let Ok((_, job, unit, result)) =
                        msg.body()
                            .deserialize::<(u32, OwnedObjectPath, String, String)>()
                    {
                        let j = JobRemoved {
                            job: job.as_str().to_owned(),
                            unit,
                            result,
                        };
                        if tx.send(j).is_err() {
                            return;
                        }
                    }
                }
            });
            Ok(rx)
        })
    }

    fn start_unit<'a>(&'a self, unit: &'a str) -> BusFuture<'a, Result<String, StartError>> {
        Box::pin(async move {
            let conn = crate::bus::system()
                .await
                .map_err(|e| StartError::Other(e.to_string()))?;
            let job = conn
                .call_method(
                    Some(DEST),
                    PATH,
                    Some(MANAGER),
                    "StartUnit",
                    &(unit, "fail"),
                )
                .await
                .map_err(start_error)?
                .body()
                .deserialize::<OwnedObjectPath>()
                .map_err(|e| StartError::Other(e.to_string()))?;
            Ok(job.as_str().to_owned())
        })
    }

    fn unit_props<'a>(&'a self, unit: &'a str) -> BusFuture<'a, Result<UnitProps, String>> {
        Box::pin(async move {
            let call = async {
                let conn = crate::bus::system().await?;
                let path = conn
                    .call_method(Some(DEST), PATH, Some(MANAGER), "LoadUnit", &(unit,))
                    .await?
                    .body()
                    .deserialize::<OwnedObjectPath>()?;
                let load_state =
                    String::try_from(property(&conn, &path, UNIT, "LoadState").await?)?;
                if load_state != "loaded" {
                    return Ok(UnitProps {
                        load_state,
                        timeout_start_usec: 0,
                        timeout_stop_usec: 0,
                    });
                }
                let start =
                    u64::try_from(property(&conn, &path, SERVICE, "TimeoutStartUSec").await?)?;
                let stop =
                    u64::try_from(property(&conn, &path, SERVICE, "TimeoutStopUSec").await?)?;
                Ok::<_, zbus::Error>(UnitProps {
                    load_state,
                    timeout_start_usec: start,
                    timeout_stop_usec: stop,
                })
            };
            call.await.map_err(e2s)
        })
    }
}

#[cfg(test)]
mod tests;
