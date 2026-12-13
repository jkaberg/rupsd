//! Notify hooks: a command run on a transition.
//! The policy never waits for one and never reads what one did: this task
//! listens to the events the policy raised and to the device views, and
//! runs the hooks that match on its own. A trigger that comes while a hook
//! runs is kept as one rerun with the newest event.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rupsd_action_host::{
    NoSystemd, Systemd, check_command, check_unit, hook_env, run_command, run_unit,
};
use rupsd_model::yaml::parse_duration;
use rupsd_types::{
    ActionState, BootTime, CheckResult, DeviceView, Event, EventName, Flag, HookBackend, HookEvent,
    HookReport, HookResult, HookRun, HookState, HookTrigger, LifecycleState, PersistedCondition,
    PersistedCountdown, PersistedFired, PersistedHooks, PolicyState, Power, Rfc3339, Scalar, Scope,
    Stage,
};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{MissedTickBehavior, interval};
use tokio_util::sync::CancellationToken;

use super::policy::RunnerMsg;
use super::resume::ResumeWatch;
use super::{ClockSource, Events};
use crate::control::ErrorCode;
use crate::events;
pub use http::HttpHook;
pub use staged::{HookStaged, StagedLog};

#[cfg(test)]
mod fake_systemd;
mod http;
mod staged;

/// One configured hook: `argv` for the `command` backend, `http` for the
/// `http` backend, `unit` for the `unit` backend, exactly one of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookDef {
    pub name: String,
    pub trigger: HookTrigger,
    pub argv: Vec<String>,
    pub http: Option<HttpHook>,
    /// The systemd unit the `unit` backend starts.
    pub unit: Option<String>,
    pub timeout: Duration,
    pub enabled: bool,
    pub device: Option<String>,
    /// Run only if the condition still holds this long after the trigger.
    pub after: Option<Duration>,
    /// A staged hook that also runs in dry-run, told `RUPSD_DRY_RUN=1`.
    pub rehearse: bool,
}

pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
const MIN_TIMEOUT: Duration = Duration::from_secs(1);
pub(crate) const MAX_TIMEOUT: Duration = Duration::from_secs(60);

/// Keys of a hook that are built.
const KEYS: [&str; 9] = [
    "on", "command", "http", "unit", "timeout", "enabled", "device", "after", "rehearse",
];

/// The triggers a hook may wait on, each with a transition that ends the
/// wait (upssched's START-TIMER and CANCEL-TIMER).
const TIMED: [HookTrigger; 3] = [
    HookTrigger::OnBattery,
    HookTrigger::LowBattery,
    HookTrigger::CommsLost,
];

fn bad(name: &str, key: &str, msg: &str) -> String {
    format!("actions.hooks.{name}.{key}: {msg}")
}

/// Names the runner and the policy payload use for their own entries,
/// each with why a hook may not take it.
const RESERVED: &[(&str, &str)] = &[
    (super::runner::NAME, "that is the name of a built-in action"),
    (
        super::hostsync::NAME,
        "that name is taken by host sync in the policy payload",
    ),
];

/// The identifier a name becomes in a state or discovery key.
fn ident(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_end_matches('_').to_owned()
}

/// A hook's entry in the policy payload: in a namespace of its own, so it
/// never collides with an action of the same name.
pub fn entry_name(hook: &str) -> String {
    format!("hook:{hook}")
}

pub(crate) fn valid_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn trigger_of_text(name: &str, v: &Value) -> Result<HookTrigger, String> {
    let text = v
        .as_str()
        .ok_or_else(|| bad(name, "on", "expected a trigger name"))?;
    if let Some(t) = HookTrigger::parse(text) {
        return Ok(t);
    }
    let all: Vec<&str> = HookTrigger::ALL
        .iter()
        .chain(&HookTrigger::STAGED)
        .map(|t| t.as_str())
        .collect();
    Err(bad(
        name,
        "on",
        &format!("unknown trigger {text:?}; one of {}", all.join(", ")),
    ))
}

fn argv_of(name: &str, v: &Value) -> Result<Vec<String>, String> {
    let list = v.as_array().ok_or_else(|| {
        bad(
            name,
            "command",
            "expected a list of strings (an argv; there is no shell)",
        )
    })?;
    let argv = list
        .iter()
        .map(|x| x.as_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| bad(name, "command", "every item must be a string"))?;
    match argv.first() {
        None => Err(bad(name, "command", "the list is empty")),
        Some(p) if !p.starts_with('/') => Err(bad(
            name,
            "command",
            &format!("{p:?} is not an absolute path"),
        )),
        Some(_) => Ok(argv),
    }
}

/// `unit: { name: <unit>.service }`: a plain service, matched exactly.
fn unit_of(name: &str, v: &Value) -> Result<String, String> {
    let map = v
        .as_object()
        .ok_or_else(|| bad(name, "unit", "expected a mapping with name"))?;
    if let Some(k) = map.keys().find(|k| *k != "name") {
        return Err(bad(
            name,
            &format!("unit.{k}"),
            "unknown key; unit has name",
        ));
    }
    let unit = map
        .get("name")
        .ok_or_else(|| bad(name, "unit.name", "required"))?
        .as_str()
        .ok_or_else(|| {
            bad(
                name,
                "unit.name",
                "expected a unit name such as stop-vms.service",
            )
        })?;
    if !rupsd_action_host::valid_unit_name(unit) {
        return Err(bad(
            name,
            "unit.name",
            &format!(
                "{unit:?} is not a service name: [A-Za-z0-9:_.-]+ and .service, \
                 no template instances (@)"
            ),
        ));
    }
    Ok(unit.to_owned())
}

pub(crate) fn timeout_of(name: &str, v: &Value) -> Result<Duration, String> {
    let text = v
        .as_str()
        .ok_or_else(|| bad(name, "timeout", "expected a duration such as 10s"))?;
    let d = parse_duration(text).map_err(|e| bad(name, "timeout", &e.to_string()))?;
    if (MIN_TIMEOUT..=MAX_TIMEOUT).contains(&d) {
        Ok(d)
    } else {
        Err(bad(name, "timeout", "must be between 1s and 60s"))
    }
}

fn after_of(name: &str, v: &Value, trigger: HookTrigger) -> Result<Duration, String> {
    if !TIMED.contains(&trigger) {
        return Err(bad(
            name,
            "after",
            &format!(
                "is allowed only on on_battery, low_battery and comms_lost, not {}",
                trigger.as_str()
            ),
        ));
    }
    let text = v
        .as_str()
        .ok_or_else(|| bad(name, "after", "expected a duration such as 5m"))?;
    let d = parse_duration(text).map_err(|e| bad(name, "after", &e.to_string()))?;
    if d.is_zero() {
        return Err(bad(name, "after", "must be longer than zero"));
    }
    Ok(d)
}

fn one(name: &str, h: &serde_json::Map<String, Value>) -> Result<HookDef, String> {
    for k in h.keys() {
        if !KEYS.contains(&k.as_str()) {
            return Err(bad(
                name,
                k,
                &format!("unknown key; a hook has {}", KEYS.join(", ")),
            ));
        }
    }
    let need = |k: &str| h.get(k).ok_or_else(|| bad(name, k, "required"));
    let trigger = trigger_of_text(name, need("on")?)?;
    let set: Vec<&str> = ["command", "http", "unit"]
        .into_iter()
        .filter(|k| h.contains_key(*k))
        .collect();
    if set.len() > 1 {
        return Err(bad(
            name,
            set[1],
            &format!(
                "a hook has exactly one backend; {} are both set",
                set.join(" and ")
            ),
        ));
    }
    let (mut argv, mut http, mut http_timeout, mut unit) = (Vec::new(), None, None, None);
    match set.first().copied() {
        Some("command") => argv = argv_of(name, &h["command"])?,
        Some("http") => {
            let (spec, t) = http::parse(name, &h["http"])?;
            http = Some(spec);
            http_timeout = t;
        }
        Some(_) => unit = Some(unit_of(name, &h["unit"])?),
        None => {
            return Err(bad(
                name,
                "command",
                "required; a hook has exactly one of command, http or unit",
            ));
        }
    }
    let timeout = match (h.get("timeout"), http_timeout) {
        (Some(_), Some(_)) => {
            return Err(bad(name, "timeout", "set it once, on the hook or in http"));
        }
        (Some(v), None) => timeout_of(name, v)?,
        (None, Some(t)) => t,
        (None, None) => DEFAULT_TIMEOUT,
    };
    let enabled = match h.get("enabled") {
        Some(v) => v
            .as_bool()
            .ok_or_else(|| bad(name, "enabled", "expected a bool"))?,
        None => true,
    };
    let device = match h.get("device") {
        Some(v) => match v.as_str() {
            Some(d) if !d.is_empty() => Some(d.to_owned()),
            _ => return Err(bad(name, "device", "expected a device name")),
        },
        None => None,
    };
    if device.is_some() && trigger.is_staged() {
        return Err(bad(
            name,
            "device",
            &format!(
                "is not available on {}: it is about the host, not one device",
                trigger.as_str()
            ),
        ));
    }
    let after = h
        .get("after")
        .map(|v| after_of(name, v, trigger))
        .transpose()?;
    let rehearse = match h.get("rehearse") {
        None => false,
        Some(v) if trigger.is_staged() => v
            .as_bool()
            .ok_or_else(|| bad(name, "rehearse", "expected a bool"))?,
        Some(_) => {
            return Err(bad(
                name,
                "rehearse",
                &format!(
                    "is not available on {}: it belongs to the staged triggers \
                     shutdown_pending, shutdown_cancelled and shutdown",
                    trigger.as_str()
                ),
            ));
        }
    };
    Ok(HookDef {
        name: name.to_owned(),
        trigger,
        argv,
        http,
        unit,
        timeout,
        enabled,
        device,
        after,
        rehearse,
    })
}

/// `actions.hooks.<name>` as written, checked: every error that is about
/// the text of the file.
pub fn parse(raw: &BTreeMap<String, Value>) -> Result<Vec<HookDef>, String> {
    // Two names that read the same once made an identifier (`stop-vms`,
    // `stop_vms`) would share a state key and a discovery key.
    let mut seen: BTreeMap<String, &str> = BTreeMap::new();
    for name in raw.keys() {
        if let Some(other) = seen.insert(ident(name), name) {
            return Err(format!(
                "actions.hooks.{name}: the same identifier as the hook {other} (- and _ are one)"
            ));
        }
    }
    raw.iter()
        .map(|(name, v)| {
            if !valid_name(name) {
                return Err(format!(
                    "actions.hooks.{name}: a hook name is 1-32 characters of a-z, 0-9, _ and -"
                ));
            }
            if let Some((_, why)) = RESERVED.iter().find(|(r, _)| r == name) {
                return Err(format!("actions.hooks.{name}: {why}"));
            }
            let map = v.as_object().ok_or_else(|| {
                format!(
                    "actions.hooks.{name}: expected a mapping with {}",
                    KEYS.join(", ")
                )
            })?;
            one(name, map)
        })
        .collect()
}

/// The longest `timeout` among the enabled `shutdown` hooks, and the name
/// of the hook that sets it: how long power-off may wait for them. Zero
/// with none. `outputs.nut.hostsync` joins the maximum here.
pub fn shutdown_budget(defs: &[HookDef]) -> (Duration, Option<&str>) {
    defs.iter()
        .filter(|d| d.enabled && d.trigger == HookTrigger::Shutdown)
        .max_by_key(|d| d.timeout)
        .map_or((Duration::ZERO, None), |d| (d.timeout, Some(&d.name)))
}

/// A static floor the budget of the `shutdown` hooks raises.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetWarning {
    /// The setting at fault.
    pub key: String,
    pub code: &'static str,
    /// Names the hook that sets the budget.
    pub message: String,
}

/// The engine has no dynamic check that the runtime covers the shutdown;
/// there are only static floors. With `shutdown` hooks the budget is
/// added to `host_stop_time` in them: the action chain (3 attempts,
/// 7 s of backoff and one fallback attempt), `host_stop_time` and the
/// budget must fit in `policy.runtime_low`, and `deadtime` more on top of
/// that for a device lost right after it reported that runtime. Nothing
/// without a `shutdown` hook: today's checks are unchanged.
pub fn budget_warnings(cfg: &super::config::Config) -> Vec<BudgetWarning> {
    let mut lows = vec![("policy.runtime_low".to_owned(), cfg.policy.runtime_low)];
    lows.extend(
        cfg.policy
            .source_runtime_low
            .iter()
            .map(|(d, t)| (format!("devices.{d}.policy.runtime_low"), *t)),
    );
    // Host sync joins the budget like a hook timeout.
    let hostsync = cfg.nut.as_ref().map_or(Duration::ZERO, |n| n.hostsync);
    if hostsync > shutdown_budget(&cfg.hooks).0 {
        return floors_by(
            hostsync,
            Some("outputs.nut.hostsync sets".to_owned()),
            unit_stop_bound(&cfg.hooks),
            &lows,
            cfg.policy.deadtime,
            cfg.poweroff.attempt_timeout,
            cfg.poweroff.host_stop_time,
        );
    }
    floors(
        &cfg.hooks,
        &lows,
        cfg.policy.deadtime,
        cfg.poweroff.attempt_timeout,
        cfg.poweroff.host_stop_time,
    )
}

/// The runtime floor during a self-test hold: the
/// time a shutdown takes, as the floors above count it with the larger of
/// the hook budget and host sync, plus `grace` and `threshold_hold`, the
/// wait before a commit.
pub fn hold_floor(cfg: &super::config::Config) -> Duration {
    let hostsync = cfg.nut.as_ref().map_or(Duration::ZERO, |n| n.hostsync);
    let budget = shutdown_budget(&cfg.hooks).0.max(hostsync);
    rupsd_model::explain::shutdown_time(
        cfg.poweroff.attempt_timeout,
        cfg.poweroff.host_stop_time,
        budget,
    )
    .saturating_add(unit_stop_bound(&cfg.hooks).0)
    .saturating_add(cfg.policy.grace)
    .saturating_add(cfg.policy.threshold_hold)
}

/// What one device's `explain` shows of [`budget_warnings`]: the warning
/// on its own `runtime_low` when it has one, else the host's (and what the
/// host's `deadtime` adds to it). Not the other devices' warnings, so the
/// same line is not repeated in every report.
pub fn warnings_for_device(
    all: Vec<BudgetWarning>,
    device: &str,
    own_runtime_low: bool,
) -> Vec<BudgetWarning> {
    let own = format!("devices.{device}.policy.runtime_low");
    all.into_iter()
        .filter(|w| {
            if w.key == own {
                return true;
            }
            !own_runtime_low && !w.key.starts_with("devices.")
        })
        .collect()
}

/// What systemd may spend stopping a `unit` hook's unit that still runs
/// at power-off: `TimeoutStopSec` twice for a service (the wait after
/// SIGTERM, then the wait after SIGKILL). The check holds the stop timeout
/// to the hook's `timeout`, so twice the longest `timeout` of the enabled
/// `unit` hooks bounds it. With the hook that sets it.
fn unit_stop_bound(defs: &[HookDef]) -> (Duration, Option<&str>) {
    defs.iter()
        .filter(|d| d.enabled && d.unit.is_some())
        .max_by_key(|d| d.timeout)
        .map_or((Duration::ZERO, None), |d| (d.timeout * 2, Some(&d.name)))
}

/// [`budget_warnings`] on plain values: `lows` are the `runtime_low`
/// settings by key, the first one the host's.
fn floors(
    hooks: &[HookDef],
    lows: &[(String, Duration)],
    deadtime: Duration,
    attempt_timeout: Duration,
    host_stop_time: Duration,
) -> Vec<BudgetWarning> {
    let (budget, name) = shutdown_budget(hooks);
    let (stop, unit_hook) = unit_stop_bound(hooks);
    if name.is_none() && unit_hook.is_none() {
        return Vec::new();
    }
    floors_by(
        budget,
        name.map(|n| format!("hook {n} sets")),
        (stop, unit_hook),
        lows,
        deadtime,
        attempt_timeout,
        host_stop_time,
    )
}

/// [`floors`] for a budget `setter` names ("hook x sets"), plus what
/// systemd may spend stopping the unit of `unit_hook`.
fn floors_by(
    budget: Duration,
    setter: Option<String>,
    (stop, unit_hook): (Duration, Option<&str>),
    lows: &[(String, Duration)],
    deadtime: Duration,
    attempt_timeout: Duration,
    host_stop_time: Duration,
) -> Vec<BudgetWarning> {
    let floor = rupsd_model::explain::shutdown_time(attempt_timeout, host_stop_time, budget) + stop;
    let mut parts = vec![format!("{}s of host_stop_time", host_stop_time.as_secs())];
    parts.push("the action chain".to_owned());
    if let Some(setter) = setter {
        parts.push(format!("the {}s budget that {setter}", budget.as_secs()));
    }
    if let Some(u) = unit_hook {
        parts.push(format!(
            "up to {}s for systemd to stop the unit of hook {u}",
            stop.as_secs()
        ));
    }
    let who = format!("{}s of shutdown ({})", floor.as_secs(), parts.join(", "));
    let mut out = Vec::new();
    for (key, low) in lows {
        if *low < floor {
            out.push(BudgetWarning {
                message: format!(
                    "{key} is {}s, below the {who}: the battery may be empty before the host is off",
                    low.as_secs()
                ),
                key: key.clone(),
                code: "runtime_low_below_shutdown",
            });
        }
    }
    if let Some((_, low)) = lows.first()
        && *low >= floor
        && *low < floor + deadtime
    {
        out.push(BudgetWarning {
            key: "policy.deadtime".to_owned(),
            code: "deadtime_over_runtime_low",
            message: format!(
                "policy.deadtime is {}s: a device lost right after it reported policy.runtime_low ({}s) \
                 is committed {}s later, and the {who} no longer fits",
                deadtime.as_secs(),
                low.as_secs(),
                deadtime.as_secs(),
            ),
        });
    }
    out
}

/// What the file system says of one hook's backend (design 1.4, 1.5).
/// A `unit` hook has no file to check here. Blocking: run it off the
/// runtime.
fn check_file(d: &HookDef) -> Result<(), String> {
    match (&d.http, &d.unit) {
        (_, Some(_)) => Ok(()),
        (Some(h), None) => http::check(h),
        (None, None) => check_command(&d.argv),
    }
}

/// What the file system says of each enabled hook's command or secret
/// file (design 1.4, 1.5). Blocking: run it off the runtime.
#[cfg(test)]
pub fn command_state(defs: &[HookDef]) -> Vec<(String, Result<(), String>)> {
    defs.iter()
        .filter(|d| d.enabled)
        .map(|d| (d.name.clone(), check_file(d)))
        .collect()
}

/// How long the check of a `unit` hook may wait for the system bus:
/// shorter than the runner's limit on an action check, so the reason a
/// staged `unit` hook's check gives is this one.
const UNIT_CHECK_TIMEOUT: Duration = Duration::from_secs(4);
const _: () = assert!(UNIT_CHECK_TIMEOUT.as_secs() < super::runner::CHECK_TIMEOUT.as_secs());

/// Where `unit` hooks go: the system bus, and the directory the context
/// files are written to (`hooks` beside the control socket).
#[derive(Clone)]
pub struct Units {
    pub bus: Arc<dyn Systemd>,
    pub dir: PathBuf,
    /// Hooks whose last start polkit refused, with why: shared by the
    /// scheduler and the runner's `shutdown` hooks, cleared by a run that
    /// succeeds. No check can see this beforehand.
    denied: Arc<std::sync::Mutex<BTreeMap<String, String>>>,
    /// Told when `denied` changes, so the scheduler publishes health at
    /// once, also for a run of the runner's.
    changed: Arc<tokio::sync::Notify>,
}

impl Units {
    pub fn new(bus: Arc<dyn Systemd>, dir: PathBuf) -> Units {
        Units {
            bus,
            dir,
            denied: Arc::default(),
            changed: Arc::default(),
        }
    }

    /// No system bus: a `unit` hook fails its check and never runs.
    pub fn none() -> Units {
        Units::new(Arc::new(NoSystemd), PathBuf::from("/nonexistent"))
    }

    fn denied(&self) -> BTreeMap<String, String> {
        self.denied
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// A refused start degrades the hook; a start systemd accepted proves
    /// the rule, whatever the job did after.
    fn note_run(&self, hook: &str, run: &rupsd_action_host::UnitRun) {
        let changed = {
            let mut d = self
                .denied
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &run.denied {
                Some(why) => d.insert(hook.to_owned(), why.clone()).as_ref() != Some(why),
                None if run.started => d.remove(hook).is_some(),
                None => false,
            }
        };
        if changed {
            self.changed.notify_one();
        }
    }

    /// Forget the denials of hooks that are no longer enabled `unit` hooks.
    fn prune(&self, hooks: &[HookDef]) {
        self.denied
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|n, _| {
                hooks
                    .iter()
                    .any(|d| d.name == *n && d.enabled && d.unit.is_some())
            });
    }
}

impl std::fmt::Debug for Units {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Units")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

/// The check of one hook's backend: the file system's word for a
/// command or a secret file, the system bus's for a unit (design 1.6).
/// Starts nothing.
async fn check_backend(d: &HookDef, units: &Units) -> Result<(), String> {
    if let Some(unit) = &d.unit {
        return tokio::time::timeout(UNIT_CHECK_TIMEOUT, check_unit(&*units.bus, unit, d.timeout))
            .await
            .unwrap_or_else(|_| {
                Err(format!(
                    "the system bus did not answer about {unit} within {}s",
                    UNIT_CHECK_TIMEOUT.as_secs()
                ))
            });
    }
    let def = d.clone();
    tokio::task::spawn_blocking(move || check_file(&def))
        .await
        .unwrap_or_else(|e| Err(format!("the check did not run: {e}")))
}

/// [`command_state`] with the `unit` hooks asked of the system bus.
async fn backend_state(defs: Vec<HookDef>, units: Units) -> Vec<(String, Result<(), String>)> {
    let mut out = Vec::new();
    for d in defs.iter().filter(|d| d.enabled) {
        out.push((d.name.clone(), check_backend(d, &units).await));
    }
    out
}

/// Write a `unit` hook's context to `<dir>/<hook>.json`: the directory
/// 0750, the file 0640, through a temporary file and a rename so the unit
/// never reads half of one. The unit reads it as untrusted data.
pub fn write_context(dir: &Path, hook: &str, body: &[u8]) -> std::io::Result<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    match std::fs::DirBuilder::new().mode(0o750).create(dir) {
        Ok(()) => std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o750))?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let path = dir.join(format!("{hook}.json"));
    let tmp = dir.join(format!(".{hook}.json.tmp"));
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o640)
        .open(&tmp)?;
    let written = f
        .set_permissions(std::fs::Permissions::from_mode(0o640))
        .and_then(|()| f.write_all(body))
        .and_then(|()| std::fs::rename(&tmp, &path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written.map(|()| path)
}

/// Write the context, start the unit, wait for its job (design 1.6).
async fn run_unit_hook(
    def: &HookDef,
    unit: &str,
    node: &str,
    ev: &HookEvent,
    units: &Units,
) -> HookReport {
    let (dir, name) = (units.dir.clone(), def.name.clone());
    let body = http::body(&def.name, node, ev);
    let wrote = tokio::task::spawn_blocking(move || write_context(&dir, &name, &body))
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())));
    if let Err(e) = wrote {
        return failed_report(format!(
            "cannot write the context file in {}: {e}",
            units.dir.display()
        ));
    }
    let run = run_unit(&*units.bus, &def.name, unit, def.timeout).await;
    units.note_run(&def.name, &run);
    run.report
}

fn failed_report(note: String) -> HookReport {
    HookReport {
        result: HookResult::Failed,
        exit: None,
        duration: Duration::ZERO,
        stdout: String::new(),
        stderr: String::new(),
        truncated: false,
        note: Some(note),
        http_status: None,
        unit_result: None,
    }
}

/// The trigger an event is, and the device it is about. The events the
/// policy raises are the single source of truth: what the engine holds
/// back (settling, stale reads, a blip shorter than `ob_confirm`) never
/// becomes an event, so it never becomes a trigger.
pub fn trigger_of(e: &Event) -> Option<(HookTrigger, Option<Arc<str>>)> {
    let flag = |k: &str| e.payload.get(k).and_then(Value::as_bool);
    let t = match e.name {
        EventName::OnBattery => HookTrigger::OnBattery,
        EventName::OnLine if flag("confirmed") == Some(true) => HookTrigger::OnLine,
        EventName::LowBattery if flag("ignored") != Some(true) => HookTrigger::LowBattery,
        EventName::CommsLost => HookTrigger::CommsLost,
        EventName::CommsRestored => HookTrigger::CommsRestored,
        _ => return None,
    };
    let device = match &e.scope {
        Scope::Device(d) => Some(d.clone()),
        Scope::Host => None,
    };
    Some((t, device))
}

/// What the engine calls a low battery (rupsd-policy engine, `lb_flag`):
/// the device's low-battery or shutdown-imminent flag.
fn low_flag(s: &rupsd_types::CanonicalSnapshot) -> bool {
    s.status.flags.contains(Flag::LowBattery) || s.status.flags.contains(Flag::ShutdownImminent)
}

/// The flags that have no event of their own, and what they fire.
const FLAGS: [(Flag, HookTrigger); 2] = [
    (Flag::ReplaceBattery, HookTrigger::ReplaceBattery),
    (Flag::Overload, HookTrigger::Overload),
];

#[derive(Debug)]
struct Seen {
    first: BootTime,
    last_read: BootTime,
    announced: BTreeSet<Flag>,
}

/// Rising edges of the flags that have no event of their own, held to
/// the engine's rules: only a snapshot that is fresh and not older than
/// one already judged counts, and nothing fires inside `settle` of the
/// first snapshot (it fires when the window ends, if the flag is still on).
#[derive(Debug, Default)]
pub struct FlagWatch {
    seen: BTreeMap<Arc<str>, Seen>,
}

impl FlagWatch {
    pub fn update(
        &mut self,
        views: &[DeviceView],
        now: BootTime,
        stale_after: Duration,
        settle: Duration,
    ) -> Vec<(Arc<str>, HookTrigger)> {
        self.seen.retain(|n, _| views.iter().any(|v| v.name == *n));
        let mut fired = Vec::new();
        for v in views {
            let Some(snap) = &v.snapshot else { continue };
            if now.saturating_duration_since(snap.read_at) > stale_after {
                continue;
            }
            let seen = self.seen.entry(v.name.clone()).or_insert_with(|| Seen {
                first: snap.read_at,
                last_read: snap.read_at,
                announced: BTreeSet::new(),
            });
            if snap.read_at < seen.last_read {
                continue;
            }
            seen.last_read = snap.read_at;
            for (flag, trigger) in FLAGS {
                if snap.status.unknown.contains(flag) {
                    continue;
                }
                if !snap.status.flags.contains(flag) {
                    seen.announced.remove(&flag);
                    continue;
                }
                let settled = now.saturating_duration_since(seen.first) >= settle;
                if settled && seen.announced.insert(flag) {
                    fired.push((v.name.clone(), trigger));
                }
            }
        }
        fired
    }
}

/// What the hooks need of the running config; a reload publishes a new one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Live {
    pub node: String,
    pub hooks: Vec<HookDef>,
    pub stale_after: Duration,
    pub settle: Duration,
    /// The `devices.<name>` entries; empty when devices are only found
    /// by scan, and then no timer is dropped for being unconfigured.
    pub devices: BTreeSet<String>,
}

impl Live {
    pub fn of(cfg: &super::config::Config) -> Live {
        Live {
            node: cfg.node.clone(),
            hooks: cfg.hooks.clone(),
            stale_after: cfg.policy.stale_after,
            settle: cfg.policy.settle,
            devices: cfg.matches.keys().cloned().collect(),
        }
    }
}

/// Follow the published config: a reload's hooks reach the scheduler.
pub async fn follow(
    mut cfg: watch::Receiver<Arc<super::config::Config>>,
    live: watch::Sender<Arc<Live>>,
    cancel: CancellationToken,
) {
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            r = cfg.changed() => if r.is_err() { return },
        }
        let next = Arc::new(Live::of(&cfg.borrow_and_update()));
        live.send_replace(next);
    }
}

/// The control socket's `hook_test`: ask the scheduler and wait for the run.
pub fn test_fn(tx: mpsc::Sender<TestRequest>) -> crate::control::server::HookTestFn {
    Arc::new(move |name| {
        let tx = tx.clone();
        Box::pin(async move {
            let (reply, rx) = oneshot::channel();
            tx.send(TestRequest { name, reply })
                .await
                .map_err(|_| (ErrorCode::Internal, "the hooks are not running".to_owned()))?;
            rx.await
                .map_err(|_| (ErrorCode::Internal, "the hook run was dropped".to_owned()))?
        })
    })
}

/// Which hooks are staged, for the control socket: a test of one really
/// runs it, so it must be confirmed.
pub fn staged_fn(live: watch::Receiver<Arc<Live>>) -> crate::control::server::HookStagedFn {
    Arc::new(move |name| {
        live.borrow()
            .hooks
            .iter()
            .any(|d| d.name == name && d.trigger.is_staged())
    })
}

/// `rupsd hook test <name>`.
#[derive(Debug)]
pub struct TestRequest {
    pub name: String,
    pub reply: oneshot::Sender<Result<Value, (ErrorCode, String)>>,
}

pub struct Inputs {
    pub live: watch::Receiver<Arc<Live>>,
    pub events: broadcast::Receiver<Event>,
    pub views: watch::Receiver<Vec<DeviceView>>,
    pub policy: watch::Receiver<PolicyState>,
    pub tests: mpsc::Receiver<TestRequest>,
    /// `hook.<name>` health entries.
    pub health: watch::Sender<BTreeMap<String, rupsd_types::Health>>,
}

type Reply = oneshot::Sender<Result<Value, (ErrorCode, String)>>;

#[derive(Default)]
struct Slot {
    running: bool,
    /// The newest trigger that came while the hook ran.
    pending: Option<HookEvent>,
    /// Who waits for this run's output.
    reply: Option<Reply>,
    /// The countdown a staged run belongs to; `pending_key` is the one
    /// of the rerun.
    pending_key: Option<String>,
}

struct Done {
    name: String,
    device: Option<Arc<str>>,
    trigger: HookTrigger,
    report: HookReport,
    /// What the check of the command said just before the start.
    checked: Result<(), String>,
    /// The countdown the run belongs to, for a staged hook.
    key: Option<String>,
}

enum Joined {
    Run(Done),
    Checked(Vec<(String, Result<(), String>)>),
}

/// What makes a hook the same hook across a reload: its trigger, its
/// backend and all of its target (the whole argv, the whole URL).
type Shape = (HookTrigger, HookBackend, Vec<String>);

fn shape_of(d: &HookDef) -> Shape {
    match (&d.http, &d.unit) {
        (_, Some(u)) => (d.trigger, HookBackend::Unit, vec![u.clone()]),
        (Some(h), None) => (d.trigger, HookBackend::Http, vec![h.url.clone()]),
        (None, None) => (d.trigger, HookBackend::Command, d.argv.clone()),
    }
}

/// A hook is one instance per device it hears about: with one hook and
/// three devices no device's event is lost to another's.
type Key = (String, Option<Arc<str>>);

/// Recheck the commands this often (ticks of one second), so a fixed
/// file clears its health entry without a trigger.
const RECHECK_TICKS: u64 = 30;

pub struct Scheduler {
    /// SIGTERM to SIGKILL; tests shorten it.
    pub grace: Duration,
    inp: Inputs,
    out: Events,
    clock: Arc<dyn ClockSource>,
    slots: BTreeMap<Key, Slot>,
    set: JoinSet<Joined>,
    checking: bool,
    ticks: u64,
    /// Hooks whose command the file system refuses, with why.
    bad: BTreeMap<String, String>,
    flags: FlagWatch,
    /// When each timed condition began, per device (boot time). Kept for
    /// every timed trigger, with or without a hook that waits on it, so a
    /// hook added later knows where to count from.
    conds: BTreeMap<(Arc<str>, HookTrigger), BootTime>,
    /// Timers that fired in the current outage: (hook, device, trigger).
    fired: BTreeSet<(String, Arc<str>, HookTrigger)>,
    /// Devices seen in the views, to tell a removed one from one that has
    /// not come up yet.
    seen: BTreeSet<Arc<str>>,
    /// Conditions restored from a file that no reading has confirmed yet:
    /// their timers wait, and drop if the reading says the world changed.
    unverified: BTreeSet<(Arc<str>, HookTrigger)>,
    /// When this scheduler started: a reading counts only from here.
    started: BootTime,
    resume: ResumeWatch,
    persist: watch::Sender<PersistedHooks>,
    /// What the staged hooks keep; none outside the daemon's wiring.
    staged: Option<StagedLog>,
    /// A countdown restored from before a restart that no countdown of
    /// this run has taken over yet.
    restored_countdown: bool,
    /// A dry-run countdown stands in for the restored live one until the
    /// gate opens.
    held_live: bool,
    /// A `shutdown_pending` was handled and no policy snapshot made after
    /// it has been seen yet.
    await_snapshot: bool,
    /// Where the staged hooks' action entries go: the policy loop.
    actions_tx: Option<mpsc::UnboundedSender<RunnerMsg>>,
    last_actions: Vec<ActionState>,
    /// When each staged hook's check last changed its answer, so the
    /// entry stays the same between changes.
    stamps: BTreeMap<String, (bool, String, Rfc3339)>,
    /// The file system has been asked about the commands at least once.
    checked_once: bool,
    /// The system bus and context directory of the `unit` hooks.
    units: Units,
    /// Devices in a self-test hold: their power and low-battery
    /// triggers wait for the hold's end.
    testing: BTreeSet<Arc<str>>,
    /// Holds that ended while the policy payload may still show them.
    released: BTreeSet<Arc<str>>,
    /// Each hook's last run, from its `hook_finished` event: the
    /// scheduler's and the runner's alike, with what the hook was then.
    runs: BTreeMap<String, (Shape, HookRun)>,
    /// The hooks as `status` and the policy payload show them.
    states: watch::Sender<Vec<HookState>>,
}

fn matches(def: &HookDef, ev: &HookEvent) -> bool {
    def.enabled
        && def.trigger == ev.trigger
        && def
            .device
            .as_deref()
            .is_none_or(|d| ev.device.as_deref() == Some(d))
}

fn number(snap: &rupsd_types::CanonicalSnapshot, name: &str) -> Option<i64> {
    match &snap.values.get(name)?.v {
        Scalar::Int(i) => Some(*i),
        #[allow(clippy::cast_possible_truncation)]
        Scalar::Float(f) if f.is_finite() => Some(f.round() as i64),
        _ => None,
    }
}

fn report_json(name: &str, trigger: HookTrigger, r: &HookReport) -> Value {
    let mut v = json!({
        "hook": name,
        "trigger": trigger.as_str(),
        "result": r.result.as_str(),
        "duration_ms": u64::try_from(r.duration.as_millis()).unwrap_or(u64::MAX),
        "stdout": r.stdout,
        "stderr": r.stderr,
        "truncated": r.truncated,
    });
    if let Some(m) = v.as_object_mut() {
        if let Some(code) = r.exit {
            m.insert("exit".into(), json!(code));
        }
        if let Some(status) = r.http_status {
            m.insert("http_status".into(), json!(status));
        }
        if let Some(u) = &r.unit_result {
            m.insert("unit_result".into(), json!(u));
        }
        if let Some(n) = &r.note {
            m.insert("note".into(), json!(n));
        }
    }
    v
}

/// One run of a hook, backend and all: the file system's word first
/// (the file may have changed since the last check), then the run. A
/// failed check is a failed run with the reason as its note.
async fn run_checked(
    def: &HookDef,
    node: &str,
    ev: &HookEvent,
    grace: Duration,
    units: &Units,
) -> (HookReport, Result<(), String>) {
    let checked = check_backend(def, units).await;
    let report = match &checked {
        Ok(()) => match (&def.http, &def.unit) {
            (_, Some(unit)) => run_unit_hook(def, unit, node, ev, units).await,
            (Some(h), None) => http::run(h, &def.name, node, ev, def.timeout).await,
            (None, None) => {
                let env = hook_env(&def.name, node, ev);
                run_command(&def.argv, &env, def.timeout, grace).await
            }
        },
        Err(e) => failed_report(e.clone()),
    };
    (report, checked)
}

/// What a run left, to the log.
fn log_finished(name: &str, trigger: HookTrigger, report: &HookReport) {
    tracing::info!(
        hook = %name,
        trigger = trigger.as_str(),
        result = report.result.as_str(),
        exit = ?report.exit,
        http_status = ?report.http_status,
        duration_ms = u64::try_from(report.duration.as_millis()).unwrap_or(u64::MAX),
        note = report.note.as_deref().unwrap_or(""),
        "hook finished"
    );
    for (stream, text) in [("stdout", &report.stdout), ("stderr", &report.stderr)] {
        if !text.is_empty() {
            tracing::info!(hook = %name, stream, truncated = report.truncated, "{}", text.trim_end());
        }
    }
}

impl Scheduler {
    pub fn new(inputs: Inputs, out: Events, clock: Arc<dyn ClockSource>) -> Self {
        let clock_now = clock.boot_now();
        let resume = ResumeWatch::new(&*clock);
        Self {
            grace: rupsd_action_host::KILL_GRACE,
            inp: inputs,
            out,
            clock,
            slots: BTreeMap::new(),
            set: JoinSet::new(),
            checking: false,
            ticks: 0,
            bad: BTreeMap::new(),
            flags: FlagWatch::default(),
            conds: BTreeMap::new(),
            fired: BTreeSet::new(),
            seen: BTreeSet::new(),
            unverified: BTreeSet::new(),
            started: clock_now,
            resume,
            persist: watch::channel(PersistedHooks::default()).0,
            staged: None,
            restored_countdown: false,
            held_live: false,
            await_snapshot: false,
            actions_tx: None,
            last_actions: Vec::new(),
            stamps: BTreeMap::new(),
            checked_once: false,
            units: Units::none(),
            testing: BTreeSet::new(),
            released: BTreeSet::new(),
            runs: BTreeMap::new(),
            states: watch::channel(Vec::new()).0,
        }
    }

    /// Where the hooks' status goes (the policy loop).
    #[must_use]
    pub fn with_states(mut self, tx: watch::Sender<Vec<HookState>>) -> Self {
        self.states = tx;
        self
    }

    /// Where the `unit` hooks start their units and write their context.
    #[must_use]
    pub fn with_units(mut self, units: Units) -> Self {
        self.units = units;
        self
    }

    /// The staged hooks' record: the countdown has an identity across a
    /// restart in the same boot, and what ran for it is not run again.
    #[must_use]
    pub fn with_staged(
        mut self,
        log: StagedLog,
        actions: mpsc::UnboundedSender<RunnerMsg>,
    ) -> Self {
        self.restored_countdown = log.snapshot().countdown.is_some();
        self.staged = Some(log);
        self.actions_tx = Some(actions);
        self
    }

    /// Start from what a restart in the same boot kept, and publish
    /// changes to `tx`.
    #[must_use]
    pub fn with_state(
        mut self,
        restored: PersistedHooks,
        tx: watch::Sender<PersistedHooks>,
    ) -> Self {
        let timed = |t: &str| HookTrigger::parse(t).filter(|t| TIMED.contains(t));
        for c in restored.conditions {
            if let Some(t) = timed(&c.trigger) {
                self.unverified.insert((c.device.clone(), t));
                self.conds.insert((c.device, t), c.since);
            }
        }
        for f in restored.fired {
            if let Some(t) = timed(&f.trigger) {
                self.fired.insert((f.hook, f.device, t));
            }
        }
        self.persist = tx;
        self.prune_unconfigured();
        self.publish_persist();
        self
    }

    /// Until `cancel` fires; then every running hook is killed before this
    /// returns.
    pub async fn run(mut self, cancel: CancellationToken) {
        let mut tick = interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        self.start_check();
        self.publish_health();
        self.reconcile_countdown();
        loop {
            // The nearest `after` timer, against the clock seam: no task
            // per timer, and the tick below is the fallback after a suspend.
            let wait = self
                .next_due()
                .map(|d| d.saturating_duration_since(self.clock.boot_now()));
            let due = async {
                match wait {
                    Some(w) => tokio::time::sleep(w).await,
                    None => std::future::pending().await,
                }
            };
            let units_changed = self.units.changed.clone();
            tokio::select! {
                () = cancel.cancelled() => break,
                () = due => self.fire_due(),
                () = units_changed.notified() => self.publish_health(),
                r = self.inp.live.changed() => {
                    if r.is_err() { break }
                    self.start_check();
                    self.on_reload();
                }
                e = self.inp.events.recv() => match e {
                    Ok(e) => {
                        if e.name == EventName::HookFinished {
                            self.note_finished(&e);
                        }
                        self.on_staged_event(&e);
                        // An outage that ends before `ob_confirm` sends one
                        // unconfirmed on_line and nothing else: it still
                        // ends the on-battery condition.
                        if e.name == EventName::OnLine
                            && let Scope::Device(d) = &e.scope
                        {
                            self.end(d, HookTrigger::OnBattery);
                            self.publish_persist();
                        }
                        if self.self_test_hold(&e) {
                            // Held: what still holds at the end fires then.
                        } else if let Some((trigger, device)) = trigger_of(&e) {
                            self.track(trigger, device.as_ref());
                            let ev = self.context(trigger, device, Some(&e), false);
                            self.on_trigger(&ev);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(missed = n, "hooks: events were dropped; some triggers were lost");
                        self.reconcile_countdown();
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                r = self.inp.views.changed() => {
                    if r.is_err() { break }
                    self.check_flags();
                }
                _ = tick.tick() => {
                    self.reconcile_countdown();
                    self.check_flags();
                    self.fire_due();
                    self.ticks += 1;
                    if self.ticks.is_multiple_of(RECHECK_TICKS) {
                        self.start_check();
                    }
                }
                Some(done) = self.set.join_next(), if !self.set.is_empty() => match done {
                    Ok(Joined::Run(d)) => self.on_done(d),
                    Ok(Joined::Checked(c)) => self.on_checked(&c),
                    Err(e) => tracing::error!(error = %e, "a hook task failed"),
                },
                Some(req) = self.inp.tests.recv() => self.on_test(req),
            }
        }
        self.set.shutdown().await;
    }

    /// A self-test hold: `true` when `e` is a power or low-battery
    /// trigger of a held device, which waits. At the hold's end the event
    /// says whether the device is on battery and low: those fire then
    /// (unless already counted), the rest never do. The policy payload
    /// tells of a hold a restart kept.
    fn self_test_hold(&mut self, e: &Event) -> bool {
        let Scope::Device(d) = &e.scope else {
            return false;
        };
        match e.name {
            EventName::SelfTestStarted => {
                self.testing.insert(d.clone());
                self.released.remove(d);
                return false;
            }
            EventName::SelfTestFinished => {
                self.testing.remove(d);
                self.released.insert(d.clone());
                let on = |k: &str| e.payload.get(k);
                let fire = [
                    (
                        on("power").and_then(|v| serde_json::from_value::<Power>(v.clone()).ok())
                            == Some(Power::OnBattery),
                        HookTrigger::OnBattery,
                    ),
                    (
                        on("battery_low").and_then(Value::as_bool) == Some(true),
                        HookTrigger::LowBattery,
                    ),
                ];
                for (holds, trigger) in fire {
                    if holds && !self.conds.contains_key(&(d.clone(), trigger)) {
                        self.track(trigger, Some(d));
                        let ev = self.context(trigger, Some(d.clone()), None, false);
                        self.on_trigger(&ev);
                    }
                }
                return false;
            }
            EventName::OnBattery | EventName::LowBattery | EventName::OnLine => {}
            _ => return false,
        }
        if self.testing.contains(d) {
            return true;
        }
        let shown = self
            .inp
            .policy
            .borrow()
            .sources
            .iter()
            .any(|s| s.name == *d && s.hold.is_some());
        if !shown {
            self.released.remove(d);
        }
        shown && !self.released.contains(d)
    }

    /// After a suspend the timers' conditions are unverified again: a
    /// timer that came due in the sleep waits for a reading taken after
    /// the wake, which keeps it (still on battery) or drops it.
    fn check_resume(&mut self) {
        if self.resume.poll(&*self.clock).is_some() {
            self.started = self.clock.boot_now();
            self.unverified.extend(self.conds.keys().cloned());
        }
    }

    fn check_flags(&mut self) {
        self.check_resume();
        let live = self.inp.live.borrow().clone();
        let views = self.inp.views.borrow().clone();
        let now = self.clock.boot_now();
        self.drop_gone(&views);
        self.low_battery_cleared(&views, now, live.stale_after);
        self.verify(&views, now, live.stale_after);
        self.fire_due();
        for (device, trigger) in self
            .flags
            .update(&views, now, live.stale_after, live.settle)
        {
            let ev = self.context(trigger, Some(device), None, false);
            self.on_trigger(&ev);
        }
    }

    /// What a hook is told: the event's own numbers where it has them, the
    /// device's latest reading otherwise.
    fn context(
        &self,
        trigger: HookTrigger,
        device: Option<Arc<str>>,
        e: Option<&Event>,
        test: bool,
    ) -> HookEvent {
        let policy: PolicyState = self.inp.policy.borrow().clone();
        let view: Option<DeviceView> = self
            .inp
            .views
            .borrow()
            .iter()
            .find(|v| Some(&*v.name) == device.as_deref())
            .cloned();
        let snap = view.as_ref().and_then(|v| v.snapshot.clone());
        let source = policy
            .sources
            .iter()
            .find(|s| Some(&*s.name) == device.as_deref());
        let payload = |k: &str| e.and_then(|e| e.payload.get(k)).and_then(Value::as_i64);
        let power = match trigger {
            HookTrigger::OnBattery => Some(Power::OnBattery),
            HookTrigger::OnLine => Some(Power::OnLine),
            _ => snap
                .as_ref()
                .map(|s| s.status.power)
                .or_else(|| source.map(|s| s.last_power)),
        };
        let on_battery_secs = match (trigger, payload("on_battery_for_s")) {
            (HookTrigger::OnLine, Some(n)) => u64::try_from(n).ok(),
            _ => source
                .and_then(|s| s.on_battery_since)
                .map(|t| self.clock.boot_now().saturating_duration_since(t).as_secs()),
        };
        let live_action = policy
            .actions
            .iter()
            .any(|a| &*a.name == super::runner::NAME && a.enabled && a.check.ok);
        HookEvent {
            trigger,
            device,
            timestamp: events::rfc3339(self.clock.wall_secs()),
            reason: if test {
                "test".to_owned()
            } else {
                String::new()
            },
            dry_run: !live_action,
            deadline_secs: None,
            power,
            charge: payload("charge")
                .or_else(|| snap.as_ref().and_then(|s| number(s, "battery.charge"))),
            runtime: payload("runtime")
                .or_else(|| snap.as_ref().and_then(|s| number(s, "battery.runtime"))),
            on_battery_secs,
            after_s: None,
            test,
        }
    }

    fn on_trigger(&mut self, ev: &HookEvent) {
        let live = self.inp.live.borrow().clone();
        // A hook with `after` runs from its timer, never from the trigger.
        for def in live
            .hooks
            .iter()
            .filter(|d| d.after.is_none() && matches(d, ev))
        {
            self.dispatch(def, ev.clone(), &live.node);
        }
    }

    /// Run now, or keep as the one rerun if the hook is running.
    fn dispatch(&mut self, def: &HookDef, ev: HookEvent, node: &str) {
        self.dispatch_keyed(def, ev, node, None);
    }

    fn dispatch_keyed(&mut self, def: &HookDef, ev: HookEvent, node: &str, run: Option<String>) {
        let key = (def.name.clone(), ev.device.clone());
        match self.slots.get_mut(&key) {
            Some(slot) if slot.running => {
                slot.pending = Some(ev);
                slot.pending_key = run;
            }
            _ => self.start_keyed(def, ev, node, None, run),
        }
    }

    /// A timed condition begins (first start of an outage wins) or ends.
    fn track(&mut self, trigger: HookTrigger, device: Option<&Arc<str>>) {
        let Some(device) = device else { return };
        match trigger {
            HookTrigger::OnBattery | HookTrigger::LowBattery | HookTrigger::CommsLost => {
                let now = self.clock.boot_now();
                self.conds.entry((device.clone(), trigger)).or_insert(now);
                // An event is news from after the restart.
                self.unverified.remove(&(device.clone(), trigger));
            }
            HookTrigger::OnLine => self.end(device, HookTrigger::OnBattery),
            HookTrigger::CommsRestored => self.end(device, HookTrigger::CommsLost),
            _ => return,
        }
        self.publish_persist();
    }

    /// The condition is over: its timers are dropped and the next outage
    /// starts clean.
    fn end(&mut self, device: &Arc<str>, trigger: HookTrigger) {
        self.conds.remove(&(device.clone(), trigger));
        self.unverified.remove(&(device.clone(), trigger));
        self.fired
            .retain(|(_, d, t)| !(d == device && *t == trigger));
    }

    /// A device that was in the views and is not any more takes its
    /// timers with it. One that has not been seen yet is left alone.
    fn drop_gone(&mut self, views: &[DeviceView]) {
        let now: BTreeSet<Arc<str>> = views.iter().map(|v| v.name.clone()).collect();
        let gone: Vec<Arc<str>> = self.seen.difference(&now).cloned().collect();
        self.seen.extend(now);
        if gone.is_empty() {
            return;
        }
        for d in &gone {
            self.seen.remove(d);
            for t in TIMED {
                self.end(d, t);
            }
        }
        self.publish_persist();
    }

    /// Settle restored conditions against the first fresh reading.
    fn verify(&mut self, views: &[DeviceView], now: BootTime, stale: Duration) {
        let mut drop = Vec::new();
        for (device, trigger) in self.unverified.clone() {
            let Some(v) = views.iter().find(|v| v.name == device) else {
                continue;
            };
            let fresh = v.snapshot.as_ref().filter(|s| {
                s.read_at >= self.started && now.saturating_duration_since(s.read_at) <= stale
            });
            // Some(true): holds; Some(false): does not; None: not known yet.
            let holds = match (trigger, fresh) {
                (HookTrigger::OnBattery, Some(s)) => match s.status.power {
                    Power::OnBattery => Some(true),
                    Power::OnLine => Some(false),
                    Power::Unknown => None,
                },
                (HookTrigger::LowBattery, Some(s)) => {
                    if low_flag(s) {
                        Some(true)
                    } else if s.status.unknown.contains(Flag::LowBattery) {
                        None
                    } else {
                        Some(false)
                    }
                }
                // Readings coming in mean the comms are back.
                (HookTrigger::CommsLost, Some(_)) => Some(false),
                (HookTrigger::CommsLost, None)
                    if matches!(
                        v.lifecycle,
                        LifecycleState::Lost
                            | LifecycleState::Recovering { .. }
                            | LifecycleState::NeedsIntervention { .. }
                    ) =>
                {
                    Some(true)
                }
                _ => None,
            };
            match holds {
                Some(true) => {
                    self.unverified.remove(&(device, trigger));
                }
                Some(false) => drop.push((device, trigger)),
                None => {}
            }
        }
        for (d, t) in &drop {
            self.end(d, *t);
        }
        if !drop.is_empty() {
            self.publish_persist();
        }
    }

    /// Timers of devices the config no longer has are forgotten. With no
    /// `devices` entries at all (scan only) nothing is forgotten.
    fn prune_unconfigured(&mut self) {
        let live = self.inp.live.borrow().clone();
        if live.devices.is_empty() {
            return;
        }
        let known = |d: &Arc<str>| live.devices.contains(&**d);
        self.conds.retain(|(d, _), _| known(d));
        self.fired.retain(|(_, d, _)| known(d));
        self.unverified.retain(|(d, _)| known(d));
    }

    /// Low battery ends when a snapshot read after it began no longer has
    /// the flag (there is no event for that).
    fn low_battery_cleared(&mut self, views: &[DeviceView], now: BootTime, stale: Duration) {
        let cleared: Vec<Arc<str>> = self
            .conds
            .iter()
            .filter(|((_, t), _)| *t == HookTrigger::LowBattery)
            .filter(|((d, _), since)| {
                views
                    .iter()
                    .find(|v| v.name == *d)
                    .and_then(|v| v.snapshot.as_ref())
                    .is_some_and(|s| {
                        s.read_at > **since
                            && now.saturating_duration_since(s.read_at) <= stale
                            && !s.status.unknown.contains(Flag::LowBattery)
                            && !low_flag(s)
                    })
            })
            .map(|((d, _), _)| d.clone())
            .collect();
        for d in &cleared {
            self.end(d, HookTrigger::LowBattery);
        }
        if !cleared.is_empty() {
            self.publish_persist();
        }
    }

    /// The hooks changed: timers of removed hooks are forgotten, and the
    /// rest are counted again from their condition's start.
    fn on_reload(&mut self) {
        let live = self.inp.live.borrow().clone();
        self.fired
            .retain(|(h, _, _)| live.hooks.iter().any(|d| d.name == *h));
        self.prune_unconfigured();
        self.publish_persist();
        self.units.prune(&live.hooks);
        self.publish_health();
        self.fire_due();
    }

    /// Hooks with a timer that is running, and when each is due.
    fn timers(&self) -> Vec<(HookDef, Arc<str>, BootTime)> {
        let live = self.inp.live.borrow().clone();
        let mut out = Vec::new();
        for def in live.hooks.iter().filter(|d| d.enabled) {
            let Some(after) = def.after else { continue };
            for ((device, trigger), since) in &self.conds {
                if *trigger != def.trigger
                    || self.unverified.contains(&(device.clone(), *trigger))
                    || def.device.as_deref().is_some_and(|d| d != &**device)
                    || self
                        .fired
                        .contains(&(def.name.clone(), device.clone(), *trigger))
                {
                    continue;
                }
                let due = since.checked_add(after).unwrap_or(*since);
                out.push((def.clone(), device.clone(), due));
            }
        }
        out
    }

    fn next_due(&self) -> Option<BootTime> {
        self.timers().into_iter().map(|(_, _, due)| due).min()
    }

    /// Run every timer that is due, once.
    fn fire_due(&mut self) {
        self.check_resume();
        let now = self.clock.boot_now();
        let due: Vec<_> = self.timers().into_iter().filter(|t| t.2 <= now).collect();
        if due.is_empty() {
            return;
        }
        let node = self.inp.live.borrow().node.clone();
        for (def, device, _) in due {
            self.fired
                .insert((def.name.clone(), device.clone(), def.trigger));
            let mut ev = self.context(def.trigger, Some(device.clone()), None, false);
            ev.after_s = def.after.map(|a| a.as_secs());
            if def.trigger == HookTrigger::OnBattery && ev.on_battery_secs.is_none() {
                ev.on_battery_secs = self
                    .conds
                    .get(&(device, def.trigger))
                    .map(|s| now.saturating_duration_since(*s).as_secs());
            }
            self.dispatch(&def, ev, &node);
        }
        self.publish_persist();
    }

    fn publish_persist(&self) {
        let next = PersistedHooks {
            conditions: self
                .conds
                .iter()
                .map(|((d, t), since)| PersistedCondition {
                    device: d.clone(),
                    trigger: t.as_str().to_owned(),
                    since: *since,
                })
                .collect(),
            fired: self
                .fired
                .iter()
                .map(|(h, d, t)| PersistedFired {
                    hook: h.clone(),
                    device: d.clone(),
                    trigger: t.as_str().to_owned(),
                })
                .collect(),
        };
        self.persist.send_if_modified(|cur| {
            if *cur == next {
                false
            } else {
                *cur = next;
                true
            }
        });
    }

    /// The file system's word on every enabled command, off the runtime:
    /// a hung mount must not stall the loop.
    fn start_check(&mut self) {
        if self.checking {
            return;
        }
        self.checking = true;
        let defs = self.inp.live.borrow().hooks.clone();
        let units = self.units.clone();
        self.set
            .spawn(async move { Joined::Checked(backend_state(defs, units).await) });
    }

    fn on_checked(&mut self, results: &[(String, Result<(), String>)]) {
        self.checking = false;
        self.checked_once = true;
        let names: BTreeSet<&str> = results.iter().map(|(n, _)| n.as_str()).collect();
        self.bad.retain(|n, _| names.contains(n.as_str()));
        self.units.prune(&self.inp.live.borrow().hooks);
        for (name, r) in results {
            self.note_check(name, r);
        }
        self.publish_health();
    }

    fn note_check(&mut self, name: &str, r: &Result<(), String>) {
        match r {
            Ok(()) => {
                if self.bad.remove(name).is_some() {
                    tracing::info!(hook = name, "the hook's command passes the check again");
                }
            }
            Err(why) => {
                if self.bad.get(name) != Some(why) {
                    tracing::warn!(
                        hook = name,
                        "{why}; the hook does not run until the check passes"
                    );
                    self.bad.insert(name.to_owned(), why.clone());
                }
            }
        }
    }

    /// Each staged hook is an action entry of the policy payload: its
    /// switch and the file system's word on its backend, like the
    /// entries of the earlier stages. Sent when it changes.
    fn publish_actions(&mut self) {
        let Some(tx) = self.actions_tx.clone() else {
            return;
        };
        let live = self.inp.live.borrow().clone();
        let mut out = Vec::new();
        for def in live.hooks.iter().filter(|d| d.trigger.is_staged()) {
            let (ok, detail) = if !def.enabled {
                (false, "disabled".to_owned())
            } else if let Some(why) = self.bad.get(&def.name) {
                (false, why.clone())
            } else if !self.checked_once {
                (false, "not checked yet".to_owned())
            } else {
                (true, "ok".to_owned())
            };
            let at = match self.stamps.get(&def.name) {
                Some((o, d, at)) if *o == ok && *d == detail => at.clone(),
                _ => {
                    let at = self.out.at();
                    self.stamps
                        .insert(def.name.clone(), (ok, detail.clone(), at.clone()));
                    at
                }
            };
            out.push(ActionState {
                name: Arc::from(entry_name(&def.name).as_str()),
                stage: if def.trigger == HookTrigger::Shutdown {
                    Stage::PreShutdown
                } else {
                    Stage::OnCritical
                },
                enabled: def.enabled,
                check: CheckResult {
                    ok,
                    detail,
                    checked_at: at,
                },
            });
        }
        self.stamps
            .retain(|n, _| out.iter().any(|a| *a.name == *entry_name(n)));
        if out != self.last_actions {
            self.last_actions.clone_from(&out);
            let _ = tx.send(RunnerMsg::HookActions(out));
        }
    }

    fn publish_health(&mut self) {
        self.publish_actions();
        let degraded = |detail: String| rupsd_types::Health {
            state: rupsd_types::HealthState::Degraded,
            detail,
        };
        let mut h: BTreeMap<String, rupsd_types::Health> = self
            .units
            .denied()
            .into_iter()
            .map(|(n, why)| {
                (
                    format!("hook.{n}"),
                    degraded(format!("{why}; until a run succeeds")),
                )
            })
            .collect();
        for (n, why) in &self.bad {
            h.insert(
                format!("hook.{n}"),
                degraded(format!(
                    "{why}; the hook does not run until the check passes"
                )),
            );
        }
        self.publish_states(&h);
        self.inp.health.send_if_modified(|cur| {
            if *cur == h {
                false
            } else {
                *cur = h;
                true
            }
        });
    }

    /// Each configured hook with its health word and its last run.
    fn publish_states(&mut self, health: &BTreeMap<String, rupsd_types::Health>) {
        let live = self.inp.live.borrow().clone();
        // A hook that keeps its name but gets another trigger, backend or
        // target is another hook: the old one's run is not its run.
        self.runs.retain(|n, (shape, _)| {
            live.hooks
                .iter()
                .any(|d| d.name == *n && shape_of(d) == *shape)
        });
        let mut out: Vec<HookState> = live
            .hooks
            .iter()
            .map(|d| {
                let check = if !d.enabled {
                    "disabled".to_owned()
                } else if let Some(h) = health.get(&format!("hook.{}", d.name)) {
                    h.detail.clone()
                } else if !self.checked_once {
                    "not checked yet".to_owned()
                } else {
                    "ok".to_owned()
                };
                let (backend, target) = match (&d.http, &d.unit) {
                    (_, Some(u)) => (HookBackend::Unit, u.clone()),
                    (Some(h), None) => (HookBackend::Http, h.shown()),
                    // The path only: an argument may carry a secret.
                    (None, None) => (
                        HookBackend::Command,
                        d.argv.first().cloned().unwrap_or_default(),
                    ),
                };
                HookState {
                    name: d.name.clone(),
                    trigger: d.trigger,
                    backend,
                    target,
                    enabled: d.enabled,
                    check,
                    last_run: self.runs.get(&d.name).map(|(_, r)| r.clone()),
                }
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        self.states.send_if_modified(|cur| {
            if *cur == out {
                false
            } else {
                *cur = out;
                true
            }
        });
    }

    /// Keep the run a `hook_finished` tells of, from this scheduler or
    /// from the runner's `shutdown` hooks.
    fn note_finished(&mut self, e: &Event) {
        let Some(name) = e.payload.get("hook").and_then(Value::as_str) else {
            return;
        };
        let mut m = e.payload.clone();
        m.insert("at".into(), json!(e.at));
        match serde_json::from_value::<HookRun>(Value::Object(m)) {
            Ok(run) => {
                let live = self.inp.live.borrow().clone();
                if let Some(d) = live.hooks.iter().find(|d| d.name == name) {
                    self.runs.insert(name.to_owned(), (shape_of(d), run));
                }
                self.publish_health();
            }
            Err(err) => {
                tracing::warn!(hook = name, error = %err, "a hook_finished event did not read")
            }
        }
    }

    fn start(&mut self, def: &HookDef, ev: HookEvent, node: &str, reply: Option<Reply>) {
        self.start_keyed(def, ev, node, reply, None);
    }

    fn start_keyed(
        &mut self,
        def: &HookDef,
        ev: HookEvent,
        node: &str,
        reply: Option<Reply>,
        run: Option<String>,
    ) {
        let key = (def.name.clone(), ev.device.clone());
        let slot = self.slots.entry(key).or_default();
        slot.running = true;
        slot.reply = reply;
        if let (Some(log), Some(run)) = (&self.staged, &run) {
            log.started(&def.name, run, def.trigger);
        }
        let (def, node, grace) = (def.clone(), node.to_owned(), self.grace);
        let units = self.units.clone();
        self.set.spawn(async move {
            let (report, checked) = run_checked(&def, &node, &ev, grace, &units).await;
            Joined::Run(Done {
                name: def.name,
                device: ev.device,
                trigger: def.trigger,
                report,
                checked,
                key: run,
            })
        });
    }

    fn on_done(&mut self, done: Done) {
        let Done {
            name,
            device,
            trigger,
            report,
            checked,
            key,
        } = done;
        self.note_check(&name, &checked);
        self.publish_health();
        log_finished(&name, trigger, &report);
        self.out.emit(events::hook_finished_report(
            &self.out.at(),
            &name,
            trigger,
            &report,
        ));
        if let (Some(log), Some(run)) = (&self.staged, &key) {
            log.finished(&name, run, trigger, report.result);
            self.settle_cancelled();
        }
        let live = self.inp.live.borrow().clone();
        let mut again = None;
        if let Some(slot) = self.slots.get_mut(&(name.clone(), device)) {
            slot.running = false;
            if let Some(reply) = slot.reply.take() {
                let _ = reply.send(Ok(report_json(&name, trigger, &report)));
            }
            again = slot.pending.take().map(|ev| (ev, slot.pending_key.take()));
        }
        // The newest trigger runs if its hook is still configured to take it.
        if let Some((ev, run)) = again
            && let Some(def) = live
                .hooks
                .iter()
                .find(|d| d.name == name && matches(d, &ev))
        {
            self.start_keyed(def, ev, &live.node, None, run);
        }
        self.slots
            .retain(|(n, _), s| s.running || live.hooks.iter().any(|d| d.name == *n));
    }

    /// The shutdown's own events: the countdown starts, ends because
    /// supply returned, or ends in the commit.
    fn on_staged_event(&mut self, e: &Event) {
        let Some(log) = self.staged.clone() else {
            return;
        };
        let reason = e
            .payload
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        match e.name {
            EventName::ShutdownPending => {
                // Without the mode, assume the safer one: not live.
                let dry = e
                    .payload
                    .get("dry_run")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let kept = log.snapshot().countdown;
                // The daemon came back before the gate opened and counts
                // down in dry-run again: the live countdown it had is the
                // same outage. Its identity is held, nothing runs, and the
                // switch to live that follows takes it up again.
                if self.restored_countdown
                    && dry
                    && kept.as_ref().is_some_and(|c| !c.dry_run && !c.cancelled)
                {
                    self.held_live = true;
                    return;
                }
                // The countdown of before a restart is taken up only by the
                // first one of this run, in the same mode, and only while it
                // was not ended. Every other countdown is a new one.
                let id = match kept {
                    Some(c) if self.restored_countdown && c.dry_run == dry && !c.cancelled => c.id,
                    other => {
                        if other.is_some() {
                            // Left over and never ended: it is, now.
                            self.cancel_persisted();
                        }
                        let started = self.clock.boot_now();
                        let id = format!(
                            "countdown:{}:{}",
                            started.0.as_millis(),
                            if dry { "dry" } else { "live" }
                        );
                        log.set_countdown(Some(PersistedCountdown {
                            id: id.clone(),
                            reason: reason.clone(),
                            started,
                            dry_run: dry,
                            cancelled: false,
                        }));
                        id
                    }
                };
                self.restored_countdown = false;
                self.inp.policy.mark_unchanged();
                self.await_snapshot = true;
                log.prune(&[&id]);
                self.fire_staged(HookTrigger::ShutdownPending, &id, !dry, &reason);
            }
            EventName::ShutdownCancelled => {
                if std::mem::take(&mut self.held_live) {
                    // The dry-run countdown that stood in for the live one.
                    return;
                }
                self.restored_countdown = false;
                self.await_snapshot = false;
                self.cancel_persisted();
            }
            EventName::ShutdownCommitted => {
                self.restored_countdown = false;
                self.await_snapshot = false;
                self.held_live = false;
                log.set_countdown(None);
            }
            _ => {}
        }
    }

    /// The persisted countdown ended without a commit: its
    /// `shutdown_cancelled` hooks run, in the mode it started in. It is
    /// kept, marked, until they finished, so a restart that cuts them
    /// short runs them again. A countdown already ended is left alone.
    fn cancel_persisted(&mut self) {
        let Some(log) = self.staged.clone() else {
            return;
        };
        let Some(mut c) = log.snapshot().countdown else {
            return;
        };
        if c.cancelled {
            return;
        }
        c.cancelled = true;
        log.set_countdown(Some(c.clone()));
        self.fire_staged(HookTrigger::ShutdownCancelled, &c.id, !c.dry_run, &c.reason);
        self.settle_cancelled();
    }

    /// An ended countdown is forgotten once its `shutdown_cancelled`
    /// hooks that run in its mode have all finished.
    fn settle_cancelled(&mut self) {
        let Some(log) = self.staged.clone() else {
            return;
        };
        let Some(c) = log.snapshot().countdown else {
            return;
        };
        if !c.cancelled {
            return;
        }
        let cfg = self.inp.live.borrow().clone();
        let open = cfg.hooks.iter().any(|d| {
            d.enabled
                && d.trigger == HookTrigger::ShutdownCancelled
                && (!c.dry_run || d.rehearse)
                && log.run(&d.name, &c.id).is_none_or(|r| r.result.is_none())
        });
        if !open {
            log.set_countdown(None);
        }
    }

    /// Hold the persisted countdown against what the engine says, on
    /// every pass: events can be missed (a lagged receiver, a restart in
    /// between), the policy state cannot. The engine counting down keeps
    /// it; a commit ends it for good; the supply back ends it as a
    /// cancelled countdown.
    fn reconcile_countdown(&mut self) {
        let Some(log) = self.staged.clone() else {
            return;
        };
        let Some(c) = log.snapshot().countdown else {
            self.restored_countdown = false;
            return;
        };
        if c.cancelled {
            // Ended before a restart, its hooks maybe cut short: again.
            if self.restored_countdown {
                self.restored_countdown = false;
                self.fire_staged(HookTrigger::ShutdownCancelled, &c.id, !c.dry_run, &c.reason);
            }
            self.settle_cancelled();
            return;
        }
        // Events go out before the snapshot that goes with them is
        // published: until one newer than the last `shutdown_pending` is
        // there, the snapshot may still show the world before it.
        if self.await_snapshot {
            if self.inp.policy.has_changed().unwrap_or(true) {
                self.await_snapshot = false;
            } else {
                return;
            }
        }
        let (counting, committed, supplied) = {
            let p = self.inp.policy.borrow();
            let supply: u32 = p
                .sources
                .iter()
                .filter(|s| !s.critical && s.last_power == Power::OnLine)
                .map(|s| s.power_value)
                .sum();
            (
                p.countdown.is_some(),
                p.commit.is_some(),
                // Only positive evidence: no source (none identified yet)
                // is not supply back.
                supply >= p.min_supplies.max(1),
            )
        };
        if counting {
            return;
        }
        if committed {
            self.restored_countdown = false;
            log.set_countdown(None);
        } else if supplied {
            self.restored_countdown = false;
            self.cancel_persisted();
        }
    }

    /// Run the staged hooks of one trigger for countdown `key`. In
    /// dry-run (`live` false) a hook that does not rehearse is only
    /// logged. A hook that finished for this countdown is not run again.
    fn fire_staged(&mut self, trigger: HookTrigger, key: &str, live: bool, reason: &str) {
        let Some(log) = self.staged.clone() else {
            return;
        };
        let cfg = self.inp.live.borrow().clone();
        for def in cfg
            .hooks
            .iter()
            .filter(|d| d.enabled && d.trigger == trigger)
        {
            if !live && !def.rehearse {
                tracing::warn!(
                    hook = %def.name,
                    trigger = trigger.as_str(),
                    "dry-run: the hook would run now ({}); it does not rehearse, so it is not run",
                    staged::what(def)
                );
                continue;
            }
            if log.run(&def.name, key).is_some_and(|r| r.result.is_some()) {
                tracing::info!(hook = %def.name, trigger = trigger.as_str(), "already ran for this countdown");
                continue;
            }
            let mut ev = self.context(trigger, None, None, false);
            ev.reason = reason.to_owned();
            ev.dry_run = !live;
            self.dispatch_keyed(def, ev, &cfg.node, Some(key.to_owned()));
        }
    }

    fn on_test(&mut self, req: TestRequest) {
        let live = self.inp.live.borrow().clone();
        let Some(def) = live.hooks.iter().find(|d| d.name == req.name) else {
            let _ = req.reply.send(Err((
                ErrorCode::BadRequest,
                format!("no hook named {}", req.name),
            )));
            return;
        };
        if self
            .slots
            .iter()
            .any(|((n, _), s)| *n == def.name && s.running)
        {
            let _ = req.reply.send(Err((
                ErrorCode::Busy,
                format!("hook {} is running", def.name),
            )));
            return;
        }
        let device = def.device.as_deref().map(Arc::from);
        let ev = self.context(def.trigger, device, None, true);
        let def = def.clone();
        self.start(&def, ev, &live.node, Some(req.reply));
    }
}

#[cfg(test)]
mod tests;
