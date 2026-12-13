//! Pure mappings from the sources of events to `rupsd_types::Event`
//!. No daemon wiring: the callers decide when to emit.
//!
//! Units: every `_s` field is whole seconds; `commit_at` is RFC 3339.
//! `config_invalid` has no mapping yet (it needs config loading).
use core::time::Duration;
use rupsd_policy::{CommitMode, Decision, Rule};
use rupsd_types::{
    BootTime, ErrorClass, Event, EventName, LifecycleState, Power, Rfc3339, Scope, Stage,
};
use serde_json::{Value, json};

/// How an action attempt continues.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    Retry,
    Fallback,
    #[allow(
        dead_code,
        reason = "the event table lists `none`; the poweroff chain always continues"
    )]
    None,
}

impl Next {
    fn as_str(self) -> &'static str {
        match self {
            Next::Retry => "retry",
            Next::Fallback => "fallback",
            Next::None => "none",
        }
    }
}

/// A boot-time/wall-clock pair, to turn a `BootTime` into RFC 3339.
#[derive(Debug, Clone, Copy)]
pub struct Clock {
    pub boot_now: BootTime,
    pub wall_now_secs: u64,
}

impl Clock {
    pub fn at(&self) -> Rfc3339 {
        Rfc3339(rfc3339(self.wall_now_secs))
    }

    /// The wall time of a boot time (a past instant clamps to now).
    pub fn wall_of(&self, t: BootTime) -> Rfc3339 {
        let ahead = t.saturating_duration_since(self.boot_now).as_secs();
        Rfc3339(rfc3339(self.wall_now_secs.saturating_add(ahead)))
    }
}

/// UTC `YYYY-MM-DDTHH:MM:SSZ` of `secs` since the epoch.
pub fn rfc3339(secs: u64) -> String {
    let (days, rem) = (secs / 86_400, secs % 86_400);
    let z = i64::try_from(days).unwrap_or(0) + 719_468;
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

fn make(name: EventName, scope: Scope, at: &Rfc3339, payload: Value) -> Event {
    let Value::Object(payload) = payload else {
        unreachable!("event payloads are objects")
    };
    Event {
        name,
        scope,
        at: at.clone(),
        payload,
    }
}

fn dev(name: EventName, ups: &str, at: &Rfc3339, payload: Value) -> Event {
    make(name, Scope::Device(ups.into()), at, payload)
}

fn host(name: EventName, at: &Rfc3339, payload: Value) -> Event {
    make(name, Scope::Host, at, payload)
}

fn secs(d: Duration) -> u64 {
    d.as_secs()
}

fn wire<T: serde::Serialize>(v: T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

pub fn device_added(ups: &str, at: &Rfc3339, key: &str, profile: Option<&str>) -> Event {
    dev(
        EventName::DeviceAdded,
        ups,
        at,
        json!({"key": key, "profile": profile}),
    )
}

pub fn device_removed(ups: &str, at: &Rfc3339, key: &str, last_state: &LifecycleState) -> Event {
    dev(
        EventName::DeviceRemoved,
        ups,
        at,
        json!({"key": key, "last_state": last_state.as_str()}),
    )
}

pub fn comms_lost(
    ups: &str,
    at: &Rfc3339,
    state: &LifecycleState,
    cause: Option<ErrorClass>,
    last_ok_age: Option<Duration>,
    last_power: Power,
) -> Event {
    dev(
        EventName::CommsLost,
        ups,
        at,
        json!({"state": state.as_str(), "cause": cause.map(wire),
               "last_ok_age_s": last_ok_age.map(secs), "last_power": wire(last_power)}),
    )
}

pub fn comms_restored(ups: &str, at: &Rfc3339, down_for: Duration) -> Event {
    dev(
        EventName::CommsRestored,
        ups,
        at,
        json!({"down_for_s": secs(down_for)}),
    )
}

pub fn needs_intervention(ups: &str, at: &Rfc3339, key: &str, hint: &str) -> Event {
    dev(
        EventName::NeedsIntervention,
        ups,
        at,
        json!({"key": key, "hint": hint}),
    )
}

pub fn no_source(at: &Rfc3339) -> Event {
    host(EventName::NoSource, at, json!({}))
}

pub fn no_trigger(ups: &str, at: &Rfc3339, source: &str, detail: &str) -> Event {
    dev(
        EventName::NoTrigger,
        ups,
        at,
        json!({"source": source, "detail": detail}),
    )
}

pub fn profile_tie(ups: &str, at: &Rfc3339, a: &str, b: &str) -> Event {
    dev(EventName::ProfileTie, ups, at, json!({"profiles": [a, b]}))
}

/// `charge` and `runtime` are left out when unknown.
pub fn on_battery(ups: &str, at: &Rfc3339, charge: Option<i64>, runtime: Option<i64>) -> Event {
    let mut p = serde_json::Map::new();
    if let Some(c) = charge {
        p.insert("charge".into(), c.into());
    }
    if let Some(r) = runtime {
        p.insert("runtime".into(), r.into());
    }
    dev(EventName::OnBattery, ups, at, Value::Object(p))
}

/// `charge` and `runtime` are left out when unknown.
pub fn outage_confirmed(
    ups: &str,
    at: &Rfc3339,
    on_battery_for: Duration,
    charge: Option<i64>,
    runtime: Option<i64>,
) -> Event {
    let mut p = serde_json::Map::new();
    p.insert("on_battery_for_s".into(), secs(on_battery_for).into());
    if let Some(c) = charge {
        p.insert("charge".into(), c.into());
    }
    if let Some(r) = runtime {
        p.insert("runtime".into(), r.into());
    }
    dev(EventName::OutageConfirmed, ups, at, Value::Object(p))
}

pub fn on_line(ups: &str, at: &Rfc3339, on_battery_for: Duration, confirmed: bool) -> Event {
    dev(
        EventName::OnLine,
        ups,
        at,
        json!({"on_battery_for_s": secs(on_battery_for), "confirmed": confirmed}),
    )
}

/// `charge` is left out when unknown.
pub fn low_battery(ups: &str, at: &Rfc3339, charge: Option<i64>, ignored: bool) -> Event {
    let mut p = serde_json::Map::new();
    if let Some(c) = charge {
        p.insert("charge".into(), c.into());
    }
    p.insert("ignored".into(), ignored.into());
    dev(EventName::LowBattery, ups, at, Value::Object(p))
}

pub fn source_critical(
    ups: &str,
    at: &Rfc3339,
    rule: Rule,
    value: Option<i64>,
    limit: Option<i64>,
) -> Event {
    dev(
        EventName::SourceCritical,
        ups,
        at,
        json!({"rule": rule.as_str(), "value": value, "limit": limit}),
    )
}

pub fn shutdown_pending(
    at: &Rfc3339,
    reason: &str,
    sources: &[&str],
    grace: Duration,
    commit_at: &Rfc3339,
) -> Event {
    host(
        EventName::ShutdownPending,
        at,
        json!({"reason": reason, "sources": sources, "grace_s": secs(grace),
               "commit_at": commit_at.0}),
    )
}

pub fn shutdown_cancelled(at: &Rfc3339, reason: &str, after: Duration) -> Event {
    host(
        EventName::ShutdownCancelled,
        at,
        json!({"reason": reason, "after_s": secs(after)}),
    )
}

pub fn shutdown_committed(at: &Rfc3339, reason: &str, boot_id: &str, mode: CommitMode) -> Event {
    let mode = match mode {
        CommitMode::DryRun => "dry_run",
        CommitMode::Live => "live",
    };
    host(
        EventName::ShutdownCommitted,
        at,
        json!({"reason": reason, "boot_id": boot_id, "mode": mode}),
    )
}

pub fn action_attempt_failed(
    at: &Rfc3339,
    action: &str,
    stage: Stage,
    attempt: u32,
    error: &str,
    next: Next,
) -> Event {
    host(
        EventName::ActionAttemptFailed,
        at,
        json!({"action": action, "stage": wire(stage), "attempt": attempt,
               "error": error, "next": next.as_str()}),
    )
}

/// `action_check_passed` or `action_check_failed`, by `check.ok`.
pub fn action_check(at: &Rfc3339, action: &str, check: &rupsd_types::CheckResult) -> Event {
    let name = if check.ok {
        EventName::ActionCheckPassed
    } else {
        EventName::ActionCheckFailed
    };
    host(name, at, json!({"action": action, "detail": check.detail}))
}

#[allow(
    dead_code,
    reason = "a live power-off never completes; see scripts/ci/contracts-pending.txt"
)]
pub fn action_done(at: &Rfc3339, action: &str, stage: Stage) -> Event {
    host(
        EventName::ActionDone,
        at,
        json!({"action": action, "stage": wire(stage)}),
    )
}

pub fn previous_boot_shutdown(
    at: &Rfc3339,
    reason: &str,
    committed_at: &Rfc3339,
    prev_boot_id: &str,
) -> Event {
    host(
        EventName::PreviousBootShutdown,
        at,
        json!({"reason": reason, "committed_at": committed_at.0, "prev_boot_id": prev_boot_id}),
    )
}

pub fn state_file_corrupt(at: &Rfc3339, moved_to: &str, error: &str) -> Event {
    host(
        EventName::StateFileCorrupt,
        at,
        json!({"moved_to": moved_to, "error": error}),
    )
}

/// `line` and `last_good_loaded_at` are omitted, never null, when unknown.
pub fn config_invalid(
    at: &Rfc3339,
    error: &str,
    line: Option<u64>,
    loaded_at: Option<&str>,
) -> Event {
    let mut p = json!({"error": error});
    if let Some(m) = p.as_object_mut() {
        if let Some(l) = line {
            m.insert("line".into(), json!(l));
        }
        if let Some(t) = loaded_at {
            m.insert("last_good_loaded_at".into(), json!(t));
        }
    }
    host(EventName::ConfigInvalid, at, p)
}

/// A device whose variable pipeline did not load.
pub fn device_config_invalid(ups: &str, at: &Rfc3339, error: &str) -> Event {
    dev(
        EventName::DeviceConfigInvalid,
        ups,
        at,
        json!({"error": error}),
    )
}

/// A device command that reached the gate: done (`reason` is `None`) or
/// refused with a reason code.
pub fn device_command(
    ups: &str,
    at: &Rfc3339,
    command: &str,
    origin: &str,
    reason: Option<&str>,
) -> Event {
    let mut p = json!({
        "command": command,
        "origin": origin,
        "result": if reason.is_some() { "refused" } else { "ok" },
    });
    if let (Some(m), Some(r)) = (p.as_object_mut(), reason) {
        m.insert("reason".into(), json!(r));
    }
    dev(EventName::DeviceCommand, ups, at, p)
}

/// `self_test_started`: the device reports a self-test and its readings
/// are held. `origin` is who started it (`device` when rupsd did not).
pub fn self_test_started(ups: &str, at: &Rfc3339, origin: &str) -> Event {
    dev(
        EventName::SelfTestStarted,
        ups,
        at,
        json!({"origin": origin}),
    )
}

/// What a `self_test_finished` event says.
pub struct TestFinished<'a> {
    /// `ups.test.result` when the hold ended (null when unknown).
    pub result: Option<&'a str>,
    pub duration_s: u64,
    /// `flag_cleared`, `input_lost` or `cap`.
    pub ended: &'a str,
    /// The source's power when the hold ended.
    pub power: rupsd_types::Power,
    /// The device's low battery, announced during the hold, still holds.
    pub low_battery: bool,
}

/// `self_test_finished`: the hold of a self-test ended.
pub fn self_test_finished(ups: &str, at: &Rfc3339, f: &TestFinished<'_>) -> Event {
    let mut p = json!({
        "duration_s": f.duration_s,
        "ended": f.ended,
        "power": f.power,
        "battery_low": f.low_battery,
    });
    if let (Some(m), Some(r)) = (p.as_object_mut(), f.result) {
        m.insert("result".into(), json!(r));
    }
    dev(EventName::SelfTestFinished, ups, at, p)
}

pub fn state_write_failed(at: &Rfc3339, path: &str, error: &str) -> Event {
    host(
        EventName::StateWriteFailed,
        at,
        json!({"path": path, "error": error}),
    )
}

pub fn state_file_newer(at: &Rfc3339, found_v: u64, supported_v: u64) -> Event {
    host(
        EventName::StateFileNewer,
        at,
        json!({"found_v": found_v, "supported_v": supported_v}),
    )
}

/// `exit` is omitted, never null, when the process did not exit by itself.
pub fn hook_finished(
    at: &Rfc3339,
    hook: &str,
    trigger: rupsd_types::HookTrigger,
    result: rupsd_types::HookResult,
    exit: Option<i32>,
    http_status: Option<u16>,
    duration: Duration,
) -> Event {
    let mut p = json!({
        "hook": hook,
        "trigger": trigger.as_str(),
        "result": result.as_str(),
        "duration_ms": u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
    });
    if let (Some(m), Some(code)) = (p.as_object_mut(), exit) {
        m.insert("exit".into(), json!(code));
    }
    if let (Some(m), Some(status)) = (p.as_object_mut(), http_status) {
        m.insert("http_status".into(), json!(status));
    }
    host(EventName::HookFinished, at, p)
}

/// `hook_finished` of one run as it was reported: with the systemd job's
/// result (`unit_result`) for a hook that starts a unit.
pub fn hook_finished_report(
    at: &Rfc3339,
    hook: &str,
    trigger: rupsd_types::HookTrigger,
    r: &rupsd_types::HookReport,
) -> Event {
    let mut e = hook_finished(
        at,
        hook,
        trigger,
        r.result,
        r.exit,
        r.http_status,
        r.duration,
    );
    if let Some(u) = &r.unit_result {
        e.payload.insert("unit_result".into(), json!(u));
    }
    e
}

/// The host woke from suspend after `suspended` (`CLOCK_BOOTTIME` ran,
/// monotonic time did not).
pub fn host_resumed(at: &Rfc3339, suspended: Duration) -> Event {
    host(
        EventName::HostResumed,
        at,
        json!({"suspended_s": secs(suspended)}),
    )
}

/// A percentage rounded to whole numbers: a fraction is noise.
#[allow(clippy::cast_possible_truncation)]
fn round(f: f64) -> i64 {
    f.round() as i64
}

/// Seconds rounded to whole numbers.
fn whole_secs(d: Duration) -> i64 {
    i64::try_from((d.as_millis() + 500) / 1000).unwrap_or(i64::MAX)
}

/// What a policy decision means for the event stream.
#[derive(Debug, Clone, PartialEq)]
pub enum FromDecision {
    /// The decision fully determines this event.
    Event(Event),
    /// The decision is internal and publishes no event.
    NotAnEvent,
}

/// Map a policy decision (`ups` is the source name for device-scope events).
pub fn from_decision(d: &Decision, clock: &Clock) -> FromDecision {
    let at = clock.at();
    FromDecision::Event(match d {
        Decision::NoSource => no_source(&at),
        Decision::NoTrigger { source, detail } => no_trigger(source, &at, source, detail),
        Decision::CommsRestored { source, down_for_s } => comms_restored(
            source,
            &at,
            Duration::from_secs(u64::try_from(*down_for_s).unwrap_or(0)),
        ),
        Decision::SourceCritical {
            source,
            rule,
            value,
            limit,
        } => source_critical(source, &at, *rule, *value, *limit),
        Decision::ShutdownPending {
            reason,
            sources,
            grace,
            commit_at,
        } => {
            let names: Vec<&str> = sources.iter().map(|s| &**s).collect();
            shutdown_pending(&at, reason, &names, *grace, &clock.wall_of(*commit_at))
        }
        Decision::Cancelled { reason, after } => shutdown_cancelled(&at, reason, *after),
        Decision::Commit {
            boot_id,
            mode,
            reason,
            ..
        } => shutdown_committed(&at, reason, boot_id, *mode),
        Decision::OnBattery {
            source,
            charge,
            runtime,
        } => on_battery(source, &at, charge.map(round), runtime.map(whole_secs)),
        Decision::OutageConfirmed {
            source,
            on_battery_for,
            charge,
            runtime,
        } => outage_confirmed(
            source,
            &at,
            *on_battery_for,
            charge.map(round),
            runtime.map(whole_secs),
        ),
        Decision::OnLine {
            source,
            confirmed,
            on_battery_for,
        } => on_line(source, &at, *on_battery_for, *confirmed),
        Decision::LowBattery {
            source,
            ignored,
            charge,
        } => low_battery(source, &at, charge.map(round), *ignored),
        Decision::CommsLost {
            source,
            lifecycle,
            last_ok_age,
            last_power,
        } => {
            let cause = match lifecycle {
                LifecycleState::Recovering { cause } => Some(*cause),
                _ => None,
            };
            comms_lost(source, &at, lifecycle, cause, *last_ok_age, *last_power)
        }
        Decision::PreviousBootShutdown {
            reason,
            committed_at,
            prev_boot_id,
        } => previous_boot_shutdown(&at, reason, committed_at, prev_boot_id),
        Decision::Critical
        | Decision::Recovered
        | Decision::DryRunRecordCleared { .. }
        | Decision::Warning(_) => return FromDecision::NotAnEvent,
    })
}

#[cfg(test)]
mod tests;
