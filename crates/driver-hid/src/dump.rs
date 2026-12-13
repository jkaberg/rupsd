//! `rupsd dump` for the `hid` driver.
//!
//! Opens one device, reads every report once through a read-only capture
//! wrapper and renders a fixture plus a redacted host summary. Generic
//! over [`UsbBus`]: tests use `SimBus`, only the binary names `NusbBus`.

use core::time::Duration;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::{Mutex, PoisonError};

use rupsd_model::profile_db::{How, Origin, ProfileDb, ProfileMatcher, select};
use rupsd_types::{BootTime, Identity};
use thiserror::Error;

use crate::descriptor::{DescriptorError, ReportKind, parse};
use crate::discover::{UsbBus, auto_name, key_of};
use crate::driver::matching_keys;
use crate::fixture::{ErrKind, HidFixture, WriteError};
use crate::profiles::{EMBEDDED, HidIdentity, HidMatcher, driver_spec};
use crate::readout::read_all_async;
use crate::replay::{DeviceIdentity, TransportError};
use crate::transport::{HidTransport, Paced, PacedConfig};

/// Retries per report, standalone and through the daemon alike, so both
/// outputs match whatever the profile's `retries` is.
pub const DUMP_RETRIES: u32 = 1;

/// Bound on the claim; a dump never resets the device.
const CLAIM_DEADLINE: Duration = Duration::from_secs(2);

/// Generic, redacted facts about the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostSummary {
    pub kernel: String,
    pub distro: String,
    pub rupsd_version: String,
    /// Stands in for the hostname.
    pub node_id: String,
}

/// The `devices.<name>.profile` pin of the device with this identity.
pub type PinOf = Arc<dyn Fn(&Identity) -> Option<String> + Send + Sync>;

/// The profiles a standalone dump picks from, as the daemon would: its
/// db (`profiles.d` included) and the `devices.<name>.profile` pin of
/// the device with this identity.
#[derive(Clone)]
pub struct DumpProfiles {
    pub db: Arc<ProfileDb>,
    pub pinned: PinOf,
}

impl core::fmt::Debug for DumpProfiles {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DumpProfiles").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub struct DumpOptions {
    /// Port path to dump; `None` picks the only known UPS.
    pub port: Option<String>,
    pub redact: bool,
    pub host: HostSummary,
    /// Per request attempt.
    pub timeout: Duration,
    /// Gap between requests.
    pub pacing: Duration,
    /// `None`: the embedded profiles, no pin.
    pub profiles: Option<DumpProfiles>,
}

#[derive(Debug, Error)]
pub enum DumpError {
    #[error("no HID UPS found")]
    NoDevice,
    #[error("cannot list USB devices; name the device with --port")]
    List,
    #[error("the device was not claimed within 2 s")]
    ClaimTimeout,
    #[error("reading the device failed: {0}")]
    Read(TransportError),
    #[error("several HID UPSes found, pick one with --port: {}", .0.join(", "))]
    Several(Vec<String>),
    #[error("cannot open the device: {0}")]
    Open(TransportError),
    #[error("bad report descriptor: {0}")]
    Descriptor(DescriptorError),
    #[error("cannot write the fixture: {0}")]
    Write(WriteError),
}

#[derive(Debug)]
pub struct DumpOutput {
    /// The fixture text.
    pub text: String,
    /// The matched (or generic) profile id.
    pub profile: Option<String>,
    /// Printed to the user; set with `--no-redact`.
    pub warning: Option<String>,
}

pub(crate) fn embedded_db() -> ProfileDb {
    let src: Vec<_> = EMBEDDED
        .iter()
        .map(|(n, t)| (Origin::Embedded, *n, *t))
        .collect();
    ProfileDb::new(&[driver_spec()], &src)
}

/// Whether some embedded profile claims this VID:PID.
pub fn known_ups(vid: u16, pid: u16) -> bool {
    // Discovery asks for every device on every scan: parse the embedded
    // profiles once and keep only their `hid` match blocks.
    static BLOCKS: std::sync::LazyLock<Vec<serde_json::Value>> = std::sync::LazyLock::new(|| {
        embedded_db()
            .profiles()
            .filter(|p| !p.is_abstract)
            .filter_map(|p| p.match_blocks.get("hid").cloned())
            .collect()
    });
    let m = HidMatcher::new(HidIdentity::new(vid, pid, None, BTreeMap::new(), &[]));
    BLOCKS.iter().any(|b| m.pre_match_applies(b))
}

pub(crate) type Captured = BTreeMap<(ReportKind, u8), Result<Vec<u8>, TransportError>>;

/// Read-only wrapper that remembers the last answer of every report.
struct Capture<T> {
    inner: T,
    seen: Mutex<Captured>,
}

impl<T: HidTransport> HidTransport for Capture<T> {
    fn report_descriptor(&self) -> &[u8] {
        self.inner.report_descriptor()
    }

    async fn get_report(
        &self,
        kind: ReportKind,
        id: u8,
        len: usize,
    ) -> Result<Vec<u8>, TransportError> {
        let r = self.inner.get_report(kind, id, len).await;
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((kind, id), r.clone());
        r
    }

    /// A dump never writes to the device.
    async fn set_report(&self, _: ReportKind, _: u8, _: &[u8]) -> Result<(), TransportError> {
        Err(TransportError::ReadOnly)
    }

    async fn read_interrupt(&self, _: Duration) -> Result<Vec<u8>, TransportError> {
        Err(TransportError::Unsupported)
    }

    fn identity(&self) -> &DeviceIdentity {
        self.inner.identity()
    }

    fn attempt_timed_out(&self) {
        self.inner.attempt_timed_out();
    }
}

fn one_line(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// The `# host ...` comment lines of a dump.
pub fn host_comments(h: &HostSummary, profile: Option<&str>) -> Vec<String> {
    vec![
        format!("# host node {}", one_line(&h.node_id)),
        format!("# host kernel {}", one_line(&h.kernel)),
        format!("# host distro {}", one_line(&h.distro)),
        format!("# host rupsd {}", one_line(&h.rupsd_version)),
        format!("# host profile {}", profile.unwrap_or("none")),
    ]
}

/// The comment line naming the reports a profile skips (none: no line).
fn skipped_comment(skipped: &BTreeSet<u8>) -> Option<String> {
    let ids: Vec<String> = skipped.iter().map(|id| format!("{id:02x}")).collect();
    (!ids.is_empty()).then(|| format!("# skipped by profile: {}", ids.join(" ")))
}

/// The reports the selected profile's chain skips, and the ids whose
/// Input report it reads beside the Feature one.
fn chain_ids(
    db: &ProfileDb,
    hid: HidIdentity,
    pinned: Option<&str>,
) -> (BTreeSet<u8>, BTreeSet<u8>) {
    let sel = select(db, &HidMatcher::new(hid), pinned);
    let Some(chain) = sel.profile.and_then(|p| db.chain(&p.id).ok()) else {
        return Default::default();
    };
    let layers = || chain.iter().filter_map(|p| p.driver_data.as_ref());
    (
        crate::skip::from_driver_data(layers()).unwrap_or_default(),
        crate::skip::input_reports(layers()).unwrap_or_default(),
    )
}

/// Build the fixture text from what was read. Returns the text and the
/// matched profile id. Shared by `rupsd dump` and the connection's
/// diagnostic dump. `host` adds the comment lines; `skipped` (the
/// reports the profile never reads) adds one more.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render(
    seen: Captured,
    ident: &DeviceIdentity,
    desc_bytes: Vec<u8>,
    port: String,
    usb: (u16, u16),
    redact: bool,
    host: Option<&HostSummary>,
    skipped: &BTreeSet<u8>,
    db: &ProfileDb,
    pinned: Option<&str>,
) -> Result<(String, Option<String>), DumpError> {
    let hid = HidIdentity::new(
        usb.0,
        usb.1,
        ident.bcd_device,
        ident.strings.clone(),
        &desc_bytes,
    );
    let sel = select(db, &HidMatcher::new(hid), pinned);
    let profile = sel.profile.map(|p| p.id.clone());
    let garbage = sel.how != How::Generic
        && profile
            .as_deref()
            .and_then(|id| db.chain(id).ok())
            .and_then(|c| c.iter().rev().find_map(|p| p.identity.serial_is_garbage))
            .unwrap_or(false);

    let mut fx = HidFixture {
        usb: Some(usb),
        bcd_device: ident.bcd_device,
        strings: ident.strings.clone(),
        port: Some(port),
        descriptor: desc_bytes,
        ..HidFixture::default()
    };
    if redact {
        fx.strings.retain(|k, _| {
            matches!(k.as_str(), "manufacturer" | "product") || (k == "serial" && garbage)
        });
    }
    for ((kind, id), r) in seen {
        match (r, kind) {
            (Ok(b), ReportKind::Input) => {
                fx.input.insert(id, b);
            }
            (Ok(b), _) => {
                fx.feature.insert(id, b);
            }
            (Err(TransportError::Stall), k) => {
                fx.errors.insert((k, id), ErrKind::Stall);
            }
            (Err(TransportError::Timeout), k) => {
                fx.errors.insert((k, id), ErrKind::Timeout);
            }
            (Err(_), _) => {}
        }
    }
    if let Some(h) = host {
        fx.comments = host_comments(h, profile.as_deref());
    }
    fx.comments.extend(skipped_comment(skipped));
    let text = fx.write().map_err(DumpError::Write)?;
    Ok((text, profile))
}

/// Dump the one (or the `--port`) device on `bus`. `known` says which
/// VID:PIDs count as a UPS when no port is given.
pub async fn dump<B: UsbBus>(
    bus: &B,
    opts: &DumpOptions,
    known: fn(u16, u16) -> bool,
) -> Result<DumpOutput, DumpError> {
    let listed = bus.list().await.ok_or(DumpError::List)?;
    let mut found: Vec<_> = listed
        .into_iter()
        .filter_map(|l| {
            let usb = l.usb?;
            match &opts.port {
                Some(p) => (*p == l.port).then_some((l.port, usb)),
                None => known(usb.0, usb.1).then_some((l.port, usb)),
            }
        })
        .collect();
    found.sort();
    let (port, usb) = match found.as_slice() {
        [] => return Err(DumpError::NoDevice),
        [one] => one.clone(),
        many => {
            return Err(DumpError::Several(
                many.iter().map(|(p, _)| p.clone()).collect(),
            ));
        }
    };
    let t = tokio::time::timeout(CLAIM_DEADLINE, bus.open(&port, usb, opts.timeout))
        .await
        .map_err(|_| DumpError::ClaimTimeout)?
        .map_err(DumpError::Open)?;
    let desc_bytes = t.report_descriptor().to_vec();
    let ident = t.identity().clone();
    let mut desc = parse(&desc_bytes).map_err(DumpError::Descriptor)?;
    // The reports the profile the daemon would pick skips are never
    // requested.
    let hid = HidIdentity::new(
        usb.0,
        usb.1,
        ident.bcd_device,
        ident.strings.clone(),
        &desc_bytes,
    );
    let embedded;
    let (db, pinned) = match &opts.profiles {
        Some(p) => {
            let id = Identity {
                physical_key: key_of(usb.0, usb.1, &port),
                matching_keys: matching_keys(&hid, &port),
                auto_name: Arc::from(auto_name(&port)),
            };
            (&*p.db, (p.pinned)(&id))
        }
        None => {
            embedded = embedded_db();
            (&embedded, None)
        }
    };
    let (skipped, input) = chain_ids(db, hid, pinned.as_deref());
    desc.drop_reports(&skipped);
    desc.read_input_beside(&input);
    let cap = Paced::new(
        Capture {
            inner: t,
            seen: Mutex::default(),
        },
        PacedConfig {
            pacing: opts.pacing,
            timeout: opts.timeout,
            retries: DUMP_RETRIES,
        },
    );
    let _ = read_all_async(&desc, &cap, &[], &[], BootTime(Duration::ZERO)).await;
    let seen = cap
        .inner()
        .seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    drop(cap);
    // Stall and Timeout are recorded as ERR lines; anything else (the
    // device left, an I/O error) makes the dump unfaithful.
    if let Some(e) = seen.values().find_map(|r| match r {
        Err(TransportError::Stall | TransportError::Timeout) | Ok(_) => None,
        Err(e) => Some(*e),
    }) {
        return Err(DumpError::Read(e));
    }

    let (text, profile) = render(
        seen,
        &ident,
        desc_bytes,
        port,
        usb,
        opts.redact,
        Some(&opts.host),
        &skipped,
        db,
        pinned.as_deref(),
    )?;
    Ok(DumpOutput {
        text,
        profile,
        warning: (!opts.redact)
            .then(|| "warning: --no-redact: the dump may contain the device serial".to_owned()),
    })
}
