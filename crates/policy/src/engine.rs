//! Skeleton: sources, `power_value`, `min_supplies`, critical edge.
use rupsd_types::{
    BootTime, CommitRecord, Comms, Countdown, DeviceKey, DeviceView, Flag, LifecycleState,
    PolicyState, Power, Provenance, Rfc3339, Scalar, SourceInput, SourceSettings, SourceState,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

pub const DEFAULT_CHARGE_LOW: u32 = 30;
pub const DEFAULT_STALE_AFTER: Duration = Duration::from_secs(15);
pub const DEFAULT_RUNTIME_LOW: Duration = Duration::from_secs(300);
pub const DEFAULT_DEADTIME: Duration = Duration::from_secs(30);
pub const DEFAULT_OB_CONFIRM: Duration = Duration::from_secs(5);
pub const DEFAULT_SETTLE: Duration = Duration::from_secs(10);
pub const DEFAULT_THRESHOLD_HOLD: Duration = Duration::from_secs(5);
/// Upper bound of `policy.deadtime`.
pub const MAX_DEADTIME: Duration = Duration::from_secs(300);
pub const DEFAULT_LB_DEBOUNCE: Duration = Duration::from_secs(3);
/// `actions.poweroff.host_stop_time`'s default, with no stop hooks.
pub const DEFAULT_HOLD_FLOOR: Duration = Duration::from_secs(60);

const CHARGE: &str = "battery.charge";
const RUNTIME: &str = "battery.runtime";

#[derive(Debug, Clone, PartialEq)]
pub struct PolicyConfig {
    /// Configured `min_supplies` (validated 1-16 at config load).
    pub min_supplies: Option<u32>,
    /// Sources named in YAML with their `power_value` (`None`: named without
    /// one). Known at construction, expected at every boot.
    pub sources: BTreeMap<Arc<str>, Option<u32>>,
    /// Per-device `charge_low` overrides; others use `charge_low`.
    pub source_charge_low: BTreeMap<Arc<str>, u32>,
    pub charge_low: u32,
    pub stale_after: Duration,
    /// Host `policy.runtime_low`.
    pub runtime_low: Duration,
    /// Per-device `runtime_low` overrides.
    pub source_runtime_low: BTreeMap<Arc<str>, Duration>,
    pub deadtime: Duration,
    pub ob_confirm: Duration,
    pub settle: Duration,
    pub threshold_hold: Duration,
    pub lb_debounce: Duration,
    /// Per-device `lb_debounce` for configured names; used before the device
    /// joined. Others use `lb_debounce`.
    pub source_lb_debounce: BTreeMap<Arc<str>, Duration>,
    /// Configured names whose user layer sets `status.ignore_device_lb`; a
    /// device's own `SourceSettings` adds to it.
    pub ignore_device_lb: BTreeSet<Arc<str>>,
    pub max_on_battery: Option<Duration>,
    pub blind_on_line_after: Option<Duration>,
    /// Canonical names whose `derived` values may feed a threshold.
    pub accept_derived: BTreeSet<Arc<str>>,
    /// How long a restored source with an expired `deadtime` waits for one
    /// fresh read (`hid.claim_deadline` plus one poll, given by the caller).
    pub restore_wait: Duration,
    /// `policy.grace`: critical to commit.
    pub grace: Duration,
    /// The runtime floor that applies while a source's readings are held
    /// (`Input::Hold`): at or below it the runtime rule fires anyway. The
    /// time the host needs to stop plus what its stop hooks may take.
    pub hold_floor: Duration,
    /// The kernel boot ID of this run.
    pub boot_id: String,
    /// The runner's mode: `true` only with `actions.poweroff.enabled` and a
    /// passed check. A `Commit` carries it; the default is dry-run.
    pub live: bool,
}

impl Default for PolicyConfig {
    /// The documented defaults, nothing configured.
    fn default() -> Self {
        PolicyConfig {
            min_supplies: None,
            sources: BTreeMap::new(),
            source_charge_low: BTreeMap::new(),
            charge_low: DEFAULT_CHARGE_LOW,
            stale_after: DEFAULT_STALE_AFTER,
            runtime_low: DEFAULT_RUNTIME_LOW,
            source_runtime_low: BTreeMap::new(),
            deadtime: DEFAULT_DEADTIME,
            ob_confirm: DEFAULT_OB_CONFIRM,
            settle: DEFAULT_SETTLE,
            threshold_hold: DEFAULT_THRESHOLD_HOLD,
            lb_debounce: DEFAULT_LB_DEBOUNCE,
            source_lb_debounce: BTreeMap::new(),
            ignore_device_lb: BTreeSet::new(),
            max_on_battery: None,
            blind_on_line_after: None,
            accept_derived: BTreeSet::new(),
            restore_wait: Duration::ZERO,
            grace: Duration::ZERO,
            hold_floor: DEFAULT_HOLD_FLOOR,
            boot_id: String::new(),
            live: false,
        }
    }
}

/// A config that can never work; the loader reports it at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// `min_supplies` exceeds the sum of configured `power_value`s.
    UnsatisfiableMinSupplies {
        min: u32,
        sum: u32,
    },
    /// `deadtime` below `stale_after`: comms are lost before it can count.
    DeadtimeBelowStale {
        deadtime: Duration,
        stale_after: Duration,
    },
    DeadtimeAboveMax {
        deadtime: Duration,
        max: Duration,
    },
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsatisfiableMinSupplies { min, sum } => write!(
                f,
                "min_supplies {min} exceeds the sum of configured power_value {sum}; it can never be met"
            ),
            Self::DeadtimeBelowStale {
                deadtime,
                stale_after,
            } => write!(
                f,
                "deadtime {deadtime:?} is below stale_after {stale_after:?}; comms are lost before deadtime can start counting"
            ),
            Self::DeadtimeAboveMax { deadtime, max } => {
                write!(f, "deadtime {deadtime:?} exceeds the maximum {max:?}")
            }
        }
    }
}

impl std::error::Error for ConfigError {}

impl PolicyConfig {
    /// Sum of the configured `power_value`s.
    pub(crate) fn power_sum(&self) -> u32 {
        self.sources.values().flatten().sum()
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.deadtime < self.stale_after {
            return Err(ConfigError::DeadtimeBelowStale {
                deadtime: self.deadtime,
                stale_after: self.stale_after,
            });
        }
        if self.deadtime > MAX_DEADTIME {
            return Err(ConfigError::DeadtimeAboveMax {
                deadtime: self.deadtime,
                max: MAX_DEADTIME,
            });
        }
        match self.min_supplies {
            Some(min) if min > self.power_sum() => Err(ConfigError::UnsatisfiableMinSupplies {
                min,
                sum: self.power_sum(),
            }),
            _ => Ok(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    SourceJoined(SourceInput),
    SourceRespawned(SourceInput),
    SourceUpdated(SourceInput),
    SourceForgotten(Arc<str>),
    /// Persisted source state, same boot ID only.
    Restore(Restored),
    /// A forced shutdown was requested; latched.
    ForceShutdown,
    /// The commit record found in `state.json` at startup.
    RestoreCommit(CommitRecord),
    /// The runner's mode changed: it leaves dry-run on the
    /// first passing action check, which can come after startup.
    Mode(CommitMode),
    /// A reload: the thresholds and timings change, nothing else.
    Reconfigure(PolicyConfig),
    /// Time jumped (the host slept): every reading held so far is stale.
    /// Comms-loss timing restarts from this step, and nothing decided on
    /// the old readings acts until a source has a reading taken after it
    /// (or `deadtime` has run out from here). A live commit stands.
    ReadingsStale,
    /// The runner leaves dry-run while a countdown runs: the mode becomes
    /// live, the countdown ends (`Cancelled`) and a fresh one starts in the
    /// same step (`ShutdownPending`) with the old start and deadline, since
    /// a countdown keeps the mode it started in. When the deadline
    /// has passed the commit follows in the same step. Nothing happens
    /// without a countdown (send `Mode` then), and a commit is never touched.
    RestartCountdown,
    /// The source's readings are, or stop being, a self-test and not an
    /// outage (`on`). While held, the device's low battery and the charge
    /// and runtime thresholds do not make it critical; time on battery,
    /// comms loss and a runtime at or below `hold_floor` still do. What
    /// was held when the hold ends counts at once. Kept for a source that
    /// has not joined yet.
    Hold {
        source: Arc<str>,
        on: bool,
    },
    Tick,
}

/// What a restart restores for one source.
#[derive(Debug, Clone, PartialEq)]
pub struct Restored {
    pub name: Arc<str>,
    pub last_power: Power,
    pub on_battery_since: Option<BootTime>,
    pub last_ok: Option<BootTime>,
    /// The restore's own time reference (process start), not the step time.
    pub since: BootTime,
}

/// Which rule made a source critical.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    DeviceLb,
    Charge,
    Runtime,
    MaxOnBattery,
    CommsLost,
    Forced,
}

impl Rule {
    /// The `source_critical` rule name.
    pub fn as_str(self) -> &'static str {
        match self {
            Rule::DeviceLb => "device_lb",
            Rule::Charge => "charge",
            Rule::Runtime => "runtime",
            Rule::MaxOnBattery => "max_on_battery",
            Rule::CommsLost => "comms_lost",
            Rule::Forced => "forced",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Warning {
    MonitoredOnly {
        source: Arc<str>,
    },
    AssumedSupply {
        source: Arc<str>,
    },
    /// `min_supplies` is 0: no source feeds this host; never Critical. Once.
    NoSupplyingSource,
    /// `SourceForgotten` for a YAML-named source: removing it needs a config change.
    ForgetRefused {
        source: Arc<str>,
    },
    /// `min_supplies` exceeds the sum of `power_value`s: supply loss is
    /// undecidable, never Critical. Once.
    UnsatisfiableMinSupplies {
        min: u32,
        sum: u32,
    },
}

/// Whether a `Commit` is acted on (`Live`) or only logged (`DryRun`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitMode {
    DryRun,
    Live,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    Critical,
    Recovered,
    /// Event `shutdown_pending`: the countdown started (fires with grace 0).
    ShutdownPending {
        reason: String,
        sources: Vec<Arc<str>>,
        grace: Duration,
        commit_at: BootTime,
    },
    /// Event `shutdown_cancelled`: mains returned before the commit point.
    Cancelled {
        reason: String,
        after: Duration,
    },
    /// `Commit`; at most one live per boot, never cancelled.
    Commit {
        boot_id: String,
        mode: CommitMode,
        reason: String,
        at: BootTime,
    },
    /// Event `previous_boot_shutdown`: a record of another boot, cleared.
    /// A dry-run record of this boot found at startup: cleared, never
    /// resumed live.
    DryRunRecordCleared {
        reason: String,
        committed_at: Rfc3339,
    },
    PreviousBootShutdown {
        reason: String,
        committed_at: Rfc3339,
        prev_boot_id: String,
    },
    Warning(Warning),
    /// Event `source_critical`; `value` and `limit` in percent or seconds.
    SourceCritical {
        source: Arc<str>,
        rule: Rule,
        value: Option<i64>,
        limit: Option<i64>,
    },
    /// Event `on_battery`: the first raw on-battery sample.
    /// `charge` (percent) and `runtime` are what the same snapshot held.
    OnBattery {
        source: Arc<str>,
        charge: Option<f64>,
        runtime: Option<Duration>,
    },
    /// Event `outage_confirmed`; `on_battery_for` counts from the engine's
    /// `on_battery_since`, which a restore keeps.
    OutageConfirmed {
        source: Arc<str>,
        on_battery_for: Duration,
        charge: Option<f64>,
        runtime: Option<Duration>,
    },
    /// Event `on_line`: first raw on-line sample after on battery.
    OnLine {
        source: Arc<str>,
        confirmed: bool,
        on_battery_for: Duration,
    },
    /// Event `low_battery`: the device flag held `lb_debounce`.
    LowBattery {
        source: Arc<str>,
        ignored: bool,
        charge: Option<f64>,
    },
    /// Event `comms_lost` (edge). `last_ok_age` uses the engine-owned
    /// `last_ok`; `last_power` is the engine's.
    CommsLost {
        source: Arc<str>,
        lifecycle: LifecycleState,
        last_ok_age: Option<Duration>,
        last_power: Power,
    },
    /// Event `no_source`: `settle` passed with zero sources. Once.
    NoSource,
    /// Event `no_trigger`: the source has no active trigger.
    NoTrigger {
        source: Arc<str>,
        detail: String,
    },
    /// Event `comms_restored`: first good read after `comms_lost`.
    CommsRestored {
        source: Arc<str>,
        down_for_s: i64,
    },
}

#[derive(Debug, Clone, PartialEq)]
struct Source {
    name: Arc<str>,
    power_value: u32,
    charge_low: u32,
    view: DeviceView,
    critical: bool,
    rule: Option<Rule>,
    last_power: Power,
    on_battery_since: Option<BootTime>,
    comms: Comms,
    runtime_low: Duration,
    ignore_lb: bool,
    lb_debounce: Duration,
    /// The device's own values, kept for `Reconfigure`.
    set: SourceSettings,
    first_seen: Option<BootTime>,
    restored_at: Option<BootTime>,
    fresh: bool,
    /// Set by `ReadingsStale`: readings read before this are stale.
    stale_at: Option<BootTime>,
    lb_since: Option<BootTime>,
    /// First on-line sample of the current on-line run.
    on_line_since: Option<BootTime>,
    charge_since: Option<BootTime>,
    runtime_since: Option<BootTime>,
    /// Runtime at or below the hold floor, on battery.
    floor_since: Option<BootTime>,
    confirmed: bool,
    lb_announced: bool,
    comms_announced: bool,
    /// When the announced comms loss began (for `comms_restored`).
    down_from: Option<BootTime>,
    /// Engine-owned: never moves back, never cleared by a respawned view.
    last_ok: Option<BootTime>,
    /// Newest snapshot `read_at` whose power state was applied.
    last_read: Option<BootTime>,
    /// Charge and runtime of the last fresh snapshot, for event context.
    ev_charge: Option<f64>,
    ev_runtime: Option<Duration>,
    lb_known: bool,
    no_trigger: bool,
    inactive: Vec<String>,
}

/// Policy state; `step` consumes it and returns the next one.
#[derive(Debug, Clone, PartialEq)]
pub struct Engine {
    config: PolicyConfig,
    sources: BTreeMap<Arc<str>, Source>,
    min_supplies: u32,
    supplied: bool,
    no_supply_warned: bool,
    /// Set by `new` when `validate` fails; never cleared.
    unsatisfiable: Option<(u32, u32)>,
    unsatisfiable_warned: bool,
    /// First `now` seen: the boot reference for `no_source`.
    started: Option<BootTime>,
    no_source_warned: bool,
    forced: bool,
    forced_announced: bool,
    countdown: Option<CountdownState>,
    /// A countdown was running when the readings went stale: its deadline
    /// may have passed in the sleep.
    resumed: bool,
    committed: Option<Committed>,
    /// Runner mode, from `config.live` until `Input::Mode`.
    live: bool,
    /// Sources whose readings are held (`Input::Hold`), joined or not.
    held: BTreeSet<Arc<str>>,
}

#[derive(Debug, Clone, PartialEq)]
struct CountdownState {
    reason: String,
    started: BootTime,
    ends_at: BootTime,
}

/// The engine's view of this run's commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitInfo {
    pub mode: CommitMode,
    pub reason: String,
    pub boot_id: String,
    pub at: BootTime,
}

#[derive(Debug, Clone, PartialEq)]
struct Committed {
    mode: CommitMode,
    reason: String,
    at: BootTime,
}

impl Source {
    fn new(config: &PolicyConfig, name: Arc<str>, power_value: u32, view: DeviceView) -> Self {
        let mut s = Source {
            power_value,
            charge_low: config.charge_low,
            runtime_low: config.runtime_low,
            ignore_lb: false,
            lb_debounce: config.lb_debounce,
            set: SourceSettings::default(),
            name,
            view,
            critical: false,
            rule: None,
            last_power: Power::Unknown,
            on_battery_since: None,
            comms: Comms::Lost,
            first_seen: None,
            restored_at: None,
            fresh: false,
            stale_at: None,
            lb_since: None,
            charge_since: None,
            runtime_since: None,
            floor_since: None,
            confirmed: false,
            lb_announced: false,
            on_line_since: None,
            comms_announced: false,
            down_from: None,
            last_ok: None,
            last_read: None,
            ev_charge: None,
            ev_runtime: None,
            lb_known: false,
            no_trigger: false,
            inactive: vec![],
        };
        s.apply(config, &SourceSettings::default());
        s
    }

    /// The source's own value, else the configured name's, else the host's.
    /// Only the values change; a running hold keeps its start.
    fn apply(&mut self, config: &PolicyConfig, set: &SourceSettings) {
        self.set = set.clone();
        let name = &self.name;
        self.charge_low = set
            .charge_low
            .or_else(|| config.source_charge_low.get(name).copied())
            .unwrap_or(config.charge_low);
        self.runtime_low = set
            .runtime_low
            .or_else(|| config.source_runtime_low.get(name).copied())
            .unwrap_or(config.runtime_low);
        self.lb_debounce = set
            .lb_debounce
            .or_else(|| config.source_lb_debounce.get(name).copied())
            .unwrap_or(config.lb_debounce);
        self.ignore_lb = set.ignore_lb || config.ignore_device_lb.contains(name);
    }
}

pub(crate) fn empty_view(
    name: &Arc<str>,
    lifecycle: LifecycleState,
    last_ok: Option<BootTime>,
) -> DeviceView {
    DeviceView {
        name: name.clone(),
        key: DeviceKey(String::new()),
        lifecycle,
        snapshot: None,
        last_ok,
        profile: None,
    }
}

fn scalar_f64(v: &Scalar) -> Option<f64> {
    match v {
        Scalar::Int(i) => Some(*i as f64),
        Scalar::Float(f) => Some(*f),
        _ => None,
    }
}

fn secs(d: Duration) -> i64 {
    i64::try_from(d.as_secs()).unwrap_or(i64::MAX)
}

fn comms_of(
    view: &DeviceView,
    last_ok: Option<BootTime>,
    now: BootTime,
    stale_after: Duration,
) -> Comms {
    match view.lifecycle {
        LifecycleState::Lost | LifecycleState::NeedsIntervention { .. } => return Comms::Lost,
        _ => {}
    }
    match last_ok {
        Some(ok) if now.saturating_duration_since(ok) <= stale_after => Comms::Ok,
        _ => Comms::Lost,
    }
}

impl Engine {
    pub fn new(config: PolicyConfig) -> Self {
        let configured =
            config.min_supplies.is_some() || config.sources.values().any(Option::is_some);
        let mut sources = BTreeMap::new();
        for (name, pv) in &config.sources {
            let power_value = if configured { pv.unwrap_or(0) } else { 1 };
            sources.insert(
                name.clone(),
                Source::new(
                    &config,
                    name.clone(),
                    power_value,
                    empty_view(name, LifecycleState::Lost, None),
                ),
            );
        }
        let sum = sources.values().map(|s| s.power_value).sum();
        let min_supplies = config.min_supplies.unwrap_or(sum);
        let unsatisfiable = match config.validate() {
            Err(ConfigError::UnsatisfiableMinSupplies { min, sum }) => Some((min, sum)),
            // Timing errors are the loader's to reject; the engine still runs.
            Err(_) | Ok(()) => None,
        };
        Engine {
            unsatisfiable,
            unsatisfiable_warned: false,
            started: None,
            no_source_warned: false,
            forced: false,
            forced_announced: false,
            countdown: None,
            resumed: false,
            committed: None,
            live: config.live,
            held: BTreeSet::new(),
            config,
            sources,
            min_supplies,
            supplied: true,
            no_supply_warned: false,
        }
    }

    /// From config only: any `power_value` or `min_supplies` set.
    fn configured(&self) -> bool {
        self.config.min_supplies.is_some() || self.config.sources.values().any(Option::is_some)
    }

    fn sum_power_values(&self) -> u32 {
        self.sources.values().map(|s| s.power_value).sum()
    }

    /// Deterministic: same state and input give the same result.
    pub fn step(mut self, input: Input, now: BootTime) -> (Engine, Vec<Decision>) {
        let mut out = Vec::new();
        self.started.get_or_insert(now);
        match input {
            Input::SourceJoined(i) | Input::SourceRespawned(i) | Input::SourceUpdated(i) => {
                let name = i.name.clone();
                if let Some(s) = self.sources.get_mut(&i.name) {
                    s.view = i.view;
                    s.apply(&self.config, &i.settings);
                } else {
                    self.join(i, &mut out);
                }
                if let Some(s) = self.sources.get_mut(&name)
                    && let (Some(at), Some(snap)) = (s.restored_at, s.view.snapshot.as_ref())
                    && snap.read_at >= at
                {
                    s.fresh = true;
                }
            }
            Input::Restore(r) => {
                if !self.sources.contains_key(&r.name) {
                    let view = empty_view(&r.name, LifecycleState::Connecting, r.last_ok);
                    self.join(
                        SourceInput {
                            name: r.name.clone(),
                            view,
                            settings: SourceSettings::default(),
                        },
                        &mut out,
                    );
                }
                if let Some(s) = self.sources.get_mut(&r.name) {
                    s.last_ok = s.last_ok.max(r.last_ok);
                    if s.view.snapshot.is_none() && matches!(s.view.lifecycle, LifecycleState::Lost)
                    {
                        s.view.lifecycle = LifecycleState::Connecting;
                    }
                    // A read from this process already applied wins over
                    // the persisted state.
                    let applied = s.last_read.is_some_and(|l| l >= r.since);
                    if !applied {
                        s.last_power = r.last_power;
                        s.on_battery_since = r.on_battery_since;
                    }
                    s.restored_at = Some(r.since);
                    s.fresh = applied;
                }
            }
            // A forced shutdown never clears: latched, host-level.
            Input::ForceShutdown => self.forced = true,
            Input::SourceForgotten(name) => {
                if self.config.sources.contains_key(&name) {
                    out.push(Decision::Warning(Warning::ForgetRefused { source: name }));
                } else if self.sources.remove(&name).is_some() && !self.configured() {
                    self.min_supplies = self.sum_power_values();
                }
            }
            Input::Mode(m) => {
                self.live = m == CommitMode::Live;
                // Leaving dry-run while a dry-run commit is
                // held and unsupplied: clear it, a fresh countdown follows
                // (shutdown() below). A live commit is never touched.
                if self.live
                    && self
                        .committed
                        .as_ref()
                        .is_some_and(|c| c.mode == CommitMode::DryRun)
                {
                    self.committed = None;
                }
            }
            Input::RestoreCommit(rec) => self.restore_commit(rec, now, &mut out),
            Input::Reconfigure(c) => self.reconfigure(c),
            Input::ReadingsStale => {
                for s in self.sources.values_mut() {
                    s.stale_at = Some(now);
                }
                self.resumed = self.countdown.is_some();
            }
            Input::RestartCountdown => {
                if let Some(c) = self.countdown.take() {
                    out.push(Decision::Cancelled {
                        reason: c.reason.clone(),
                        after: now.saturating_duration_since(c.started),
                    });
                    // The runner leaves dry-run in this same step, so no
                    // commit can fall between the two modes. The fresh
                    // countdown keeps the start and the deadline: leaving
                    // dry-run never buys the outage more time.
                    self.live = true;
                    out.push(Decision::ShutdownPending {
                        reason: c.reason.clone(),
                        sources: self
                            .sources
                            .values()
                            .filter(|s| s.critical)
                            .map(|s| s.name.clone())
                            .collect(),
                        grace: self.config.grace,
                        commit_at: c.ends_at,
                    });
                    self.countdown = Some(c);
                }
            }
            Input::Hold { source, on } => {
                if on {
                    self.held.insert(source);
                } else {
                    self.held.remove(&source);
                }
            }
            Input::Tick => {}
        }
        self.evaluate(now, &mut out);
        (self, out)
    }

    /// Swap the thresholds and timings. What names the source set (`sources`,
    /// `min_supplies`) and what belongs to this run (`boot_id`, `live`,
    /// `restore_wait`) stays. A running hold keeps its start: only the length
    /// it is measured against changes.
    fn reconfigure(&mut self, mut new: PolicyConfig) {
        let old = &self.config;
        new.min_supplies = old.min_supplies;
        new.sources = old.sources.clone();
        new.boot_id = old.boot_id.clone();
        new.live = old.live;
        new.restore_wait = old.restore_wait;
        self.config = new;
        for s in self.sources.values_mut() {
            let set = s.set.clone();
            s.apply(&self.config, &set);
        }
    }

    fn join(&mut self, i: SourceInput, out: &mut Vec<Decision>) {
        let configured = self.configured();
        let power_value = if configured {
            out.push(Decision::Warning(Warning::MonitoredOnly {
                source: i.name.clone(),
            }));
            0
        } else {
            1
        };
        let mut src = Source::new(&self.config, i.name.clone(), power_value, i.view);
        src.apply(&self.config, &i.settings);
        src.comms = Comms::Ok;
        self.sources.insert(i.name.clone(), src);
        if !configured {
            if self.sources.len() > 1 {
                out.push(Decision::Warning(Warning::AssumedSupply { source: i.name }));
            }
            self.min_supplies = self.sum_power_values();
        }
    }

    /// A record of another boot is logged and cleared, never run; a
    /// dry-run record is never resumed live; a live one of this boot resumes.
    fn restore_commit(&mut self, rec: CommitRecord, now: BootTime, out: &mut Vec<Decision>) {
        let (boot_id, reason, committed_at, live) = match &rec {
            CommitRecord::Live {
                boot_id,
                reason,
                committed_at,
                ..
            } => (boot_id.clone(), reason.clone(), committed_at.clone(), true),
            CommitRecord::DryRun {
                boot_id,
                reason,
                committed_at,
            } => (boot_id.clone(), reason.clone(), committed_at.clone(), false),
        };
        // An unknown (empty) boot id never matches any record.
        if self.config.boot_id.is_empty() || boot_id != self.config.boot_id {
            out.push(Decision::PreviousBootShutdown {
                reason,
                committed_at,
                prev_boot_id: boot_id,
            });
        } else if !live {
            out.push(Decision::DryRunRecordCleared {
                reason,
                committed_at,
            });
        } else if !self.live_committed() {
            self.countdown = None;
            self.committed = Some(Committed {
                mode: CommitMode::Live,
                reason: reason.clone(),
                at: now,
            });
            out.push(Decision::Commit {
                boot_id,
                mode: CommitMode::Live,
                reason,
                at: now,
            });
        }
    }

    fn live_committed(&self) -> bool {
        self.committed
            .as_ref()
            .is_some_and(|c| c.mode == CommitMode::Live)
    }

    fn evaluate(&mut self, now: BootTime, out: &mut Vec<Decision>) {
        self.evaluate_supply(now, out);
        self.shutdown(now, out);
    }

    /// Countdown and commit. Only returns decisions.
    fn shutdown(&mut self, now: BootTime, out: &mut Vec<Decision>) {
        if self.live_committed() {
            // Nothing cancels a live commit; one per boot.
            return;
        }
        let waiting = !self.forced && self.awaiting_readings(now);
        if self.supplied {
            // A source stays critical until on-line has held
            // for `ob_confirm` (eval_source), so `supplied` is already
            // debounced.
            self.committed = None;
            self.resumed = false;
            if let Some(c) = self.countdown.take() {
                out.push(Decision::Cancelled {
                    reason: c.reason,
                    after: now.saturating_duration_since(c.started),
                });
            }
            return;
        }
        if self.committed.is_some() {
            return;
        }
        if self.countdown.is_none() {
            let reason = self.reason();
            let ends_at = now.checked_add(self.config.grace).unwrap_or(now);
            out.push(Decision::ShutdownPending {
                reason: reason.clone(),
                sources: self
                    .sources
                    .values()
                    .filter(|s| s.critical)
                    .map(|s| s.name.clone())
                    .collect(),
                grace: self.config.grace,
                commit_at: ends_at,
            });
            self.countdown = Some(CountdownState {
                reason,
                started: now,
                ends_at,
            });
        }
        if let Some(c) = &self.countdown
            && now >= c.ends_at
            && !waiting
        {
            let reason = c.reason.clone();
            let mode = if self.live {
                CommitMode::Live
            } else {
                CommitMode::DryRun
            };
            self.countdown = None;
            self.resumed = false;
            self.committed = Some(Committed {
                mode,
                reason: reason.clone(),
                at: now,
            });
            out.push(Decision::Commit {
                boot_id: self.config.boot_id.clone(),
                mode,
                reason,
                at: now,
            });
        }
    }

    /// A source whose readings went stale (`ReadingsStale`) has not yet
    /// delivered a new one, and `deadtime` has not run out from then: a
    /// deadline that passed meanwhile does not commit on old data. Nor
    /// does it while a fresh on-line reading is still being confirmed
    /// (a source stays critical until on-line has held `ob_confirm`).
    fn awaiting_readings(&self, now: BootTime) -> bool {
        self.sources.values().any(|s| {
            s.stale_at
                .is_some_and(|at| now.saturating_duration_since(at) < self.config.deadtime)
                || (self.resumed && s.critical && s.last_power == Power::OnLine)
        })
    }

    fn reason(&self) -> String {
        if self.forced {
            return "forced shutdown".into();
        }
        let parts: Vec<String> = self
            .sources
            .values()
            .filter(|s| s.critical)
            .map(|s| match s.rule {
                Some(r) => format!("{}: {}", s.name, r.as_str()),
                None => s.name.to_string(),
            })
            .collect();
        if parts.is_empty() {
            "supply lost".into()
        } else {
            parts.join(", ")
        }
    }

    fn evaluate_supply(&mut self, now: BootTime, out: &mut Vec<Decision>) {
        let boot_settled = self
            .started
            .is_some_and(|st| now.saturating_duration_since(st) >= self.config.settle);
        for s in self.sources.values_mut() {
            let held = self.held.contains(&s.name);
            eval_source(&self.config, s, now, boot_settled, self.forced, held, out);
        }
        if self.sources.is_empty() {
            if boot_settled && !self.no_source_warned {
                self.no_source_warned = true;
                out.push(Decision::NoSource);
            }
        } else {
            self.no_source_warned = false;
        }
        if self.forced {
            if !self.forced_announced {
                self.forced_announced = true;
                self.supplied = false;
                out.push(Decision::Critical);
            }
            return;
        }
        let live: u32 = self
            .sources
            .values()
            .filter(|s| !s.critical)
            .map(|s| s.power_value)
            .sum();
        if let Some((min, sum)) = self.unsatisfiable {
            // Undecidable: warn once, never Critical.
            if !self.unsatisfiable_warned {
                self.unsatisfiable_warned = true;
                out.push(Decision::Warning(Warning::UnsatisfiableMinSupplies {
                    min,
                    sum,
                }));
            }
            return;
        }
        if self.min_supplies == 0 {
            // No source feeds this host: never Critical, warn once.
            if !self.no_supply_warned {
                self.no_supply_warned = true;
                out.push(Decision::Warning(Warning::NoSupplyingSource));
            }
        } else {
            self.no_supply_warned = false;
        }
        let supplied = live >= self.min_supplies;
        if supplied != self.supplied {
            self.supplied = supplied;
            out.push(if supplied {
                Decision::Recovered
            } else {
                Decision::Critical
            });
        }
    }

    /// The host is supplied while the summed `power_value` of non-critical
    /// sources is at least `min_supplies`.
    pub fn supplied(&self) -> bool {
        self.supplied
    }

    /// Some source has no active trigger: the action must stay in dry-run.
    pub fn refuse_leave_dry_run(&self) -> bool {
        self.sources.values().any(|s| s.no_trigger)
    }

    /// The rule behind each critical source, in source order.
    pub fn critical_rules(&self) -> Vec<Rule> {
        self.sources
            .values()
            .filter(|s| s.critical)
            .filter_map(|s| s.rule)
            .collect()
    }

    pub fn min_supplies(&self) -> u32 {
        self.min_supplies
    }

    /// Projection for the fields that exist now; actions, health,
    /// countdown and commit are filled by their owners.
    pub fn policy_state(&self) -> PolicyState {
        self.policy_state_with(None)
    }

    /// This run's commit as the engine knows it (the caller persists it
    /// and stamps the wall time).
    pub fn commit_info(&self) -> Option<CommitInfo> {
        self.committed.as_ref().map(|c| CommitInfo {
            mode: c.mode,
            reason: c.reason.clone(),
            boot_id: self.config.boot_id.clone(),
            at: c.at,
        })
    }

    /// `commit` is the record the StateStore wrote; the engine has no wall
    /// clock and never invents one.
    pub fn policy_state_with(&self, commit: Option<CommitRecord>) -> PolicyState {
        PolicyState {
            sources: self
                .sources
                .values()
                .map(|s| SourceState {
                    name: s.name.clone(),
                    power_value: s.power_value,
                    critical: s.critical,
                    last_power: s.last_power,
                    on_battery_since: s.on_battery_since,
                    comms: s.comms,
                    inactive_thresholds: s.inactive.clone(),
                    hold: None,
                })
                .collect(),
            min_supplies: self.min_supplies,
            countdown: self.countdown.as_ref().map(|c| Countdown {
                reason: c.reason.clone(),
                ends_at: c.ends_at,
            }),
            commit,
            actions: vec![],
            health: BTreeMap::new(),
            hooks: Vec::new(),
            armed: false,
        }
    }
}

/// A threshold input and whether it may feed a threshold.
struct Input1 {
    value: f64,
    ts: BootTime,
    /// `configured` values never age.
    ages: bool,
}

/// `Some` if the canonical value exists and its provenance allows it.
fn usable(
    cfg: &PolicyConfig,
    snap: &rupsd_types::CanonicalSnapshot,
    name: &str,
    inactive: &mut Vec<String>,
) -> Option<Input1> {
    let Some(v) = snap.values.get(name) else {
        inactive.push(name.to_string());
        return None;
    };
    let ok = match v.provenance {
        Provenance::Measured | Provenance::Overridden | Provenance::Configured => true,
        Provenance::Derived => cfg.accept_derived.contains(name),
        Provenance::Default => false,
    };
    if !ok {
        inactive.push(name.to_string());
        return None;
    }
    Some(Input1 {
        value: scalar_f64(&v.v)?,
        ts: v.ts,
        // Only measured values (or derived from measured inputs) age.
        ages: v.provenance == Provenance::Measured
            || (v.provenance == Provenance::Derived
                && v.inputs.values().any(|p| *p == Provenance::Measured)),
    })
}

/// Time since `since`, zero when unset.
fn since_opt(since: Option<BootTime>, now: BootTime) -> Duration {
    since.map_or(Duration::ZERO, |t| now.saturating_duration_since(t))
}

/// The numeric value of `name` in the snapshot, any provenance.
fn raw_f64(snap: &rupsd_types::CanonicalSnapshot, name: &str) -> Option<f64> {
    scalar_f64(&snap.values.get(name)?.v).filter(|f| f.is_finite())
}

fn held(since: Option<BootTime>, now: BootTime, hold: Duration) -> bool {
    since.is_some_and(|s| now.saturating_duration_since(s) >= hold)
}

fn track(since: &mut Option<BootTime>, cond: bool, at: BootTime) {
    if cond {
        since.get_or_insert(at);
    } else {
        *since = None;
    }
}

/// One source: critical rules and guards.
fn eval_source(
    cfg: &PolicyConfig,
    s: &mut Source,
    now: BootTime,
    boot_settled: bool,
    forced: bool,
    held_back: bool,
    out: &mut Vec<Decision>,
) {
    // The floor never asks more of a held source than the plain rule would.
    let floor = cfg.hold_floor.min(s.runtime_low);
    // Engine-owned: a respawned or empty view never erases it.
    s.last_ok = s.last_ok.max(s.view.last_ok);
    if let (Some(at), Some(snap)) = (s.stale_at, s.view.snapshot.as_ref())
        && snap.read_at >= at
    {
        s.stale_at = None;
    }
    // The comms-loss clock restarts at the resume (the sleep is not a
    // silence of the device).
    s.last_ok = s.last_ok.max(s.stale_at);
    let mut comms = comms_of(&s.view, s.last_ok, now, cfg.stale_after);
    let mut charge = None;
    let mut runtime = None;
    let mut on_battery = false;
    let mut stale_ts: Option<BootTime> = None;
    s.inactive.clear();

    if let Some(snap) = s.view.snapshot.clone() {
        s.first_seen.get_or_insert(snap.read_at);
        // Power transitions come only from snapshots newer than the last one
        // applied and not older than a restore; a replayed old snapshot
        // must not undo restored state.
        let fresh_snap = s.last_read.is_none_or(|l| snap.read_at > l)
            && s.restored_at.is_none_or(|r| snap.read_at >= r);
        let power = if fresh_snap {
            snap.status.power
        } else {
            Power::Unknown
        };
        if fresh_snap {
            s.last_read = Some(snap.read_at);
            // Event context: what the last fresh snapshot held, whatever
            // its provenance; a replayed one never replaces it.
            s.ev_charge = raw_f64(&snap, CHARGE);
            s.ev_runtime =
                raw_f64(&snap, RUNTIME).and_then(|r| Duration::try_from_secs_f64(r).ok());
        }
        match power {
            Power::OnBattery => {
                if s.last_power != Power::OnBattery {
                    out.push(Decision::OnBattery {
                        source: s.name.clone(),
                        charge: s.ev_charge,
                        runtime: s.ev_runtime,
                    });
                }
                s.last_power = Power::OnBattery;
                s.on_line_since = None;
                s.on_battery_since.get_or_insert(snap.read_at);
            }
            Power::OnLine => {
                if s.last_power == Power::OnBattery {
                    out.push(Decision::OnLine {
                        source: s.name.clone(),
                        confirmed: s.confirmed,
                        on_battery_for: since_opt(s.on_battery_since, now),
                    });
                }
                s.last_power = Power::OnLine;
                s.on_line_since.get_or_insert(snap.read_at);
                s.on_battery_since = None;
                s.charge_since = None;
                s.runtime_since = None;
                s.floor_since = None;
                s.confirmed = false;
            }
            Power::Unknown => {}
        }
        // Unknown power after on battery is still on battery until a
        // definite on-line sample arrives.
        on_battery = s.last_power == Power::OnBattery;
        let lb_flag = snap.status.flags.contains(Flag::LowBattery)
            || snap.status.flags.contains(Flag::ShutdownImminent);
        if !snap.status.unknown.contains(Flag::LowBattery) {
            s.lb_known = true;
        }
        charge = usable(cfg, &snap, CHARGE, &mut s.inactive);
        runtime = usable(cfg, &snap, RUNTIME, &mut s.inactive);
        let any_trigger = (!s.ignore_lb && s.lb_known)
            || charge.is_some()
            || runtime.is_some()
            || cfg.max_on_battery.is_some();
        if !any_trigger && !s.no_trigger {
            out.push(Decision::NoTrigger {
                source: s.name.clone(),
                detail: "no usable charge, runtime, device LB or max_on_battery".into(),
            });
        }
        s.no_trigger = !any_trigger;
        // Timers advance only from snapshots that passed the freshness
        // filter; a replayed pre-restore snapshot must not feed them.
        if fresh_snap {
            let at = snap.read_at;
            track(&mut s.lb_since, lb_flag, at);
            if !lb_flag {
                s.lb_announced = false;
            }
            if on_battery {
                track(
                    &mut s.charge_since,
                    charge
                        .as_ref()
                        .is_some_and(|c| c.value <= f64::from(s.charge_low)),
                    at,
                );
                track(
                    &mut s.runtime_since,
                    runtime
                        .as_ref()
                        .is_some_and(|r| r.value <= s.runtime_low.as_secs_f64()),
                    at,
                );
                track(
                    &mut s.floor_since,
                    runtime
                        .as_ref()
                        .is_some_and(|r| r.value <= floor.as_secs_f64()),
                    at,
                );
            }
        }
    }

    // While the readings are stale, held-for timers (which count the
    // sleep) prove nothing; the comms-loss rule below still runs.
    let ob_confirmed = on_battery
        && comms == Comms::Ok
        && s.stale_at.is_none()
        && held(s.on_battery_since, now, cfg.ob_confirm);
    // A stale threshold input is comms lost only while the lifecycle comms
    // are Ok and the outage is confirmed; on line it must not age.
    if ob_confirmed {
        stale_ts = [&charge, &runtime]
            .into_iter()
            .flatten()
            .filter(|i| i.ages)
            .map(|i| i.ts)
            .filter(|ts| now.saturating_duration_since(*ts) > cfg.stale_after)
            .min();
        if stale_ts.is_some() {
            comms = Comms::Lost;
        }
    }
    s.comms = comms;

    // Events that do not depend on settle.
    if ob_confirmed && !s.confirmed {
        s.confirmed = true;
        out.push(Decision::OutageConfirmed {
            source: s.name.clone(),
            on_battery_for: since_opt(s.on_battery_since, now),
            charge: s.ev_charge,
            runtime: s.ev_runtime,
        });
    }
    if s.lb_since.is_some() && !s.lb_announced && held(s.lb_since, now, s.lb_debounce) {
        s.lb_announced = true;
        out.push(Decision::LowBattery {
            source: s.name.clone(),
            ignored: s.ignore_lb,
            charge: s.ev_charge,
        });
    }

    // Settle gates every decision, comms loss included.
    // Startup: no decision before the first fresh snapshot plus settle
    // (restored state resumes at once).
    let settled = s.restored_at.is_some()
        || s.first_seen
            .is_some_and(|f| now.saturating_duration_since(f) >= cfg.settle);
    let comms_event_ok = settled || (s.first_seen.is_none() && boot_settled);
    if comms == Comms::Lost {
        if comms_event_ok && !s.comms_announced {
            s.comms_announced = true;
            s.down_from = Some(s.last_ok.unwrap_or(now));
            out.push(Decision::CommsLost {
                source: s.name.clone(),
                lifecycle: s.view.lifecycle.clone(),
                last_ok_age: s.last_ok.map(|t| now.saturating_duration_since(t)),
                last_power: s.last_power,
            });
        }
    } else {
        if s.comms_announced {
            let from = s.down_from.unwrap_or(now);
            out.push(Decision::CommsRestored {
                source: s.name.clone(),
                down_for_s: secs(now.saturating_duration_since(from)),
            });
        }
        s.comms_announced = false;
        s.down_from = None;
    }

    let mut hit: Option<(Rule, Option<i64>, Option<i64>)> = None;
    if forced {
        // A forced shutdown marks every source critical.
        hit = Some((Rule::Forced, None, None));
    } else if settled {
        let on_bat_charge = || charge.as_ref().map(|c| c.value.round() as i64);
        if ob_confirmed && held_back {
            // A self-test, not an outage: only the runtime floor and the
            // rules below (time on battery, comms) count until it ends.
            if held(s.floor_since, now, cfg.threshold_hold) {
                hit = Some((
                    Rule::Runtime,
                    runtime.as_ref().map(|r| r.value.round() as i64),
                    Some(secs(floor)),
                ));
            } else if let (Some(max), Some(since)) = (cfg.max_on_battery, s.on_battery_since)
                && now.saturating_duration_since(since) >= max
            {
                hit = Some((
                    Rule::MaxOnBattery,
                    Some(secs(now.saturating_duration_since(since))),
                    Some(secs(max)),
                ));
            }
        } else if ob_confirmed {
            // First hit wins (apcupsd semantics).
            let lb_held_from = s.lb_since.zip(s.on_battery_since).map(|(l, o)| l.max(o));
            if !s.ignore_lb && held(lb_held_from, now, s.lb_debounce) {
                hit = Some((Rule::DeviceLb, on_bat_charge(), None));
            } else if held(s.charge_since, now, cfg.threshold_hold) {
                hit = Some((Rule::Charge, on_bat_charge(), Some(i64::from(s.charge_low))));
            } else if held(s.runtime_since, now, cfg.threshold_hold) {
                hit = Some((
                    Rule::Runtime,
                    runtime.as_ref().map(|r| r.value.round() as i64),
                    Some(secs(s.runtime_low)),
                ));
            } else if let (Some(max), Some(since)) = (cfg.max_on_battery, s.on_battery_since)
                && now.saturating_duration_since(since) >= max
            {
                hit = Some((
                    Rule::MaxOnBattery,
                    Some(secs(now.saturating_duration_since(since))),
                    Some(secs(max)),
                ));
            }
        }
        if hit.is_none() && comms == Comms::Lost {
            // Doc gap: a stale input counts deadtime from max(its ts,
            // on_battery_since); last_ok alone never ages.
            let last_ok = match (s.last_ok, stale_ts) {
                (Some(a), Some(b)) => Some(a.min(b).max(s.on_battery_since.unwrap_or(b))),
                (a, b) => a.or(b).or(s.restored_at),
            };
            let limit = if s.last_power == Power::OnBattery {
                Some(cfg.deadtime)
            } else if s.last_power == Power::OnLine {
                cfg.blind_on_line_after
            } else {
                None
            };
            if let (Some(ok), Some(limit)) = (last_ok, limit) {
                let mut due = ok.checked_add(limit);
                if s.last_power == Power::OnBattery
                    && !s.fresh
                    && let (Some(at), Some(d)) = (s.restored_at, due)
                    && d <= at
                {
                    // Expired deadtime on restore: wait for one fresh read.
                    due = at.checked_add(cfg.restore_wait);
                }
                if due.is_some_and(|d| now >= d) {
                    hit = Some((
                        Rule::CommsLost,
                        Some(secs(now.saturating_duration_since(ok))),
                        Some(secs(limit)),
                    ));
                }
            }
        }
    }

    // Critical on battery stays until
    // mains returns (a flapping reading must not cancel); the blind on-line
    // rule clears with comms.
    // After a short on-line read it stays critical until
    // on-line has held `ob_confirm`.
    let ol_held = held(s.on_line_since, now, cfg.ob_confirm);
    let latched = s.critical
        && s.rule.is_some()
        && match s.last_power {
            Power::OnBattery => true,
            Power::OnLine => !ol_held && s.on_line_since.is_some(),
            Power::Unknown => false,
        };
    let was = s.critical;
    let was_rule = s.rule;
    match hit {
        Some((rule, value, limit)) => {
            s.rule = Some(rule);
            s.critical = true;
            if !was || (rule == Rule::Forced && was_rule != Some(Rule::Forced)) {
                out.push(Decision::SourceCritical {
                    source: s.name.clone(),
                    rule,
                    value,
                    limit,
                });
            }
        }
        None if latched => {}
        None => {
            s.rule = None;
            s.critical = false;
        }
    }
}
