//! `state.json` v1. Pure data; the I/O lives in `rupsd`.
use crate::{BootTime, CommitRecord, Power, Rfc3339};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// The format version this build reads and writes.
pub const STATE_VERSION: u32 = 1;

/// One source as persisted. Times are `CLOCK_BOOTTIME`, valid for the
/// same boot ID only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedSource {
    pub name: Arc<str>,
    pub key: String,
    pub power_value: u32,
    pub last_power: Power,
    #[serde(default)]
    pub on_battery_since: Option<BootTime>,
    #[serde(default)]
    pub last_ok: Option<BootTime>,
}

/// The time a hook-trigger condition (on battery, low battery, comms
/// lost) began on one device, `CLOCK_BOOTTIME`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedCondition {
    pub device: Arc<str>,
    /// A `HookTrigger` name.
    pub trigger: String,
    pub since: BootTime,
}

/// An `after` timer that already fired in the current outage.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PersistedFired {
    pub hook: String,
    pub device: Arc<str>,
    /// A `HookTrigger` name.
    pub trigger: String,
}

/// What the hook scheduler keeps across a restart in the same boot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedHooks {
    #[serde(default)]
    pub conditions: Vec<PersistedCondition>,
    #[serde(default)]
    pub fired: Vec<PersistedFired>,
}

impl PersistedHooks {
    pub fn is_empty(&self) -> bool {
        self.conditions.is_empty() && self.fired.is_empty()
    }
}

/// The shutdown countdown, kept so it has an identity after a restart in
/// the same boot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedCountdown {
    /// What the staged hooks of this countdown are keyed on.
    pub id: String,
    pub reason: String,
    /// `CLOCK_BOOTTIME` when it started.
    pub started: BootTime,
    /// The power-off mode fixed when it started.
    pub dry_run: bool,
    /// It ended without a commit and its `shutdown_cancelled` hooks may
    /// still be running: it is kept until they finished.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
}

/// One run of a staged hook, keyed on a countdown or a commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedStagedRun {
    pub hook: String,
    /// The countdown id, or the commit's key for a `shutdown` hook.
    pub key: String,
    /// A `HookTrigger` name.
    pub trigger: String,
    /// The run was started; a finished one also has a `result`.
    pub started: bool,
    #[serde(default)]
    pub result: Option<String>,
}

/// The commit the `shutdown` hooks belong to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedCommitHooks {
    pub key: String,
    /// The hooks were started but not awaited (battery nearly gone).
    pub no_wait: bool,
}

/// What the staged hooks keep across a restart in the same boot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedStaged {
    #[serde(default)]
    pub countdown: Option<PersistedCountdown>,
    #[serde(default)]
    pub commit: Option<PersistedCommitHooks>,
    #[serde(default)]
    pub runs: Vec<PersistedStagedRun>,
}

impl PersistedStaged {
    pub fn is_empty(&self) -> bool {
        self.countdown.is_none() && self.commit.is_none() && self.runs.is_empty()
    }
}

/// A self-test hold of one device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedHold {
    pub device: Arc<str>,
    /// `CLOCK_BOOTTIME` when the hold began.
    pub since: BootTime,
    /// `CLOCK_BOOTTIME` of the cap: a restart never extends it.
    pub ends_by: BootTime,
    /// Who started the test (`device` when rupsd did not).
    pub origin: String,
    /// The device's low battery was announced during the hold.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub low_battery: bool,
    /// The hold ended (input lost or cap) while the test still runs: no
    /// new hold starts until the device stops reporting it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub spent: bool,
}

/// The last accepted self-test start of one device, for the daily limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedTestStart {
    pub device: Arc<str>,
    /// `CLOCK_BOOTTIME` of the start; absent once the boot changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<BootTime>,
    /// Wall time of the start (Unix seconds): what a new boot measures by.
    pub wall: u64,
    pub origin: String,
}

/// What the self-test rules keep across a restart.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedSelfTest {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub holds: Vec<PersistedHold>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub starts: Vec<PersistedTestStart>,
}

impl PersistedSelfTest {
    pub fn is_empty(&self) -> bool {
        self.holds.is_empty() && self.starts.is_empty()
    }
}

/// The whole file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedState {
    pub v: u32,
    pub boot_id: String,
    pub written_at: Rfc3339,
    pub sources: Vec<PersistedSource>,
    #[serde(default)]
    pub commit: Option<CommitRecord>,
    /// Hook timers; added later, an older file has none.
    #[serde(default, skip_serializing_if = "PersistedHooks::is_empty")]
    pub hooks: PersistedHooks,
    /// Staged hooks; added later, an older file has none.
    #[serde(default, skip_serializing_if = "PersistedStaged::is_empty")]
    pub staged: PersistedStaged,
    /// Self-test holds and starts; added later, an older file has none.
    #[serde(default, skip_serializing_if = "PersistedSelfTest::is_empty")]
    pub self_test: PersistedSelfTest,
}

impl PersistedState {
    /// An empty state for `boot_id`; `written_at` is stamped on write.
    pub fn new(boot_id: impl Into<String>) -> Self {
        Self {
            v: STATE_VERSION,
            boot_id: boot_id.into(),
            written_at: Rfc3339(String::new()),
            sources: Vec::new(),
            commit: None,
            hooks: PersistedHooks::default(),
            staged: PersistedStaged::default(),
            self_test: PersistedSelfTest::default(),
        }
    }
}
