//! The `hid` driver and its connection: claim
//! within a deadline, status reads, and rationed-reset recovery.

use core::time::Duration;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rupsd_model::settings::{KeySpec, KeyType, L_BPU, L_BU, Layer, Scope, SettingValue};
use rupsd_types::{
    BootTime, Connection, DeviceKey, DiscoverEvent, Driver, DriverError, DumpStep, ErrorClass,
    FieldCatalogue, FieldPath, Identity, QuickPaths, RawSnapshot, RawValue, Recovery,
};
use tokio::time::{Instant, sleep, timeout};

use crate::descriptor::{ReportDescriptor, ReportKind, parse};
use crate::discover::{Discovery, UsbBus, auto_name, discover, key_of};
use crate::dump::{Captured, DUMP_RETRIES, render};
use crate::patch::{self, DescriptorPatch, PatchOutcome};
use crate::profiles::HidIdentity;
use crate::readout::{
    ReadErrorKind, Readout, identity_fields, read_all_async, read_report_async, request_len,
    walk_plan,
};
use crate::record::{Recorded, Recorder};
use crate::replay::TransportError;
use crate::reset::{ResetBudget, ResetPlan};
use crate::skip;
use crate::transport::{HidTransport, Paced, PacedConfig};
use crate::write::{self, Offered, WriteError};
use rupsd_model::profile::CommandMapping;

/// Failures in a row after which a quick report other than the status
/// ones is left to the full read.
const QUICK_FAILS_BEFORE_SKIP: u32 = 3;

/// The longest a connection holds its full read for the profile
/// (`hold_until_profile`). The daemon picks the profile within
/// milliseconds of the claim; this only bounds a profile that never
/// comes, so charge and runtime are read anyway. Shorter than the lowest
/// `policy.stale_after` (3 s).
pub const PROFILE_HOLD_MAX: Duration = Duration::from_secs(2);

/// Time for a reset device to come back before the reopen (about 1.4 s).
const RESET_SETTLE: Duration = Duration::from_millis(1_500);

/// The `hid.*` values the driver needs before a profile matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HidSettings {
    pub claim_deadline: Duration,
    pub rescan: Duration,
    /// `hid.reset: auto` is true, `never` is false.
    pub reset_enabled: bool,
    pub reset_backoff: Duration,
    pub reset_max_per_hour: u32,
    pub pacing: Duration,
    pub timeout: Duration,
    pub retries: u32,
    /// `diagnostics.ring_size`: transfers kept for the dump on Lost.
    pub ring_size: usize,
}

impl Default for HidSettings {
    fn default() -> Self {
        Self {
            claim_deadline: Duration::from_secs(2),
            rescan: Duration::from_secs(1),
            reset_enabled: true,
            reset_backoff: Duration::from_secs(30),
            reset_max_per_hour: 3,
            pacing: Duration::ZERO,
            timeout: Duration::from_secs(3),
            retries: 1,
            ring_size: 256,
        }
    }
}

impl HidSettings {
    fn paced(&self) -> PacedConfig {
        PacedConfig {
            pacing: self.pacing,
            timeout: self.timeout,
            retries: self.retries,
        }
    }
}

/// The `hid` keys with their bounds (see docs/settings.md), for
/// `KeyRegistry::add_driver("hid", ..)`.
pub fn key_specs() -> Vec<KeySpec> {
    use KeyType as T;
    let ms = |n: u64| SettingValue::Duration(Duration::from_millis(n));
    let secs = |n: u64| SettingValue::Duration(Duration::from_secs(n));
    let d = Scope::Device;
    vec![
        KeySpec::new("hid.claim_deadline", T::Duration, d, L_BPU)
            .pre_match_only()
            .default(secs(2))
            .min(secs(1))
            .max(secs(10)),
        KeySpec::new("drivers.hid.rescan", T::Duration, Scope::Host, L_BU)
            .default(secs(1))
            .min(ms(200))
            .max(secs(5)),
        KeySpec::new("hid.reset", T::Enum(&["auto", "never"]), d, L_BPU)
            .default(SettingValue::Str("auto".into())),
        KeySpec::new("hid.reset_backoff", T::Duration, d, L_BPU)
            .default(secs(30))
            .min(secs(5))
            .max(secs(3600)),
        KeySpec::new("hid.reset_max_per_hour", T::Int, d, L_BPU)
            .default(SettingValue::Int(3))
            .min(SettingValue::Int(0))
            .max(SettingValue::Int(12)),
        KeySpec::new("hid.transport.pacing", T::Duration, d, L_BPU)
            .pre_match_only()
            .default(ms(0))
            .min(ms(0))
            .max(secs(1)),
        KeySpec::new("hid.transport.timeout", T::Duration, d, L_BPU)
            .pre_match_only()
            .default(secs(3))
            .min(ms(200))
            .max(secs(30)),
        KeySpec::new("hid.transport.retries", T::Int, d, L_BPU)
            .pre_match_only()
            .default(SettingValue::Int(1))
            .min(SettingValue::Int(0))
            .max(SettingValue::Int(5)),
        KeySpec::new(
            "hid.transport.interrupt",
            T::Enum(&["off", "events", "primary"]),
            d,
            L_BPU,
        )
        .pre_match_only()
        .default(SettingValue::Str("off".into())),
        KeySpec::new(
            "hid.keep_constant_fields",
            T::Bool,
            d,
            &[Layer::Builtin, Layer::Profile],
        )
        .default(SettingValue::Bool(true)),
    ]
}

fn err(class: ErrorClass, detail: &str) -> DriverError {
    DriverError {
        class,
        detail: detail.to_owned(),
    }
}

/// Every report carrying `PowerSummary.PresentStatus` fields (a Feature
/// report wins over an Input one with the same id), else the first
/// Feature report. The claim path reads only the first.
fn is_status(path: &str) -> bool {
    path.contains("PowerSummary.") && path.contains(".PresentStatus.")
}

/// `skip` as the device can bear it: when it would drop every report
/// carrying a status usage, those reports stay (the device must stay
/// readable). Also the ids kept back that way.
fn readable_skip(desc: &ReportDescriptor, skip: &BTreeSet<u8>) -> (BTreeSet<u8>, Vec<u8>) {
    let status: BTreeSet<u8> = desc
        .fields
        .iter()
        .filter(|f| f.kind != ReportKind::Output && is_status(f.path().as_str()))
        .map(|f| f.report_id)
        .collect();
    if status.is_empty() || !status.is_subset(skip) {
        return (skip.clone(), Vec::new());
    }
    (
        skip.difference(&status).copied().collect(),
        status.into_iter().collect(),
    )
}

fn status_reports(desc: &ReportDescriptor) -> Vec<(ReportKind, u8)> {
    let mut out: Vec<(ReportKind, u8)> = Vec::new();
    for want in [ReportKind::Feature, ReportKind::Input] {
        for f in desc
            .fields
            .iter()
            .filter(|f| f.kind == want && is_status(f.path().as_str()))
        {
            if !out.iter().any(|(_, id)| *id == f.report_id) {
                out.push((want, f.report_id));
            }
        }
    }
    if out.is_empty()
        && let Some(id) = desc.report_ids(ReportKind::Feature).next()
    {
        out.push((ReportKind::Feature, id));
    }
    out
}

fn readout_error(r: &Readout) -> Option<DriverError> {
    r.errors.first().map(|e| match &e.error {
        ReadErrorKind::Transport(t) => DriverError::from(*t),
        ReadErrorKind::Codec(c) => err(ErrorClass::BadData, &format!("report decode failed: {c}")),
    })
}

/// The reports one status read fetches, in two tiers: the status reports
/// (the first is the claim read) and every report holding a path of
/// `quick.first`; then those holding one of `quick.then` and not read
/// already. Within each, a Feature report wins over an Input one with the
/// same id, unless the profile reads that id's Input report beside it
/// (`hid.input_reports`) and the path is not on the report already in.
fn quick_set(
    desc: &ReportDescriptor,
    status: &[(ReportKind, u8)],
    quick: &QuickPaths,
) -> [Vec<(ReportKind, u8)>; 2] {
    let pick = |paths: &std::collections::BTreeSet<FieldPath>,
                out: &mut Vec<(ReportKind, u8)>,
                have: &[(ReportKind, u8)]| {
        for want in [ReportKind::Feature, ReportKind::Input] {
            for f in desc
                .fields
                .iter()
                .filter(|f| f.kind == want && paths.contains(&FieldPath(f.path().to_string())))
            {
                let beside = desc.input_beside().contains(&f.report_id);
                let path = f.path();
                // A report of the same id covers the field, unless the id
                // is read both ways: then only when it carries the path.
                let covered = out.iter().chain(have).any(|&(kind, id)| {
                    id == f.report_id
                        && (!beside
                            || kind == want
                            || desc
                                .fields
                                .iter()
                                .any(|g| g.kind == kind && g.report_id == id && g.path() == path))
                });
                if !covered {
                    out.push((want, f.report_id));
                }
            }
        }
    };
    let mut first = status.to_vec();
    pick(&quick.first, &mut first, &[]);
    let mut then = Vec::new();
    pick(&quick.then, &mut then, &first);
    [first, then]
}

struct Claimed<T> {
    transport: Paced<Recorded<T>>,
    desc: ReportDescriptor,
    status: Vec<(ReportKind, u8)>,
    /// The ids dropped from `desc` (`readable_skip` of the asked ones).
    skip: BTreeSet<u8>,
}

/// Open, parse the descriptor and read the status report once, all
/// within `claim_deadline`. Nothing slow runs before that read. The
/// reports in `skip` (the profile's, once known) are dropped from the
/// parse first, so the status report is never one of them; a skip that
/// would leave no status report keeps them (`readable_skip`).
#[allow(clippy::too_many_arguments)]
async fn claim<B: UsbBus>(
    bus: &B,
    port: &str,
    usb: (u16, u16),
    s: &HidSettings,
    epoch: Instant,
    deadline: Duration,
    rec: &Arc<Recorder>,
    skip: &BTreeSet<u8>,
) -> Result<Claimed<B::Transport>, DriverError> {
    let timed_out = || {
        err(
            ErrorClass::Timeout,
            &format!("claim deadline {:?} exceeded", s.claim_deadline),
        )
    };
    if deadline.is_zero() {
        return Err(timed_out());
    }
    let run = async {
        let recorded = Recorded::new(bus.open(port, usb, s.timeout).await?, Arc::clone(rec));
        let transport = Paced::new(recorded, s.paced());
        // Belt and braces for buses that do not check the port's device.
        if transport.identity().usb != Some(usb) {
            return Err(err(ErrorClass::Gone, "a different device is on the port"));
        }
        let mut desc = parse(transport.report_descriptor())
            .map_err(|_| err(ErrorClass::BadData, "descriptor parse failed"))?;
        let (skip, _) = readable_skip(&desc, skip);
        desc.drop_reports(&skip);
        let status = status_reports(&desc);
        let first = *status
            .first()
            .ok_or_else(|| err(ErrorClass::BadData, "no status report"))?;
        let at = BootTime(epoch.elapsed());
        let r = read_report_async(&desc, &transport, first.0, first.1, at).await;
        if let Some(e) = readout_error(&r) {
            return Err(e);
        }
        Ok(Claimed {
            transport,
            desc,
            status,
            skip,
        })
    };
    timeout(deadline, run)
        .await
        .unwrap_or_else(|_| Err(timed_out()))
}

/// `hid:vid:pid@port` -> the port path and VID:PID.
fn parse_key(key: &DeviceKey) -> Option<(&str, (u16, u16))> {
    let (head, port) = key.0.split_once('@')?;
    let mut it = head.strip_prefix("hid:")?.split(':');
    let vid = u16::from_str_radix(it.next()?, 16).ok()?;
    let pid = u16::from_str_radix(it.next()?, 16).ok()?;
    it.next().is_none().then_some((port, (vid, pid)))
}

/// The `hid` driver over a USB bus.
#[derive(Debug, Clone)]
pub struct HidDriver<B> {
    bus: B,
    settings: HidSettings,
    /// Which VID:PIDs are UPSes.
    filter: fn(u16, u16) -> bool,
    /// Reset budgets per physical key, shared with every connection the
    /// driver opens, so a reopen cannot reset the hourly cap. Never held
    /// across an await.
    budgets: Budgets,
    /// When discovery last saw each key `Added`; the first open after
    /// takes the entry, so its claim deadline counts from the event.
    added: AddedAt,
}

type AddedAt = Arc<Mutex<BTreeMap<DeviceKey, Instant>>>;

/// Discovery that notes `Added` instants and clears them on `Removed`.
struct Tracked {
    inner: Discovery,
    added: AddedAt,
}

impl futures_core::Stream for Tracked {
    type Item = DiscoverEvent;

    fn poll_next(
        mut self: core::pin::Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Option<DiscoverEvent>> {
        let p = core::pin::Pin::new(&mut self.inner).poll_next(cx);
        if let core::task::Poll::Ready(Some(e)) = &p {
            let mut t = self.added.lock().unwrap_or_else(PoisonError::into_inner);
            match e {
                DiscoverEvent::Added { key, .. } => {
                    t.insert(key.clone(), Instant::now());
                }
                DiscoverEvent::Removed { key, .. } => {
                    t.remove(key);
                }
            }
        }
        p
    }
}

type Budgets = Arc<Mutex<BTreeMap<DeviceKey, ResetBudget>>>;

fn lock(b: &Budgets) -> MutexGuard<'_, BTreeMap<DeviceKey, ResetBudget>> {
    b.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<B: UsbBus + Clone> HidDriver<B> {
    pub fn new(bus: B, settings: HidSettings, filter: fn(u16, u16) -> bool) -> Self {
        Self {
            bus,
            settings,
            filter,
            budgets: Arc::default(),
            added: Arc::default(),
        }
    }

    /// Open `key`, with the claim deadline counted from `since` (the
    /// moment the add event arrived) rather than from now.
    pub async fn open_since(
        &self,
        key: &DeviceKey,
        since: Instant,
    ) -> Result<HidConnection<B>, DriverError> {
        let (port, want) =
            parse_key(key).ok_or_else(|| err(ErrorClass::Config, "malformed device key"))?;
        let deadline = self.settings.claim_deadline.saturating_sub(since.elapsed());
        let ring = Recorder::new(self.settings.ring_size);
        let c = claim(
            &self.bus,
            port,
            want,
            &self.settings,
            since,
            deadline,
            &ring,
            &BTreeSet::new(),
        )
        .await?;
        let dev = c.transport.identity().clone();
        let (vid, pid) = dev
            .usb
            .ok_or_else(|| err(ErrorClass::BadData, "device has no VID:PID"))?;
        let hid = HidIdentity::new(
            vid,
            pid,
            dev.bcd_device,
            dev.strings,
            c.transport.report_descriptor(),
        );
        let keys = matching_keys(&hid, port);
        let s = &self.settings;
        let physical_key = key_of(vid, pid, port);
        lock(&self.budgets)
            .entry(physical_key.clone())
            .or_insert_with(|| {
                ResetBudget::new(s.reset_enabled, s.reset_backoff, s.reset_max_per_hour)
            });
        Ok(HidConnection {
            bus: self.bus.clone(),
            port: port.to_owned(),
            usb: (vid, pid),
            settings: *s,
            transport: Some(c.transport),
            desc: c.desc,
            reads: [c.status.clone(), Vec::new()],
            status: c.status,
            quick: QuickPaths::default(),
            report_fails: BTreeMap::new(),
            report_errors: 0,
            rot: [0; 2],
            hid,
            identity: Identity {
                physical_key: physical_key.clone(),
                matching_keys: keys,
                auto_name: Arc::from(auto_name(port)),
            },
            catalogue: FieldCatalogue::default(),
            budgets: Arc::clone(&self.budgets),
            budget_key: physical_key,
            epoch: since,
            ring,
            dump: None,
            commands: Vec::new(),
            patches: Vec::new(),
            unlogged: false,
            skip: BTreeSet::new(),
            skip_asked: BTreeSet::new(),
            input_reports: BTreeSet::new(),
            held: None,
        })
    }
}

/// The keys `devices.<name>.match` can pin: numbers as
/// decimal strings, strings as they are, the descriptor hash as
/// lowercase hex.
pub fn matching_keys(hid: &HidIdentity, port: &str) -> BTreeMap<Arc<str>, String> {
    let mut keys: BTreeMap<Arc<str>, String> = BTreeMap::new();
    let mut put = |k: &str, v: String| keys.insert(Arc::from(k), v);
    put("hid.vid", hid.vid.to_string());
    put("hid.pid", hid.pid.to_string());
    put("hid.port", port.to_owned());
    if let Some(b) = hid.bcd_device {
        put("hid.bcd_device", b.to_string());
    }
    for (role, v) in &hid.strings {
        put(&format!("hid.{role}"), v.clone());
    }
    if let Some(h) = &hid.descriptor_sha256 {
        put("hid.descriptor_sha256", h.to_ascii_lowercase());
    }
    keys
}

impl<B: UsbBus + Clone> Driver for HidDriver<B> {
    type Conn = HidConnection<B>;

    fn discover(&self) -> impl futures_core::Stream<Item = DiscoverEvent> + Send {
        Tracked {
            inner: discover(self.bus.clone(), self.settings.rescan, self.filter),
            added: Arc::clone(&self.added),
        }
    }

    /// The first open after an `Added` counts the claim deadline from
    /// that event; later opens (retries) count from now.
    async fn open(&self, key: &DeviceKey) -> Result<HidConnection<B>, DriverError> {
        let since = self
            .added
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key)
            .unwrap_or_else(Instant::now);
        self.open_since(key, since).await
    }
}

/// One claimed device.
#[derive(Debug)]
pub struct HidConnection<B: UsbBus> {
    bus: B,
    port: String,
    usb: (u16, u16),
    settings: HidSettings,
    /// `None` only while `reopen` swaps it (the old handle is released
    /// before the new claim).
    transport: Option<Paced<Recorded<B::Transport>>>,
    desc: ReportDescriptor,
    /// Reports carrying the status fields; the first is the claim read.
    status: Vec<(ReportKind, u8)>,
    /// The paths the policy needs on every poll, once the daemon says.
    quick: QuickPaths,
    /// What one status read fetches: `status` and the reports of
    /// `quick.first`, then those of `quick.then`.
    reads: [Vec<(ReportKind, u8)>; 2],
    /// Failures in a row per quick report other than the status ones.
    report_fails: BTreeMap<(ReportKind, u8), u32>,
    /// Failed quick report reads since the connection opened.
    report_errors: u64,
    /// Where the rotation through the other quick reports goes on, per
    /// tier of `reads`.
    rot: [usize; 2],
    hid: HidIdentity,
    identity: Identity,
    /// Filled by `read_all` (the claim path does not walk the device).
    catalogue: FieldCatalogue,
    budgets: Budgets,
    budget_key: DeviceKey,
    epoch: Instant,
    /// Survives reopens: the dump on Lost covers the whole connection.
    ring: Arc<Recorder>,
    /// A diagnostic dump in progress; its reports survive a dropped call.
    dump: Option<DumpWalk>,
    /// The profile's command mappings (`set_commands`).
    commands: Vec<CommandMapping>,
    /// The profile chain's descriptor patches (`set_driver_data`), applied
    /// to `desc` once per parse of the raw descriptor.
    patches: Vec<DescriptorPatch>,
    /// `patches` has not been applied, nor its outcomes logged, yet.
    unlogged: bool,
    /// The profile chain's `skip_reports`: dropped from `desc`, never read.
    skip: BTreeSet<u8>,
    /// `skip` as the profile asked it, before `readable_skip`.
    skip_asked: BTreeSet<u8>,
    /// The profile chain's `input_reports`: ids whose Input report is
    /// read beside the Feature one (set on `desc` after each parse).
    input_reports: BTreeSet<u8>,
    /// Waiting for the profile (`hold_until_profile`) until this instant:
    /// only the status reports are read, and a full read is a status read.
    held: Option<Instant>,
}

/// Progress of one diagnostic dump (`Connection::diagnostic_dump`).
#[derive(Debug)]
struct DumpWalk {
    deadline: Instant,
    plan: Vec<(ReportKind, u8)>,
    seen: Captured,
    /// Failed attempts per report; a report is retried in a later step.
    failed: BTreeMap<(ReportKind, u8), u32>,
}

impl<B: UsbBus + Clone> HidConnection<B> {
    /// Quick report reads that failed without failing the read.
    pub fn report_errors(&self) -> u64 {
        self.report_errors
    }

    /// Count the result of one non-status quick report and log a change.
    fn note_report(&mut self, report: (ReportKind, u8), e: Option<DriverError>) {
        let fails = self.report_fails.entry(report).or_insert(0);
        let (kind, id) = report;
        match e {
            None => {
                if *fails > 0 {
                    tracing::info!(port = %self.port, ?kind, id, "quick report reads again");
                }
                *fails = 0;
            }
            Some(e) => {
                *fails = fails.saturating_add(1);
                self.report_errors = self.report_errors.saturating_add(1);
                if *fails == 1 {
                    tracing::warn!(port = %self.port, ?kind, id, "quick report failed: {}", e.detail);
                } else if *fails == QUICK_FAILS_BEFORE_SKIP {
                    tracing::warn!(
                        port = %self.port, ?kind, id,
                        "quick report failed {QUICK_FAILS_BEFORE_SKIP} times in a row; \
                         it is left to the full read"
                    );
                }
            }
        }
    }

    /// The reports one status read fetches.
    pub fn quick_reports(&self) -> Vec<(ReportKind, u8)> {
        self.reads.concat()
    }

    fn now(&self) -> BootTime {
        BootTime(self.epoch.elapsed())
    }

    /// The device's own strings ride along with every read, for the
    /// variables pipeline to map to `ups.mfr`, `ups.model`, `ups.serial`.
    fn add_identity(&self, snapshot: &mut RawSnapshot) {
        snapshot
            .fields
            .extend(identity_fields(&self.hid.strings, self.now()));
    }

    /// Give the connection the profile's command mappings (the effective
    /// ones of the matched profile).
    pub fn set_commands(&mut self, commands: Vec<CommandMapping>) {
        self.commands = commands;
    }

    /// Give the connection the profile chain's descriptor patches. They
    /// go on a fresh parse of the raw descriptor, so giving the same list
    /// again, or a different one, never patches twice; the matching hash
    /// stays the raw descriptor's. Each outcome is logged once, when the
    /// list first goes on a descriptor. `true` when the descriptor reads
    /// use changes (to raw again included).
    pub fn set_descriptor_patches(&mut self, patches: Vec<DescriptorPatch>) -> bool {
        let skip = self.skip_asked.clone();
        let input = self.input_reports.clone();
        self.set_profile_data(patches, skip, input)
    }

    /// Give the connection the profile chain's skipped reports: from now
    /// on no read, read-back or dump requests them, and no command
    /// writes through them. `true` when the descriptor reads use changes.
    pub fn set_skip_reports(&mut self, skip: BTreeSet<u8>) -> bool {
        let patches = self.patches.clone();
        let input = self.input_reports.clone();
        self.set_profile_data(patches, skip, input)
    }

    /// Give the connection the profile chain's `input_reports`: from now
    /// on the reads also fetch those ids' Input reports beside their
    /// Feature ones. `true` when the descriptor reads use changes.
    pub fn set_input_reports(&mut self, input: BTreeSet<u8>) -> bool {
        let patches = self.patches.clone();
        let skip = self.skip_asked.clone();
        self.set_profile_data(patches, skip, input)
    }

    /// Hold the full read until the profile arrives (`set_driver_data`):
    /// before that only the status reports the claim found are read, so
    /// a report the profile skips is not requested in the meantime. The
    /// daemon sends every device's profile data, even an empty one; if
    /// none comes within [`PROFILE_HOLD_MAX`] the hold ends by itself,
    /// with a warning, and the next read is a full one.
    pub fn hold_until_profile(&mut self) {
        let now = Instant::now();
        self.held = Some(now.checked_add(PROFILE_HOLD_MAX).unwrap_or(now));
        self.refresh_reads();
    }

    /// End a hold whose time is up; `true` when this call ended it.
    fn expire_hold(&mut self) -> bool {
        if self.held.is_none_or(|until| Instant::now() < until) {
            return false;
        }
        tracing::warn!(
            port = %self.port,
            "no profile data within {PROFILE_HOLD_MAX:?}; reading the device without it"
        );
        self.held = None;
        self.refresh_reads();
        true
    }

    fn set_profile_data(
        &mut self,
        patches: Vec<DescriptorPatch>,
        skip: BTreeSet<u8>,
        input: BTreeSet<u8>,
    ) -> bool {
        if patches == self.patches && skip == self.skip_asked && input == self.input_reports {
            return false;
        }
        let new_skip = skip != self.skip_asked;
        if new_skip || input != self.input_reports {
            // A dump in progress was planned with the old set.
            self.dump = None;
        }
        if patches != self.patches {
            self.unlogged = true;
        }
        self.patches = patches;
        self.skip_asked = skip;
        self.input_reports = input;
        let Some(t) = self.transport.as_ref() else {
            // Closed between recover attempts: `reopen` applies and logs
            // them before the next read.
            self.skip = self.skip_asked.clone();
            return true;
        };
        let Ok(mut desc) = parse(t.report_descriptor()) else {
            // Parsed at the claim; cannot fail on the same bytes.
            return false;
        };
        let (eff, kept) = readable_skip(&desc, &self.skip_asked);
        if new_skip && !kept.is_empty() {
            let ids: Vec<String> = kept.iter().map(|id| format!("{id:02x}")).collect();
            tracing::warn!(
                port = %self.port, reports = %ids.join(" "),
                "skip_reports would leave no status report; these are read anyway"
            );
        }
        if new_skip && !eff.is_empty() {
            let ids: Vec<String> = eff.iter().map(|id| format!("{id:02x}")).collect();
            tracing::info!(port = %self.port, reports = %ids.join(" "), "reports skipped by profile");
        }
        self.skip = eff;
        desc.drop_reports(&self.skip);
        desc.read_input_beside(&self.input_reports);
        self.patch(&mut desc);
        let changed = desc != self.desc;
        self.desc = desc;
        self.status = status_reports(&self.desc);
        self.refresh_reads();
        changed
    }

    /// What one status read fetches; only the status reports while held.
    fn refresh_reads(&mut self) {
        self.reads = if self.held.is_some() {
            [self.status.clone(), Vec::new()]
        } else {
            quick_set(&self.desc, &self.status, &self.quick)
        };
    }

    /// Apply the patches to a fresh parse; log the outcomes the first
    /// time this list is applied.
    fn patch(&mut self, desc: &mut ReportDescriptor) {
        let outcomes = patch::apply(desc, &self.patches);
        if !std::mem::take(&mut self.unlogged) {
            return;
        }
        for (p, o) in self.patches.iter().zip(&outcomes) {
            let (path, report) = (p.path.as_str(), format!("{:#04x}", p.report));
            if self.skip.contains(&p.report) {
                tracing::info!(port = %self.port, path, report, "descriptor patch: its report is skipped by the profile");
                continue;
            }
            match o {
                PatchOutcome::Applied { matched } => {
                    tracing::info!(port = %self.port, path, report, matched, "descriptor patch applied");
                }
                PatchOutcome::Unmatched => {
                    tracing::info!(port = %self.port, path, report, "descriptor patch: no matching field");
                }
                PatchOutcome::Rejected(why) => {
                    tracing::warn!(port = %self.port, path, report, "descriptor patch not applied: {why}");
                }
            }
        }
    }

    /// The commands this device offers:
    /// mapped by the profile and resolvable against the descriptor.
    pub fn offered_commands(&self) -> Vec<Offered> {
        write::offered(&self.desc, &self.commands)
    }

    /// Run a named command: the mapped field is
    /// read, changed, written back through the paced transport and read
    /// again. No caller yet outside tests.
    pub async fn write_command(&mut self, name: &str) -> Result<(), WriteError> {
        self.write_command_within(name, None)
            .await
            .map_err(|f| f.error)
    }

    /// [`write_command`](Self::write_command) within `budget`; the failure
    /// says whether the SET may have gone out.
    pub async fn write_command_within(
        &mut self,
        name: &str,
        budget: Option<Duration>,
    ) -> Result<(), write::WriteFailure> {
        let Some(transport) = self.transport.as_ref() else {
            return Err(write::WriteFailure {
                error: WriteError::Transport(TransportError::Gone),
                sent: rupsd_types::command::Sent::No,
            });
        };
        write::write_command_within(&self.desc, transport, &self.commands, name, budget).await
    }

    /// What profile matching looks at.
    pub fn hid_identity(&self) -> &HidIdentity {
        &self.hid
    }

    fn transport(&self) -> Result<&Paced<Recorded<B::Transport>>, DriverError> {
        self.transport
            .as_ref()
            .ok_or_else(|| err(ErrorClass::Gone, "device is not open"))
    }

    fn with_budget<R>(&self, f: impl FnOnce(&mut ResetBudget) -> R) -> Option<R> {
        lock(&self.budgets).get_mut(&self.budget_key).map(f)
    }

    /// Release the old handle, then claim the current instance and read
    /// the status report once.
    async fn reopen(&mut self) -> Result<(), DriverError> {
        self.transport = None;
        self.dump = None;
        let c = claim(
            &self.bus,
            &self.port,
            self.usb,
            &self.settings,
            self.epoch,
            self.settings.claim_deadline,
            &self.ring,
            &self.skip_asked,
        )
        .await?;
        self.transport = Some(c.transport);
        self.skip = c.skip;
        // The fresh parse is raw but for the skipped reports: the patches
        // go on once more, logged only if they were never applied before.
        let mut desc = c.desc;
        desc.read_input_beside(&self.input_reports);
        self.patch(&mut desc);
        self.desc = desc;
        self.status = c.status;
        self.refresh_reads();
        Ok(())
    }

    /// `None` when the listing failed: unknown, not "gone".
    async fn on_bus(&self) -> Option<bool> {
        let l = self.bus.list().await?;
        Some(
            l.iter()
                .any(|d| d.port == self.port && d.usb == Some(self.usb)),
        )
    }
}

impl<B: UsbBus + Clone> HidConnection<B> {
    /// One status read: the status reports, then the quick ones in turn.
    async fn status_read(&mut self, budget: Duration) -> Result<RawSnapshot, DriverError> {
        // A failed `recover` leaves no handle; a slow probe claims again
        // (no reset) so a silent device can answer.
        if self.transport.is_none() {
            self.reopen().await?;
            // The device answers again: the reset backoff restarts.
            self.with_budget(ResetBudget::success);
        }
        let start = Instant::now();
        // The other quick reports, minus those that keep failing (the
        // full read gives them another chance).
        let extras = self.reads.each_ref().map(|tier| {
            tier.iter()
                .copied()
                .filter(|r| {
                    !self.status.contains(r)
                        && self.report_fails.get(r).copied().unwrap_or(0) < QUICK_FAILS_BEFORE_SKIP
                })
                .collect::<Vec<_>>()
        });
        let mut snapshot = RawSnapshot::default();
        let mut outcomes: Vec<((ReportKind, u8), Option<DriverError>)> = Vec::new();
        let mut next_rot = self.rot;
        {
            let transport = self.transport()?;
            // The report with the power-status flags comes first; its
            // failure is the read's. The transport's own timeout bounds
            // it; the budget only limits what comes after.
            for &(kind, id) in &self.status {
                let r = read_report_async(&self.desc, transport, kind, id, self.now()).await;
                if let Some(e) = readout_error(&r) {
                    return Err(e);
                }
                snapshot.fields.extend(r.snapshot.fields);
            }
            // The rest rotate, each tier on its own and the policy's tier
            // first on every poll: what the budget does not reach waits for
            // the next poll, so every report of a tier is read in turn.
            let mut tried = 0usize;
            let rot = self.rot;
            'tiers: for ((tier, rot), next) in extras.iter().zip(rot).zip(next_rot.iter_mut()) {
                let n = tier.len();
                let from = rot.checked_rem(n).unwrap_or(0);
                let turn = tier.iter().copied().enumerate().cycle().skip(from).take(n);
                for (idx, (kind, id)) in turn {
                    let left = budget.saturating_sub(start.elapsed());
                    if left.is_zero() {
                        break 'tiers;
                    }
                    let read = read_report_async(&self.desc, transport, kind, id, self.now());
                    match timeout(left, read).await {
                        Ok(r) => {
                            let e = readout_error(&r);
                            if e.is_none() {
                                snapshot.fields.extend(r.snapshot.fields);
                            }
                            outcomes.push(((kind, id), e));
                            *next = idx.saturating_add(1);
                        }
                        Err(_) if tried == 0 => {
                            // Alone it does not fit: that is its failure.
                            let e = err(ErrorClass::Timeout, "quick report exceeded the budget");
                            outcomes.push(((kind, id), Some(e)));
                            *next = idx.saturating_add(1);
                            break 'tiers;
                        }
                        Err(_) => {
                            // Cut short by the budget: first in its tier
                            // next time.
                            *next = idx;
                            break 'tiers;
                        }
                    }
                    tried = tried.saturating_add(1);
                }
            }
        }
        self.rot = next_rot;
        for (report, e) in outcomes {
            self.note_report(report, e);
        }
        self.add_identity(&mut snapshot);
        Ok(snapshot)
    }

    /// One full read: every report the descriptor declares.
    async fn full_read(&mut self, budget: Duration) -> Result<RawSnapshot, DriverError> {
        let walk = read_all_async(&self.desc, self.transport()?, &[], &[], self.now());
        let r = timeout(budget, walk)
            .await
            .map_err(|_| err(ErrorClass::Timeout, "full read exceeded its budget"))?;
        if r.snapshot.fields.is_empty()
            && let Some(e) = readout_error(&r)
        {
            return Err(e);
        }
        self.catalogue = r.catalogue;
        // A report the quick read left alone gets one more try; if it
        // fails again it is left alone again.
        for n in self.report_fails.values_mut() {
            *n = (*n).min(QUICK_FAILS_BEFORE_SKIP - 1);
        }
        let mut snapshot = r.snapshot;
        self.add_identity(&mut snapshot);
        Ok(snapshot)
    }
}

impl<B: UsbBus + Clone> Connection for HidConnection<B> {
    /// Reads `descriptor_patches`, `skip_reports` and `input_reports`
    /// from each layer's `hid:` block, merges them through the chain and
    /// applies them; each patch outcome is logged here, once per device
    /// add. Ends a hold (`hold_until_profile`): then `true`, so the full
    /// read runs now.
    fn set_driver_data(&mut self, layers: &[serde_json::Value]) -> bool {
        let patches = patch::from_driver_data(layers).unwrap_or_else(|e| {
            // Checked at profile load; a bad list leaves the raw descriptor.
            tracing::warn!(port = %self.port, "profile descriptor patches not applied: {e}");
            Vec::new()
        });
        let skip = skip::from_driver_data(layers).unwrap_or_else(|e| {
            tracing::warn!(port = %self.port, "profile skip_reports not applied: {e}");
            BTreeSet::new()
        });
        let input = skip::input_reports(layers).unwrap_or_else(|e| {
            tracing::warn!(port = %self.port, "profile input_reports not applied: {e}");
            BTreeSet::new()
        });
        let held = self.held.take().is_some();
        let changed = self.set_profile_data(patches, skip, input);
        if held {
            self.refresh_reads();
        }
        changed || held
    }

    fn set_commands(&mut self, commands: Vec<CommandMapping>) {
        HidConnection::set_commands(self, commands);
    }

    fn offered_commands(&self) -> Vec<Offered> {
        HidConnection::offered_commands(self)
    }

    async fn write_command(
        &mut self,
        name: &str,
        budget: Duration,
    ) -> Result<(), rupsd_types::command::CommandFailure> {
        self.write_command_within(name, Some(budget))
            .await
            .map_err(|f| rupsd_types::command::CommandFailure {
                sent: f.sent,
                error: DriverError::from(f.error),
            })
    }

    fn set_quick_paths(&mut self, paths: &QuickPaths) {
        if self.quick != *paths {
            self.quick = paths.clone();
            self.refresh_reads();
        }
    }

    fn set_epoch_age(&mut self, age: Duration) {
        // An age longer than the clock has run cannot be placed; keep
        // the driver's own epoch then.
        if let Some(epoch) = Instant::now().checked_sub(age) {
            self.epoch = epoch;
        }
    }

    fn identity(&self) -> &Identity {
        &self.identity
    }

    fn catalogue(&self) -> &FieldCatalogue {
        &self.catalogue
    }

    async fn read_status(&mut self, budget: Duration) -> Result<RawSnapshot, DriverError> {
        // The hold ran out: this read is the full read it held back.
        if self.expire_hold() {
            return self.full_read(budget).await;
        }
        self.status_read(budget).await
    }

    async fn read_all(&mut self, budget: Duration) -> Result<RawSnapshot, DriverError> {
        self.expire_hold();
        if self.held.is_some() {
            // The profile may skip a report the walk would request.
            return self.status_read(budget).await;
        }
        self.full_read(budget).await
    }

    async fn write(&mut self, _path: &FieldPath, _raw: RawValue) -> Result<(), DriverError> {
        Err(err(
            ErrorClass::Config,
            "raw field writes are not supported; use a named command",
        ))
    }

    fn ring_dump(&self) -> Option<String> {
        Some(self.ring.dump())
    }

    /// One report per step, recorded before the step returns. At the
    /// end the same fixture text `rupsd dump` writes, redacted, without
    /// the host comment lines (the caller adds its own).
    async fn diagnostic_step(&mut self, budget: Duration) -> Result<DumpStep, DriverError> {
        self.expire_hold();
        if self.held.is_some() {
            return Err(err(ErrorClass::Busy, "the device waits for its profile"));
        }
        let now = Instant::now();
        if self.dump.is_none() {
            self.dump = Some(DumpWalk {
                deadline: now.checked_add(budget).unwrap_or(now),
                plan: walk_plan(&self.desc),
                seen: Captured::new(),
                failed: BTreeMap::new(),
            });
        }
        let Some(w) = &self.dump else {
            return Err(err(ErrorClass::Config, "no dump in progress"));
        };
        if Instant::now() >= w.deadline {
            self.dump = None;
            return Err(err(ErrorClass::Timeout, "dump exceeded its budget"));
        }
        if let Some(&(kind, id)) = w.plan.iter().find(|k| !w.seen.contains_key(k)) {
            let len = request_len(&self.desc, kind, id);
            // One attempt per step: a failure is retried in a later
            // step (the worker's next gap), up to the normal retries.
            let r = self.transport()?.get_report_once(kind, id, len).await;
            let retries = DUMP_RETRIES;
            if let Some(w) = &mut self.dump {
                let retry = matches!(r, Err(TransportError::Timeout | TransportError::Stall)) && {
                    let n = w.failed.entry((kind, id)).or_insert(0);
                    *n = n.saturating_add(1);
                    *n <= retries
                };
                if !retry {
                    w.seen.insert((kind, id), r);
                }
            }
            return Ok(DumpStep::More);
        }
        let Some(w) = self.dump.take() else {
            return Err(err(ErrorClass::Config, "no dump in progress"));
        };
        // Stall and Timeout become ERR lines; anything else (the device
        // left, an I/O error) makes the dump unfaithful.
        if let Some(e) = w.seen.values().find_map(|r| match r {
            Err(TransportError::Stall | TransportError::Timeout) | Ok(_) => None,
            Err(e) => Some(*e),
        }) {
            return Err(DriverError::from(e));
        }
        let t = self.transport()?;
        let (text, _) = render(
            w.seen,
            t.identity(),
            t.report_descriptor().to_vec(),
            self.port.clone(),
            self.usb,
            true,
            None,
            &self.skip,
            &crate::dump::embedded_db(),
            None,
        )
        .map_err(|e| err(ErrorClass::BadData, &e.to_string()))?;
        Ok(DumpStep::Done(text))
    }

    fn diagnostic_step_cost(&self) -> Duration {
        // One attempt per step.
        self.settings.timeout.saturating_add(self.settings.pacing)
    }

    fn diagnostic_abort(&mut self) {
        self.dump = None;
    }

    async fn recover(&mut self) -> Recovery {
        loop {
            if self.on_bus().await == Some(false) {
                return Recovery::Gone;
            }
            match self.reopen().await {
                Ok(()) => {
                    self.with_budget(ResetBudget::success);
                    return Recovery::Reopened;
                }
                Err(e) if e.class == ErrorClass::Gone => return Recovery::Gone,
                Err(_) => {}
            }
            let plan = self.with_budget(|b| b.plan(Instant::now()));
            match plan {
                None | Some(ResetPlan::Never) => {
                    return Recovery::NeedsIntervention {
                        hint: "needs physical replug".into(),
                    };
                }
                Some(ResetPlan::Wait(d)) => sleep(d).await,
            }
            // Never reset on a guess: re-list after the wait, and when
            // the listing fails skip this round and retry after backoff.
            // The budget is re-checked and charged in one lock below.
            match self.on_bus().await {
                Some(false) => return Recovery::Gone,
                None => {
                    sleep(self.settings.reset_backoff).await;
                    continue;
                }
                Some(true) => {}
            }
            // Plan was made before the wait, other connections on this
            // key may have used the budget since: take atomically.
            if self.with_budget(|b| b.try_take(Instant::now())) != Some(true) {
                return Recovery::NeedsIntervention {
                    hint: "needs physical replug".into(),
                };
            }
            // The outcome shows in the next reopen. The reset targets the
            // current instance, not our possibly dead handle.
            let _ = self
                .ring
                .record("reset", String::new(), self.bus.reset(&self.port, self.usb))
                .await;
            sleep(RESET_SETTLE).await;
        }
    }
}
