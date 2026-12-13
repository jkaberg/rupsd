//! Self-test rules: when a device's readings are a
//! battery test and not an outage, and what the command gate needs to
//! refuse a start. The policy loop owns the holds; the command hub and
//! the loop share the record of accepted starts.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rupsd_types::{
    BootTime, CanonicalSnapshot, DeviceView, Flag, PersistedHold, PersistedTestStart, Power,
    Provenance, Scalar, SourceHold,
};

/// At most one accepted start per device in this window.
pub const DAY: Duration = Duration::from_secs(24 * 3600);
/// `self_test.hold_max` when a device has none.
pub const DEFAULT_HOLD_MAX: Duration = Duration::from_secs(60);
/// A test the device reports this soon after a start rupsd sent is the
/// one it sent; any other was started by the device.
const ORIGIN_WINDOW: Duration = Duration::from_secs(120);

const RESULT: &str = "ups.test.result";

/// The device reports a self-test running: the flag, or the test result.
pub fn testing(s: &CanonicalSnapshot) -> bool {
    s.status.flags.contains(Flag::TestInProgress)
        || matches!(s.values.get(RESULT).map(|v| &v.v), Some(Scalar::Text(t)) if t == "in_progress")
}

/// `ups.test.result` as text.
pub fn result_of(s: &CanonicalSnapshot) -> Option<String> {
    match &s.values.get(RESULT)?.v {
        Scalar::Text(t) => Some(t.clone()),
        _ => None,
    }
}

fn number(s: &CanonicalSnapshot, name: &str) -> Option<f64> {
    match s.values.get(name)?.v {
        Scalar::Int(i) => Some(i as f64),
        Scalar::Float(f) if f.is_finite() => Some(f),
        _ => None,
    }
}

/// Mains is gone: the input voltage is below the low transfer point; with
/// none, below half the nominal voltage; with neither, below half of
/// `before`, the input voltage of the last reading on line; with no
/// reference at all, below 50 V. Ending a hold early only lets the normal
/// rules back in, so a rough reference errs the safe way. A device that
/// reports no input voltage never says so; its hold ends when the test
/// flag clears or at the cap.
pub fn input_lost(s: &CanonicalSnapshot, before: Option<f64>) -> bool {
    let Some(v) = number(s, "input.voltage") else {
        return false;
    };
    if let Some(low) = positive(s, "input.transfer.low") {
        return v < low;
    }
    match positive(s, "input.voltage.nominal").or(before.filter(|b| *b > 0.0)) {
        Some(reference) => v < reference / 2.0,
        None => v < 50.0,
    }
}

fn positive(s: &CanonicalSnapshot, name: &str) -> Option<f64> {
    number(s, name).filter(|x| *x > 0.0)
}

/// The device reports a reference of its own for [`input_lost`]: a low
/// transfer point or a nominal voltage.
fn own_reference(s: &CanonicalSnapshot) -> bool {
    positive(s, "input.transfer.low").is_some() || positive(s, "input.voltage.nominal").is_some()
}

/// The device measures its runtime (the floor during a test needs it).
pub fn has_runtime(s: &CanonicalSnapshot) -> bool {
    s.values.get("battery.runtime").is_some_and(|v| {
        v.provenance == Provenance::Measured && number(s, "battery.runtime").is_some()
    })
}

fn low_flag(s: &CanonicalSnapshot) -> bool {
    s.status.flags.contains(Flag::LowBattery) || s.status.flags.contains(Flag::ShutdownImminent)
}

/// What the command hub and the policy loop share.
#[derive(Debug, Default)]
pub struct Shared {
    /// The last accepted start of each device.
    starts: BTreeMap<Arc<str>, PersistedTestStart>,
    /// Starts on their way to the device: one at a time per device.
    sending: BTreeSet<Arc<str>>,
    /// A countdown or a commit, live or dry-run, as the policy loop last
    /// published it.
    pub shutdown: bool,
}

pub type SharedTests = Arc<Mutex<Shared>>;

pub fn lock(s: &SharedTests) -> MutexGuard<'_, Shared> {
    s.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    pub fn restore(starts: Vec<PersistedTestStart>) -> SharedTests {
        Arc::new(Mutex::new(Self {
            starts: starts.into_iter().map(|s| (s.device.clone(), s)).collect(),
            ..Self::default()
        }))
    }

    /// Within a day of `s`: by the boot clock in the same boot, by the
    /// wall clock after a reboot (either way of a clock that was set).
    fn within_day(s: &PersistedTestStart, boot: BootTime, wall: u64) -> bool {
        match s.at {
            Some(at) => boot.saturating_duration_since(at) < DAY,
            None => wall.abs_diff(s.wall) < DAY.as_secs(),
        }
    }

    /// Take the device's one start of the day; `false` when the limit
    /// holds or a start is already on its way.
    pub fn reserve(&mut self, device: &str, boot: BootTime, wall: u64) -> bool {
        if self.sending.contains(device)
            || self
                .starts
                .get(device)
                .is_some_and(|s| Self::within_day(s, boot, wall))
        {
            return false;
        }
        self.sending.insert(device.into());
        true
    }

    /// The start went out (`origin`) or did not (`None`).
    pub fn settle(&mut self, device: &str, origin: Option<&str>, boot: BootTime, wall: u64) {
        self.sending.remove(device);
        if let Some(origin) = origin {
            self.starts.insert(
                device.into(),
                PersistedTestStart {
                    device: device.into(),
                    at: Some(boot),
                    wall,
                    origin: origin.to_owned(),
                },
            );
        }
    }

    pub fn persisted(&self) -> Vec<PersistedTestStart> {
        self.starts.values().cloned().collect()
    }

    /// Who started the test the device reports now, if rupsd did.
    fn origin(&self, device: &str, now: BootTime) -> Option<String> {
        let s = self.starts.get(device)?;
        let at = s.at?;
        (now.saturating_duration_since(at) <= ORIGIN_WINDOW).then(|| s.origin.clone())
    }
}

/// How a hold ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    FlagCleared,
    InputLost,
    Cap,
    /// A hold restored after a restart, on a device with no transfer
    /// point or nominal voltage: nothing left could say mains is gone.
    NoReference,
}

impl Ended {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FlagCleared => "flag_cleared",
            Self::InputLost => "input_lost",
            Self::Cap => "cap",
            Self::NoReference => "no_reference",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    Started {
        origin: String,
    },
    Ended {
        how: Ended,
        duration: Duration,
        /// The device's low battery came during the hold and holds now.
        low_battery: bool,
    },
}

/// The self-test holds, per device.
#[derive(Debug)]
pub struct Tracker {
    holds: BTreeMap<Arc<str>, PersistedHold>,
    /// The last reading without a test was on line: a test may start
    /// from there. A test seen first on battery, or before any reading,
    /// is an outage until it ends.
    on_line: BTreeMap<Arc<str>, bool>,
    /// The input voltage of the last reading on line without a test: what
    /// mains looks like, for a device with no transfer point or nominal
    /// voltage. Not kept over a restart.
    mains: BTreeMap<Arc<str>, f64>,
    /// Holds restored from `state.json`, which have no `mains`.
    restored: BTreeSet<Arc<str>>,
    hold_max: BTreeMap<Arc<str>, Duration>,
    shared: SharedTests,
}

impl Tracker {
    /// `holds` are this boot's, from `state.json`.
    pub fn new(shared: SharedTests, holds: Vec<PersistedHold>) -> Self {
        Self {
            restored: holds.iter().map(|h| h.device.clone()).collect(),
            holds: holds.into_iter().map(|h| (h.device.clone(), h)).collect(),
            on_line: BTreeMap::new(),
            mains: BTreeMap::new(),
            hold_max: BTreeMap::new(),
            shared,
        }
    }

    pub fn shared(&self) -> &SharedTests {
        &self.shared
    }

    pub fn set_hold_max(&mut self, device: &Arc<str>, max: Option<Duration>) {
        match max {
            Some(m) => self.hold_max.insert(device.clone(), m),
            None => self.hold_max.remove(device),
        };
    }

    /// The device's readings are held now.
    pub fn held(&self, device: &str) -> bool {
        self.holds.get(device).is_some_and(|h| !h.spent)
    }

    /// Devices held now (to tell the engine after a restart).
    pub fn active(&self) -> Vec<Arc<str>> {
        self.holds
            .values()
            .filter(|h| !h.spent)
            .map(|h| h.device.clone())
            .collect()
    }

    pub fn hold(&self, device: &str) -> Option<SourceHold> {
        self.holds
            .get(device)
            .filter(|h| !h.spent)
            .map(|h| SourceHold {
                since: h.since,
                ends_by: h.ends_by,
            })
    }

    /// The engine announced the device's low battery during the hold.
    pub fn note_low_battery(&mut self, device: &str) {
        if let Some(h) = self.holds.get_mut(device).filter(|h| !h.spent) {
            h.low_battery = true;
        }
    }

    pub fn persisted(&self) -> Vec<PersistedHold> {
        self.holds.values().cloned().collect()
    }

    fn end(h: &mut PersistedHold, how: Ended, now: BootTime, low: bool) -> Change {
        h.spent = true;
        Change::Ended {
            how,
            duration: now.saturating_duration_since(h.since),
            low_battery: h.low_battery && low,
        }
    }

    /// A reading of `view` at `now`.
    pub fn observe(&mut self, view: &DeviceView, now: BootTime) -> Vec<Change> {
        let Some(snap) = view.snapshot.as_deref() else {
            return vec![];
        };
        let name = &view.name;
        let test = testing(snap);
        let on_line = snap.status.power == Power::OnLine;
        let mut out = Vec::new();
        match self.holds.get(name) {
            // Without a measured runtime there is no floor under a hold:
            // a test is an outage then, whoever started it.
            None if test && self.on_line.get(name) == Some(&true) && has_runtime(snap) => {
                let max = self.hold_max.get(name).copied().unwrap_or(DEFAULT_HOLD_MAX);
                let origin = lock(&self.shared)
                    .origin(name, now)
                    .unwrap_or_else(|| "device".to_owned());
                out.push(Change::Started {
                    origin: origin.clone(),
                });
                self.holds.insert(
                    name.clone(),
                    PersistedHold {
                        device: name.clone(),
                        since: now,
                        ends_by: now.checked_add(max).unwrap_or(now),
                        origin,
                        low_battery: false,
                        spent: false,
                    },
                );
            }
            None => {
                if !test {
                    self.on_line.insert(name.clone(), on_line);
                    if let (true, Some(v)) = (on_line, number(snap, "input.voltage")) {
                        self.mains.insert(name.clone(), v);
                    }
                }
                return out;
            }
            Some(_) => {}
        }
        let Some(h) = self.holds.get_mut(name) else {
            return out;
        };
        if !h.spent {
            let how = if !test {
                Some(Ended::FlagCleared)
            } else if input_lost(snap, self.mains.get(name).copied()) {
                Some(Ended::InputLost)
            } else if self.restored.contains(name) && !own_reference(snap) {
                // 50 V is too rough to hold a test on after a restart.
                Some(Ended::NoReference)
            } else if now >= h.ends_by {
                Some(Ended::Cap)
            } else {
                None
            };
            if let Some(how) = how {
                out.push(Self::end(h, how, now, low_flag(snap)));
            }
        }
        // A spent hold is gone once the test is over and mains is back; a
        // test that ends on battery starts no new hold until then.
        if h.spent && !test && on_line {
            self.holds.remove(name);
            self.restored.remove(name);
            self.on_line.insert(name.clone(), true);
        }
        out
    }

    /// Holds past their cap at `now`, with what the last reading said of
    /// the device's low battery.
    pub fn tick(
        &mut self,
        now: BootTime,
        views: &BTreeMap<Arc<str>, DeviceView>,
    ) -> Vec<(Arc<str>, Change)> {
        let mut out = Vec::new();
        for (name, h) in &mut self.holds {
            if h.spent || now < h.ends_by {
                continue;
            }
            let low = views
                .get(name)
                .and_then(|v| v.snapshot.as_deref())
                .is_some_and(low_flag);
            out.push((name.clone(), Self::end(h, Ended::Cap, now, low)));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: u64) -> BootTime {
        BootTime(Duration::from_secs(s))
    }

    /// A reading with these numbers measured, on battery as in a test.
    fn snap(vals: &[(&str, f64)]) -> CanonicalSnapshot {
        CanonicalSnapshot {
            values: vals
                .iter()
                .map(|(k, v)| {
                    let value = rupsd_types::Value {
                        v: Scalar::Float(*v),
                        unit: None,
                        provenance: Provenance::Measured,
                        source: "hid".into(),
                        inputs: BTreeMap::new(),
                        ts: t(0),
                    };
                    (Arc::from(*k), value)
                })
                .collect(),
            status: rupsd_types::Status {
                power: Power::OnBattery,
                flags: Default::default(),
                unknown: Default::default(),
            },
            read_at: t(0),
        }
    }

    #[test]
    fn the_transfer_point_decides_first() {
        let s = |v| snap(&[("input.voltage", v), ("input.transfer.low", 170.0)]);
        assert!(input_lost(&s(169.0), Some(230.0)));
        // Above the transfer point mains is there, whatever else says.
        assert!(!input_lost(&s(171.0), Some(400.0)));
    }

    #[test]
    fn without_a_transfer_point_half_the_nominal_voltage() {
        let s = |v| snap(&[("input.voltage", v), ("input.voltage.nominal", 230.0)]);
        assert!(input_lost(&s(114.0), Some(400.0)));
        assert!(!input_lost(&s(116.0), Some(400.0)));
    }

    #[test]
    fn without_either_half_the_last_reading_on_line() {
        // The PowerWalker: an input voltage and nothing to hold it to.
        let s = |v| snap(&[("input.voltage", v)]);
        assert!(input_lost(&s(0.0), Some(230.0)));
        assert!(input_lost(&s(110.0), Some(230.0)));
        assert!(!input_lost(&s(120.0), Some(230.0)));
        assert!(input_lost(&s(55.0), Some(120.0)));
    }

    #[test]
    fn with_no_reference_at_all_below_50_volts() {
        let s = |v| snap(&[("input.voltage", v)]);
        assert!(input_lost(&s(0.0), None));
        assert!(input_lost(&s(49.0), None));
        assert!(!input_lost(&s(51.0), None));
        // A reference of zero is no reference.
        assert!(input_lost(&s(10.0), Some(0.0)));
    }

    #[test]
    fn no_input_voltage_says_nothing() {
        assert!(!input_lost(&snap(&[("input.transfer.low", 170.0)]), None));
        assert!(!input_lost(&snap(&[]), Some(230.0)));
    }

    #[test]
    fn one_start_a_day_by_the_boot_clock_then_by_the_wall_clock() {
        let shared = Shared::restore(vec![]);
        let mut s = lock(&shared);
        assert!(s.reserve("ups", t(100), 1_000));
        // A second start while the first is on its way.
        assert!(!s.reserve("ups", t(101), 1_001));
        s.settle("ups", Some("control"), t(102), 1_002);
        assert!(!s.reserve("ups", t(102 + 86_399), 1_002 + 86_399));
        // The wall clock moving does not matter in the same boot.
        assert!(!s.reserve("ups", t(200), 1_000 + 2 * 86_400));
        assert!(s.reserve("ups", t(102 + 86_400), 0));
        s.settle("ups", None, t(102 + 86_400), 0);
        // Another device has its own day.
        assert!(s.reserve("other", t(200), 1_000));
    }

    #[test]
    fn a_start_that_did_not_go_out_does_not_count() {
        let shared = Shared::restore(vec![]);
        let mut s = lock(&shared);
        assert!(s.reserve("ups", t(1), 1));
        s.settle("ups", None, t(1), 1);
        assert!(s.reserve("ups", t(2), 2));
    }

    #[test]
    fn after_a_reboot_the_wall_clock_keeps_the_limit() {
        let shared = Shared::restore(vec![PersistedTestStart {
            device: "ups".into(),
            at: None,
            wall: 1_000_000,
            origin: "control".into(),
        }]);
        let mut s = lock(&shared);
        assert!(!s.reserve("ups", t(5), 1_000_000 + 86_399));
        assert!(s.reserve("ups", t(5), 1_000_000 + 86_400));
    }
}
