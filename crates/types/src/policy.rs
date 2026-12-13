//! Policy state, commit record and actions.
use crate::event::Rfc3339;
use crate::snapshot::Power;
use crate::time::BootTime;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Action stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    OnCritical,
    PreShutdown,
    PowerOff,
}

/// Result of an action's read-only `check()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    pub ok: bool,
    pub detail: String,
    pub checked_at: Rfc3339,
}

/// Failure of an action's `run()`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{detail}")]
pub struct ActionError {
    pub detail: String,
}

/// Per-action state in `PolicyState`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionState {
    pub name: Arc<str>,
    pub stage: Stage,
    pub enabled: bool,
    pub check: CheckResult,
}

/// Health of an adapter or output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthState {
    Ok,
    Degraded,
    Down,
}

/// Health with detail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Health {
    pub state: HealthState,
    pub detail: String,
}

/// Whether the source's device is talking to us.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Comms {
    Ok,
    Lost,
}

/// Policy view of one source (`PolicyState.sources`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceState {
    pub name: Arc<str>,
    pub power_value: u32,
    pub critical: bool,
    pub last_power: Power,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_battery_since: Option<BootTime>,
    pub comms: Comms,
    pub inactive_thresholds: Vec<String>,
    /// The device reports a self-test: its readings are not an outage, so
    /// the device's low battery and the charge and runtime thresholds do
    /// not start a countdown until the hold ends. Absent when none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<SourceHold>,
}

/// An active hold of one source (self-test).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceHold {
    /// `CLOCK_BOOTTIME` when it began.
    pub since: BootTime,
    /// `CLOCK_BOOTTIME` when it ends at the latest (the cap).
    pub ends_by: BootTime,
}

/// Running shutdown countdown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Countdown {
    pub reason: String,
    pub ends_at: BootTime,
}

/// Persisted progress of one action in a live commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionProgress {
    pub stage: Stage,
    pub attempts: u32,
    pub done: bool,
    #[serde(default)]
    pub last_error: Option<String>,
}

/// Commit record; JSON carries `mode: dry_run|live`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum CommitRecord {
    DryRun {
        boot_id: String,
        reason: String,
        committed_at: Rfc3339,
    },
    Live {
        boot_id: String,
        reason: String,
        committed_at: Rfc3339,
        /// `CLOCK_BOOTTIME` at the commit; valid for this boot only. The
        /// budget of the `shutdown` hooks counts from it, so a restart
        /// grants no fresh budget. Absent in a record of an older build.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committed_boottime: Option<BootTime>,
        /// The budget of the `shutdown` hooks, fixed once at the commit
        /// (milliseconds). A restart reads it and never asks the config
        /// again, so a reload cannot change what a commit waits for.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hook_budget_ms: Option<u64>,
        /// How often the early stage (hooks and earlier actions) was
        /// started for this commit, counted in the record before it runs.
        /// A daemon that keeps dying in it reruns it once at most.
        #[serde(default, skip_serializing_if = "is_zero")]
        early_starts: u32,
        actions: BTreeMap<String, ActionProgress>,
    },
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// Policy state published on `rupsd/<node>/policy`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PolicyState {
    pub sources: Vec<SourceState>,
    pub min_supplies: u32,
    #[serde(default)]
    pub countdown: Option<Countdown>,
    #[serde(default)]
    pub commit: Option<CommitRecord>,
    pub actions: Vec<ActionState>,
    pub health: BTreeMap<String, Health>,
    /// The configured hooks, in name order.
    /// Additive; absent is none.
    #[serde(default)]
    pub hooks: Vec<crate::HookState>,
    /// An outage would power this host off: the runner is live, or would
    /// leave dry-run now. Additive; absent is false.
    #[serde(default)]
    pub armed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The policy example, minus envelope and null entries.
    #[test]
    fn policy_matches_contract_example() {
        let ps = PolicyState {
            sources: vec![SourceState {
                name: "server".into(),
                power_value: 1,
                critical: false,
                last_power: Power::OnLine,
                on_battery_since: None,
                comms: Comms::Ok,
                inactive_thresholds: vec![],
                hold: None,
            }],
            min_supplies: 1,
            countdown: None,
            commit: None,
            actions: vec![ActionState {
                name: "poweroff".into(),
                stage: Stage::PowerOff,
                enabled: true,
                check: CheckResult {
                    ok: true,
                    detail: "CanPowerOff=yes".into(),
                    checked_at: Rfc3339("2026-12-09T09:00:00Z".into()),
                },
            }],
            health: BTreeMap::from([
                (
                    "mqtt".to_string(),
                    Health {
                        state: HealthState::Ok,
                        detail: String::new(),
                    },
                ),
                (
                    "hid".to_string(),
                    Health {
                        state: HealthState::Ok,
                        detail: String::new(),
                    },
                ),
            ]),
            hooks: vec![crate::HookState {
                name: "tell-me".into(),
                trigger: crate::HookTrigger::OnBattery,
                backend: crate::HookBackend::Http,
                target: "https://ntfy.example/...".into(),
                enabled: true,
                check: "ok".into(),
                last_run: Some(crate::HookRun {
                    result: crate::HookResult::Ok,
                    at: Rfc3339("2026-12-09T09:30:00Z".into()),
                    duration_ms: 412,
                    exit: None,
                    http_status: Some(200),
                    unit_result: None,
                }),
            }],
            armed: true,
        };
        let want = json!({"min_supplies":1,
         "sources":[{"name":"server","power_value":1,"critical":false,
          "last_power":"on_line","comms":"ok","inactive_thresholds":[]}],
         "countdown":null,"commit":null,"armed":true,
         "health":{"mqtt":{"state":"ok","detail":""},"hid":{"state":"ok","detail":""}},
         "actions":[{"name":"poweroff","stage":"power_off","enabled":true,
          "check":{"ok":true,"detail":"CanPowerOff=yes","checked_at":"2026-12-09T09:00:00Z"}}],
         "hooks":[{"name":"tell-me","trigger":"on_battery","backend":"http",
          "target":"https://ntfy.example/...","enabled":true,"check":"ok",
          "last_run":{"result":"ok","at":"2026-12-09T09:30:00Z","duration_ms":412,"http_status":200}}]});
        let got = serde_json::to_value(&ps).unwrap();
        assert_eq!(got, want);
        let back: PolicyState = serde_json::from_value(got).unwrap();
        assert_eq!(back, ps);
    }

    #[test]
    fn comms_strings() {
        assert_eq!(serde_json::to_value(Comms::Ok).unwrap(), "ok");
        assert_eq!(serde_json::to_value(Comms::Lost).unwrap(), "lost");
    }

    #[test]
    fn structural_fields_are_null_when_empty() {
        let p = ActionProgress {
            stage: Stage::PowerOff,
            attempts: 1,
            done: false,
            last_error: None,
        };
        let v = serde_json::to_value(&p).unwrap();
        // Fixed fields of a structured object are present, null when empty.
        assert_eq!(v.get("last_error"), Some(&serde_json::Value::Null));
        assert_eq!(serde_json::from_value::<ActionProgress>(v).unwrap(), p);
    }

    #[test]
    fn commit_record_mode() {
        let dry = CommitRecord::DryRun {
            boot_id: "b".into(),
            reason: "r".into(),
            committed_at: Rfc3339("2026-12-09T00:00:00Z".into()),
        };
        let v = serde_json::to_value(&dry).unwrap();
        assert_eq!(v["mode"], "dry_run");
        assert_eq!(v["boot_id"], "b");
        let live = CommitRecord::Live {
            boot_id: "b".into(),
            reason: "r".into(),
            committed_at: Rfc3339("2026-12-09T00:00:00Z".into()),
            committed_boottime: None,
            hook_budget_ms: None,
            early_starts: 0,
            actions: BTreeMap::new(),
        };
        let v = serde_json::to_value(&live).unwrap();
        assert_eq!(v["mode"], "live");
        assert_eq!(serde_json::from_value::<CommitRecord>(v).unwrap(), live);
    }
}
