//! `SimBus`: a simulated USB bus for tests of discovery, claim, workers
//! and resets. All timing uses tokio
//! time, so tests run with paused time.
//!
//! A real device fell off the bus when it wedged; the sim keeps a
//! wedged device listed instead (the harder case for discovery).
//!
//! Fault times (`at`, `from`) are offsets from the device's first
//! insertion into the bus. Fault state is evaluated lazily on each
//! request, except re-enumeration, which runs on spawned tasks, so `add`
//! and `reset` must be called inside a tokio runtime.

use core::time::Duration;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::{Notify, broadcast};
use tokio::time::Instant;

use crate::descriptor::ReportKind;
use crate::discover::Probe;
use crate::fixture::HidFixture;
use crate::replay::{DeviceIdentity, ReplayTransport, TransportError};
use crate::transport::HidTransport;

/// Off-bus time of a self-reset or a dropped device (about 1.4 s).
pub const REENUM_GAP: Duration = Duration::from_millis(1_384);
/// Off-bus time of a USB reset on a healthy device.
pub const RESET_GAP: Duration = Duration::from_millis(100);

/// One timed fault of a simulated device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Drop off the bus at `at`, return after [`REENUM_GAP`] with a new
    /// device number.
    SelfReset { at: Duration },
    /// After each enumeration, drop and re-enumerate unless a read
    /// succeeded within `after`.
    DropUnlessRead { after: Duration },
    /// From `at`: listed but every request hangs, until `replug`.
    Wedge { at: Duration },
    /// From `at`: the next `count` requests fail with `Stall`.
    Stall { at: Duration, count: u32 },
    /// From `at`: the next `count` requests fail with `Timeout`.
    Timeouts { at: Duration, count: u32 },
    /// From `from`: every answer takes `delay`.
    SlowAnswers { from: Duration, delay: Duration },
    /// The first add event emitted at or after `at` is suppressed.
    MissHotplug { at: Duration },
}

#[derive(Debug, Clone, Default)]
pub struct Script(Vec<Fault>);

impl Script {
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with(mut self, fault: Fault) -> Self {
        self.0.push(fault);
        self
    }
}

/// One USB interface of a simulated device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimInterface {
    pub number: u8,
    /// USB interface class (3 is HID).
    pub class: u8,
    /// What a probe before claiming reads while no handle holds the
    /// interface. While one does, the fixture's interface probes `Held`.
    pub probe: Probe,
}

#[derive(Debug)]
pub struct SimDevice {
    replay: Arc<ReplayTransport>,
    usb: Option<(u16, u16)>,
    script: Vec<Fault>,
    interfaces: Vec<SimInterface>,
    /// The interface the fixture answers on; opening another is
    /// `Unsupported`.
    data_interface: u8,
}

impl SimDevice {
    /// One HID interface, number 0, serving `fixture`.
    pub fn new(fixture: HidFixture, script: Script) -> Self {
        let usb = fixture.usb;
        let interfaces = vec![SimInterface {
            number: 0,
            class: 3,
            probe: Probe::Descriptor(fixture.descriptor.clone()),
        }];
        Self {
            replay: Arc::new(ReplayTransport::new(fixture)),
            usb,
            script: script.0,
            interfaces,
            data_interface: 0,
        }
    }

    /// Replace the interfaces; the fixture answers on `data`.
    #[must_use]
    pub fn with_interfaces(mut self, interfaces: Vec<SimInterface>, data: u8) -> Self {
        self.interfaces = interfaces;
        self.data_interface = data;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotplugKind {
    Add,
    Remove,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotplugEvent {
    pub kind: HotplugKind,
    pub port: String,
    pub usb: Option<(u16, u16)>,
    pub devnum: u32,
}

/// What a rescan sees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    pub port: String,
    pub usb: Option<(u16, u16)>,
    pub devnum: u32,
}

#[derive(Debug)]
struct Dev {
    dev: SimDevice,
    born: Instant,
    devnum: u32,
    on_bus: bool,
    /// Physically plugged in; false after `remove` until add/replug.
    plugged: bool,
    /// Identifies this device instance on its port (survives re-enumeration).
    generation: u64,
    wedge_cleared: bool,
    /// Taken from the bus-wide counter on every removal and enumeration;
    /// stale tasks check it.
    epoch: u64,
    read_since_enum: bool,
    /// Per-fault use counters (`Stall`, `Timeouts`, `MissHotplug`).
    used: Vec<u32>,
    enumerations: u64,
    reads: u64,
    /// Resets that acted on a live, on-bus instance.
    resets: u64,
    /// Reset calls of any kind, off-bus ones included.
    reset_attempts: u64,
    /// When each reset call came, in order.
    reset_times: Vec<Instant>,
    /// A live handle exists for the current instance.
    held: bool,
    /// Reports replaced by a write or by `set_report`; a read prefers
    /// them to the fixture.
    written: BTreeMap<(ReportKind, u8), Vec<u8>>,
    /// Reports that stall until cleared (`fail_report`).
    failing: BTreeSet<(ReportKind, u8)>,
    /// Requests per report, answered or not.
    attempts: BTreeMap<(ReportKind, u8), u64>,
    /// Report descriptor probes before claiming.
    probes: u64,
    /// The interface of the last open, if any.
    opened: Option<u8>,
}

impl Dev {
    fn elapsed(&self) -> Duration {
        Instant::now().saturating_duration_since(self.born)
    }

    fn wedged(&self) -> bool {
        let el = self.elapsed();
        !self.wedge_cleared
            && self
                .dev
                .script
                .iter()
                .any(|f| matches!(f, Fault::Wedge { at } if el >= *at))
    }
}

#[derive(Debug, Default)]
struct State {
    devs: BTreeMap<String, Dev>,
    next_devnum: u32,
    /// Bus-wide, so epochs and generations never collide across devices.
    counter: u64,
}

impl State {
    fn tick(&mut self) -> u64 {
        self.counter = self.counter.saturating_add(1);
        self.counter
    }
}

#[derive(Debug)]
struct Inner {
    state: Mutex<State>,
    events: broadcast::Sender<HotplugEvent>,
    /// Pinged on every removal and enumeration (wakes hanging requests).
    changed: Notify,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A simulated bus. Clones share the same bus.
#[derive(Debug, Clone)]
pub struct SimBus {
    inner: Arc<Inner>,
}

impl Default for SimBus {
    fn default() -> Self {
        Self::new()
    }
}

/// Put `port` on the bus with a fresh device number. Caller holds the lock.
fn enumerate(inner: &Arc<Inner>, st: &mut State, port: &str) {
    st.next_devnum = st.next_devnum.saturating_add(1);
    let devnum = st.next_devnum;
    let epoch = st.tick();
    let Some(d) = st.devs.get_mut(port) else {
        return;
    };
    d.devnum = devnum;
    d.on_bus = true;
    d.epoch = epoch;
    d.read_since_enum = false;
    d.held = false;
    d.enumerations = d.enumerations.saturating_add(1);
    let el = d.elapsed();
    let mut missed = false;
    for (i, f) in d.dev.script.iter().enumerate() {
        if let Fault::MissHotplug { at } = f
            && el >= *at
            && let Some(u) = d.used.get_mut(i)
            && *u == 0
        {
            *u = 1;
            missed = true;
        }
    }
    if !missed {
        // No subscriber is fine.
        let _ = inner.events.send(HotplugEvent {
            kind: HotplugKind::Add,
            port: port.to_owned(),
            usb: d.dev.usb,
            devnum,
        });
    }
    inner.changed.notify_waiters();
    let after = d.dev.script.iter().find_map(|f| match f {
        Fault::DropUnlessRead { after } => Some(*after),
        _ => None,
    });
    if let Some(after) = after {
        let (inner, port) = (Arc::clone(inner), port.to_owned());
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            let mut st = inner.lock();
            let due = st
                .devs
                .get(&port)
                .is_some_and(|d| d.epoch == epoch && d.on_bus && !d.read_since_enum && !d.wedged());
            if due {
                drop_off(&inner, &mut st, &port, REENUM_GAP);
            }
        });
    }
}

/// Take an on-bus `port` off the bus (emit remove) and put it back after
/// `gap`, unless something else changed it meanwhile. Caller holds the lock.
fn drop_off(inner: &Arc<Inner>, st: &mut State, port: &str, gap: Duration) {
    if !st.devs.get(port).is_some_and(|d| d.on_bus) {
        return;
    }
    let Some(epoch) = remove_dev(inner, st, port) else {
        return;
    };
    let (inner, port) = (Arc::clone(inner), port.to_owned());
    tokio::spawn(async move {
        tokio::time::sleep(gap).await;
        let mut st = inner.lock();
        if st
            .devs
            .get(&port)
            .is_some_and(|d| d.plugged && d.epoch == epoch)
        {
            enumerate(&inner, &mut st, &port);
        }
    });
}

/// Bump the epoch (cancelling pending tasks), take the device off the bus
/// if it is on, and emit the remove event then. Returns the new epoch.
fn remove_dev(inner: &Inner, st: &mut State, port: &str) -> Option<u64> {
    let epoch = st.tick();
    let d = st.devs.get_mut(port)?;
    d.epoch = epoch;
    if d.on_bus {
        d.on_bus = false;
        let _ = inner.events.send(HotplugEvent {
            kind: HotplugKind::Remove,
            port: port.to_owned(),
            usb: d.dev.usb,
            devnum: d.devnum,
        });
    }
    inner.changed.notify_waiters();
    Some(epoch)
}

impl SimBus {
    pub fn new() -> Self {
        let (events, _) = broadcast::channel(256);
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State::default()),
                events,
                changed: Notify::new(),
            }),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<HotplugEvent> {
        self.inner.events.subscribe()
    }

    /// Insert a device and enumerate it (replaces any device on `port`).
    pub fn add(&self, port: &str, dev: SimDevice) {
        let mut st = self.inner.lock();
        let self_resets: Vec<Duration> = dev
            .script
            .iter()
            .filter_map(|f| match f {
                Fault::SelfReset { at } => Some(*at),
                _ => None,
            })
            .collect();
        // A replaced device leaves the bus first.
        remove_dev(&self.inner, &mut st, port);
        let generation = st.tick();
        let born = Instant::now();
        let used = vec![0; dev.script.len()];
        st.devs.insert(
            port.to_owned(),
            Dev {
                dev,
                born,
                devnum: 0,
                on_bus: false,
                plugged: true,
                generation,
                wedge_cleared: false,
                epoch: 0,
                read_since_enum: false,
                used,
                enumerations: 0,
                reads: 0,
                resets: 0,
                reset_attempts: 0,
                reset_times: Vec::new(),
                held: false,
                written: BTreeMap::new(),
                failing: BTreeSet::new(),
                attempts: BTreeMap::new(),
                probes: 0,
                opened: None,
            },
        );
        enumerate(&self.inner, &mut st, port);
        for at in self_resets {
            let (inner, port) = (Arc::clone(&self.inner), port.to_owned());
            tokio::spawn(async move {
                tokio::time::sleep(at).await;
                let mut st = inner.lock();
                if st
                    .devs
                    .get(&port)
                    .is_some_and(|d| d.generation == generation)
                {
                    drop_off(&inner, &mut st, &port, REENUM_GAP);
                }
            });
        }
    }

    /// Physical unplug: off the bus until `replug`.
    pub fn remove(&self, port: &str) {
        let mut st = self.inner.lock();
        remove_dev(&self.inner, &mut st, port);
        if let Some(d) = st.devs.get_mut(port) {
            d.plugged = false;
        }
    }

    /// Physical unplug and plug: new device number, clears a wedge.
    pub fn replug(&self, port: &str) {
        let mut st = self.inner.lock();
        remove_dev(&self.inner, &mut st, port);
        if let Some(d) = st.devs.get_mut(port) {
            d.wedge_cleared = true;
            d.plugged = true;
            enumerate(&self.inner, &mut st, port);
        }
    }

    /// What a rescan sees: devices on the bus, wedged ones included.
    pub fn list(&self) -> Vec<Listing> {
        let st = self.inner.lock();
        st.devs
            .iter()
            .filter(|(_, d)| d.on_bus)
            .map(|(p, d)| Listing {
                port: p.clone(),
                usb: d.dev.usb,
                devnum: d.devnum,
            })
            .collect()
    }

    /// Open the CURRENT enumeration of the device on `port`. `Busy`
    /// while a live handle for that enumeration exists.
    pub fn open(&self, port: &str) -> Result<SimTransport, TransportError> {
        let mut st = self.inner.lock();
        let d = st
            .devs
            .get_mut(port)
            .filter(|d| d.on_bus)
            .ok_or(TransportError::Gone)?;
        if d.held {
            return Err(TransportError::Busy);
        }
        d.held = true;
        let mut identity = d.dev.replay.identity().clone();
        identity.port = Some(port.to_owned());
        identity.devnum = Some(d.devnum);
        Ok(SimTransport {
            inner: Arc::clone(&self.inner),
            replay: Arc::clone(&d.dev.replay),
            port: port.to_owned(),
            devnum: d.devnum,
            identity,
        })
    }

    /// `(class, number)` of each interface of the device on `port`.
    pub fn interfaces_on(&self, port: &str) -> Option<Vec<(u8, u8)>> {
        let st = self.inner.lock();
        let d = st.devs.get(port).filter(|d| d.on_bus)?;
        Some(
            d.dev
                .interfaces
                .iter()
                .map(|i| (i.class, i.number))
                .collect(),
        )
    }

    /// Read interface `number`'s report descriptor without claiming.
    pub fn probe(&self, port: &str, number: u8) -> Probe {
        let mut st = self.inner.lock();
        let Some(d) = st.devs.get_mut(port).filter(|d| d.on_bus) else {
            return Probe::Unknown;
        };
        d.probes = d.probes.saturating_add(1);
        if d.held && number == d.dev.data_interface {
            return Probe::Held;
        }
        d.dev
            .interfaces
            .iter()
            .find(|i| i.number == number)
            .map_or(Probe::Unknown, |i| i.probe.clone())
    }

    /// [`SimBus::open`] of interface `number`: `Unsupported` unless the
    /// fixture answers on it.
    pub fn open_interface(&self, port: &str, number: u8) -> Result<SimTransport, TransportError> {
        {
            let mut st = self.inner.lock();
            let d = st
                .devs
                .get_mut(port)
                .filter(|d| d.on_bus)
                .ok_or(TransportError::Gone)?;
            d.opened = Some(number);
            if number != d.dev.data_interface {
                return Err(TransportError::Unsupported);
            }
        }
        self.open(port)
    }

    /// Report descriptor probes so far.
    pub fn probes(&self, port: &str) -> u64 {
        self.counter(port, |d| d.probes)
    }

    /// The interface of the last open through the bus, if any.
    pub fn opened_interface(&self, port: &str) -> Option<u8> {
        self.inner.lock().devs.get(port).and_then(|d| d.opened)
    }

    /// VID:PID of the device currently on `port`, if any.
    pub fn usb_on(&self, port: &str) -> Option<(u16, u16)> {
        let st = self.inner.lock();
        st.devs
            .get(port)
            .filter(|d| d.on_bus)
            .and_then(|d| d.dev.usb)
    }

    fn counter(&self, port: &str, f: impl Fn(&Dev) -> u64) -> u64 {
        self.inner.lock().devs.get(port).map_or(0, f)
    }

    /// Resets done to a live on-bus instance.
    pub fn resets(&self, port: &str) -> u64 {
        self.counter(port, |d| d.resets)
    }

    /// Every reset call, whether or not the device was on the bus.
    pub fn reset_attempts(&self, port: &str) -> u64 {
        self.counter(port, |d| d.reset_attempts)
    }

    /// The instant of every reset call on `port`, oldest first.
    pub fn reset_instants(&self, port: &str) -> Vec<Instant> {
        self.inner
            .lock()
            .devs
            .get(port)
            .map_or_else(Vec::new, |d| d.reset_times.clone())
    }

    /// Reset the CURRENT instance on `port`, whatever handle (if any)
    /// the caller holds.
    pub fn reset(&self, port: &str) -> Result<(), TransportError> {
        sim_reset(&self.inner, port, None)
    }

    /// From now on answer `kind`/`id` with `bytes` (the id byte first).
    pub fn set_report(&self, port: &str, kind: ReportKind, id: u8, bytes: &[u8]) {
        if let Some(d) = self.inner.lock().devs.get_mut(port) {
            d.written.insert((kind, id), bytes.to_vec());
        }
    }

    /// Make requests for `kind`/`id` stall (or answer again).
    pub fn fail_report(&self, port: &str, kind: ReportKind, id: u8, fail: bool) {
        if let Some(d) = self.inner.lock().devs.get_mut(port) {
            if fail {
                d.failing.insert((kind, id));
            } else {
                d.failing.remove(&(kind, id));
            }
        }
    }

    /// Requests for `kind`/`id` so far, answered or not.
    pub fn attempts(&self, port: &str, kind: ReportKind, id: u8) -> u64 {
        self.counter(port, |d| d.attempts.get(&(kind, id)).copied().unwrap_or(0))
    }

    pub fn reads(&self, port: &str) -> u64 {
        self.counter(port, |d| d.reads)
    }

    pub fn enumerations(&self, port: &str) -> u64 {
        self.counter(port, |d| d.enumerations)
    }
}

/// Reset `port`. With `devnum`, only that instance (a handle's reset).
/// Healthy on-bus devices re-enumerate briefly, off-bus is `Gone`,
/// wedged does nothing.
fn sim_reset(inner: &Arc<Inner>, port: &str, devnum: Option<u32>) -> Result<(), TransportError> {
    let mut st = inner.lock();
    let Some(d) = st.devs.get_mut(port) else {
        return Err(TransportError::Gone);
    };
    d.reset_attempts = d.reset_attempts.saturating_add(1);
    d.reset_times.push(Instant::now());
    if !d.on_bus || devnum.is_some_and(|n| n != d.devnum) {
        return Err(TransportError::Gone);
    }
    d.resets = d.resets.saturating_add(1);
    if !d.wedged() {
        drop_off(inner, &mut st, port, RESET_GAP);
    }
    Ok(())
}

/// A handle to one enumeration of a simulated device.
#[derive(Debug)]
pub struct SimTransport {
    inner: Arc<Inner>,
    replay: Arc<ReplayTransport>,
    port: String,
    devnum: u32,
    identity: DeviceIdentity,
}

enum Gate {
    Hang,
    Fail(TransportError),
    Answer(Duration),
}

impl SimTransport {
    fn gate(&self) -> Result<Gate, TransportError> {
        let mut st = self.inner.lock();
        let d = st
            .devs
            .get_mut(&self.port)
            .filter(|d| d.on_bus && d.devnum == self.devnum)
            .ok_or(TransportError::Gone)?;
        if d.wedged() {
            return Ok(Gate::Hang);
        }
        let el = d.elapsed();
        let mut delay = Duration::ZERO;
        let mut fail = None;
        for (i, f) in d.dev.script.iter().enumerate() {
            let (at, count, err) = match *f {
                Fault::Stall { at, count } => (at, count, Gate::Fail(TransportError::Stall)),
                Fault::Timeouts { at, count } => (at, count, Gate::Hang),
                Fault::SlowAnswers { from, delay: dl } => {
                    if el >= from {
                        delay = delay.max(dl);
                    }
                    continue;
                }
                _ => continue,
            };
            if fail.is_none()
                && el >= at
                && let Some(u) = d.used.get_mut(i)
                && *u < count
            {
                *u = u.saturating_add(1);
                fail = Some(err);
            }
        }
        Ok(fail.unwrap_or(Gate::Answer(delay)))
    }

    /// Hang until this enumeration is gone (removed, dropped or replugged).
    async fn hang(&self) -> TransportError {
        loop {
            let changed = self.inner.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !self.current() {
                return TransportError::Gone;
            }
            changed.await;
        }
    }

    fn current(&self) -> bool {
        let st = self.inner.lock();
        st.devs
            .get(&self.port)
            .is_some_and(|d| d.on_bus && d.devnum == self.devnum)
    }

    /// Record a successful read if this enumeration is still current.
    fn served(&self) -> Result<(), TransportError> {
        let mut st = self.inner.lock();
        let d = st
            .devs
            .get_mut(&self.port)
            .filter(|d| d.on_bus && d.devnum == self.devnum)
            .ok_or(TransportError::Gone)?;
        d.reads = d.reads.saturating_add(1);
        d.read_since_enum = true;
        Ok(())
    }
}

impl HidTransport for SimTransport {
    fn report_descriptor(&self) -> &[u8] {
        self.replay.report_descriptor()
    }

    async fn get_report(
        &self,
        kind: ReportKind,
        id: u8,
        len: usize,
    ) -> Result<Vec<u8>, TransportError> {
        let (over, failing) = {
            let mut st = self.inner.lock();
            match st.devs.get_mut(&self.port) {
                Some(d) => {
                    let n = d.attempts.entry((kind, id)).or_insert(0);
                    *n = n.saturating_add(1);
                    (
                        d.written.get(&(kind, id)).cloned(),
                        d.failing.contains(&(kind, id)),
                    )
                }
                None => (None, false),
            }
        };
        if failing {
            return Err(TransportError::Stall);
        }
        match self.gate()? {
            Gate::Hang => Err(self.hang().await),
            Gate::Fail(e) => Err(e),
            Gate::Answer(delay) => {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let data = match over {
                    Some(b) => b.into_iter().take(len).collect(),
                    None => self.replay.get_report(kind, id, len)?,
                };
                self.served()?;
                Ok(data)
            }
        }
    }

    async fn set_report(
        &self,
        kind: ReportKind,
        id: u8,
        data: &[u8],
    ) -> Result<(), TransportError> {
        match self.gate()? {
            Gate::Hang => Err(self.hang().await),
            Gate::Fail(e) => Err(e),
            Gate::Answer(delay) => {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let mut st = self.inner.lock();
                let d = st
                    .devs
                    .get_mut(&self.port)
                    .filter(|d| d.on_bus && d.devnum == self.devnum)
                    .ok_or(TransportError::Gone)?;
                d.written.insert((kind, id), data.to_vec());
                Ok(())
            }
        }
    }

    async fn read_interrupt(&self, _timeout: Duration) -> Result<Vec<u8>, TransportError> {
        Err(TransportError::Unsupported)
    }

    fn identity(&self) -> &DeviceIdentity {
        &self.identity
    }

    async fn reset(&self) -> Result<(), TransportError> {
        sim_reset(&self.inner, &self.port, Some(self.devnum))
    }
}

impl Drop for SimTransport {
    fn drop(&mut self) {
        let mut st = self.inner.lock();
        if let Some(d) = st.devs.get_mut(&self.port)
            && d.devnum == self.devnum
        {
            d.held = false;
        }
    }
}
