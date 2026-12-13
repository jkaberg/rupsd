//! Hooks (`actions.hooks`, the `hook_finished` event): the
//! triggers a user can hang a hook on, what a hook is told and how a run
//! ended, and what `status` shows of each. Nothing here says how a hook
//! is carried out: a backend is a name.
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{EventName, Power, Rfc3339};

/// What fires a hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookTrigger {
    OnBattery,
    OnLine,
    LowBattery,
    CommsLost,
    CommsRestored,
    ReplaceBattery,
    Overload,
    /// Staged: the shutdown countdown starts.
    ShutdownPending,
    /// Staged: a countdown is cancelled because supply returned.
    ShutdownCancelled,
    /// Staged: the shutdown is committed, before power-off.
    Shutdown,
}

impl HookTrigger {
    /// Every notify trigger, in the order of the settings table.
    pub const ALL: [HookTrigger; 7] = [
        HookTrigger::OnBattery,
        HookTrigger::OnLine,
        HookTrigger::LowBattery,
        HookTrigger::CommsLost,
        HookTrigger::CommsRestored,
        HookTrigger::ReplaceBattery,
        HookTrigger::Overload,
    ];

    /// The staged triggers: they run inside the shutdown path.
    pub const STAGED: [HookTrigger; 3] = [
        HookTrigger::ShutdownPending,
        HookTrigger::ShutdownCancelled,
        HookTrigger::Shutdown,
    ];

    /// A staged trigger.
    pub fn is_staged(self) -> bool {
        Self::STAGED.contains(&self)
    }

    /// The name used in `rupsd.yaml`, in `hook_finished` and in the
    /// environment of a hook. Five of them are event names.
    pub fn as_str(self) -> &'static str {
        match self {
            HookTrigger::OnBattery => EventName::OnBattery.as_str(),
            HookTrigger::OnLine => EventName::OnLine.as_str(),
            HookTrigger::LowBattery => EventName::LowBattery.as_str(),
            HookTrigger::CommsLost => EventName::CommsLost.as_str(),
            HookTrigger::CommsRestored => EventName::CommsRestored.as_str(),
            HookTrigger::ReplaceBattery => "replace_battery",
            HookTrigger::Overload => "overload",
            HookTrigger::ShutdownPending => EventName::ShutdownPending.as_str(),
            HookTrigger::ShutdownCancelled => EventName::ShutdownCancelled.as_str(),
            HookTrigger::Shutdown => "shutdown",
        }
    }

    pub fn parse(text: &str) -> Option<HookTrigger> {
        Self::ALL
            .into_iter()
            .chain(Self::STAGED)
            .find(|t| t.as_str() == text)
    }
}

/// How one run of a hook ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookResult {
    Ok,
    Failed,
    Timeout,
}

impl HookResult {
    pub fn as_str(self) -> &'static str {
        match self {
            HookResult::Ok => "ok",
            HookResult::Failed => "failed",
            HookResult::Timeout => "timeout",
        }
    }
}

/// What a hook is told about the transition that fired it. Values the
/// device supplied as text are never carried.
#[derive(Debug, Clone, PartialEq)]
pub struct HookEvent {
    pub trigger: HookTrigger,
    /// The configured device name; `None` for a host-wide event.
    pub device: Option<Arc<str>>,
    /// RFC 3339, UTC.
    pub timestamp: String,
    pub reason: String,
    /// The power-off action is not live (or the daemon is in dry-run).
    pub dry_run: bool,
    /// Seconds left to finish, for triggers that have a deadline.
    pub deadline_secs: Option<u64>,
    pub power: Option<Power>,
    /// Percent.
    pub charge: Option<i64>,
    /// Seconds.
    pub runtime: Option<i64>,
    pub on_battery_secs: Option<u64>,
    /// The configured `after` delay, for a hook that waited for it.
    pub after_s: Option<u64>,
    /// Made up by `rupsd hook test`.
    pub test: bool,
}

/// What a run of a hook left behind.
#[derive(Debug, Clone, PartialEq)]
pub struct HookReport {
    pub result: HookResult,
    /// The exit status, when the process exited by itself.
    pub exit: Option<i32>,
    pub duration: Duration,
    pub stdout: String,
    pub stderr: String,
    /// More output than the cap was dropped.
    pub truncated: bool,
    /// Why a run failed without an exit status (could not start, killed).
    pub note: Option<String>,
    /// The status code of the answer, for a hook that calls a URL.
    pub http_status: Option<u16>,
    /// The result of the job, for a hook that starts a unit:
    /// `done`, `failed`, `timeout`, `canceled`, `dependency`, `skipped`.
    pub unit_result: Option<String>,
}

/// Which backend a hook has, by name (`actions.hooks`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookBackend {
    Command,
    Http,
    Unit,
}

/// The last run of a hook as its `hook_finished` event told it
///: the event's fields and its time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookRun {
    pub result: HookResult,
    /// When the run ended (the event's time).
    pub at: Rfc3339,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit_result: Option<String>,
}

/// One configured hook as `status` and the policy payload show it
///. Never a secret: `target` is the command's
/// path, the unit's name, or the URL's scheme and host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookState {
    pub name: String,
    pub trigger: HookTrigger,
    pub backend: HookBackend,
    pub target: String,
    pub enabled: bool,
    /// `ok`, or why not: the detail of health `hook.<name>`.
    pub check: String,
    /// `null` until the hook has run since the daemon started.
    pub last_run: Option<HookRun>,
}
