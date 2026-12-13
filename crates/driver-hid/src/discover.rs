//! Discovery for the `hid` driver: hotplug plus
//! a periodic rescan, folded into one `DiscoverEvent` stream.
//!
//! Hotplug is only a trigger. Every trigger re-lists the bus and diffs
//! the result against the table, so a hotplug and a rescan that see the
//! same appearance give one `Added`.

use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll};
use core::time::Duration;
use std::collections::BTreeMap;

use futures_core::Stream;
use rupsd_types::device::{DeviceKey, DiscoverEvent};
use tokio::sync::{broadcast, mpsc};

use crate::nusb_transport::{NusbTransport, nusb_err, port_path, probe_descriptor};
use crate::replay::TransportError;
use crate::sim::{Listing, SimBus, SimTransport};
use crate::transport::HidTransport;

/// USB interface class of HID.
const HID_CLASS: u8 = 3;

/// What discovery needs from a USB bus.
pub trait UsbBus: Send + Sync + 'static {
    /// The handle type `open` returns.
    type Transport: HidTransport;
    /// Devices on the bus now, or `None` when listing failed (the
    /// caller keeps its table rather than reading it as "all gone").
    fn list(&self) -> impl Future<Output = Option<Vec<Listing>>> + Send;
    /// One `()` per hotplug event; the content is re-read with `list`.
    fn hotplug(&self) -> mpsc::Receiver<()>;
    /// A cheap token that changes whenever a device comes or goes, so a
    /// timed rescan can skip `list` while nothing moved. `None` when the
    /// bus cannot tell: then every rescan lists.
    fn generation(&self) -> Option<u64> {
        None
    }
    /// Open the CURRENT instance of the device on `port`: choose the
    /// interface ([`choose_interface`]), detach, claim and read the
    /// report descriptor. `timeout` bounds each transfer.
    /// `Gone` when the device on the port is not `usb` (VID:PID): a
    /// different device must never be claimed.
    fn open(
        &self,
        port: &str,
        usb: (u16, u16),
        timeout: Duration,
    ) -> impl Future<Output = Result<Self::Transport, TransportError>> + Send;
    /// USB-reset the CURRENT instance on `port`. Opens it afresh, so a
    /// dead handle of an older instance is not involved. `Gone` when
    /// nothing, or a device other than `usb`, is on the port.
    fn reset(
        &self,
        port: &str,
        usb: (u16, u16),
    ) -> impl Future<Output = Result<(), TransportError>> + Send;
}

/// HID-class interface numbers, in listing order. Never a fallback to
/// interface 0, so a non-HID device is never claimed.
fn hid_interfaces(interfaces: impl IntoIterator<Item = (u8, u8)>) -> Vec<u8> {
    interfaces
        .into_iter()
        .filter(|&(class, _)| class == HID_CLASS)
        .map(|(_, n)| n)
        .collect()
}

/// What reading an interface's report descriptor before claiming gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// The report descriptor.
    Descriptor(Vec<u8>),
    /// Another user (another rupsd process, or an older handle of ours)
    /// holds the interface through usbfs.
    Held,
    /// Could not tell.
    Unknown,
}

/// Usage pages of a power device: Power Device and Battery System.
const POWER_PAGES: [u16; 2] = [0x84, 0x85];

/// The report descriptor holds an application collection on a power
/// usage page. An unparsable descriptor does not.
pub fn is_power_device(descriptor: &[u8]) -> bool {
    let Ok(d) = crate::descriptor::parse(descriptor) else {
        return false;
    };
    d.fields
        .iter()
        .flat_map(|f| &f.collections)
        .chain(d.arrays.iter().flat_map(|a| &a.collections))
        .any(|c| c.kind == 1 && c.usage.is_some_and(|u| POWER_PAGES.contains(&u.page)))
}

/// The interface to claim among `interfaces` (`(class, number)`). One
/// HID interface: that one, and `probe` is never called. Several: the
/// first whose report descriptor, as `probe` reads it without claiming,
/// is a power device. If none is and some interface is held by another
/// usbfs user, `Busy`: the power device may be the held one, and the
/// vendor one must not be claimed in its place. Otherwise the first.
pub async fn choose_interface<P, F>(
    interfaces: impl IntoIterator<Item = (u8, u8)>,
    mut probe: P,
) -> Result<u8, TransportError>
where
    P: FnMut(u8) -> F,
    F: Future<Output = Probe>,
{
    let hid = hid_interfaces(interfaces);
    let [first, rest @ ..] = hid.as_slice() else {
        return Err(TransportError::Unsupported);
    };
    if rest.is_empty() {
        return Ok(*first);
    }
    let mut held = false;
    for &n in &hid {
        match probe(n).await {
            Probe::Descriptor(d) if is_power_device(&d) => return Ok(n),
            Probe::Held => held = true,
            Probe::Descriptor(_) | Probe::Unknown => {}
        }
    }
    if held {
        Err(TransportError::Busy)
    } else {
        Ok(*first)
    }
}

fn same_usb(found: Option<(u16, u16)>, want: (u16, u16)) -> Result<(), TransportError> {
    if found == Some(want) {
        Ok(())
    } else {
        Err(TransportError::Gone)
    }
}

impl UsbBus for SimBus {
    type Transport = SimTransport;

    async fn open(
        &self,
        port: &str,
        usb: (u16, u16),
        _timeout: Duration,
    ) -> Result<SimTransport, TransportError> {
        same_usb(self.usb_on(port), usb)?;
        let ifs = self.interfaces_on(port).ok_or(TransportError::Gone)?;
        let ifnum = choose_interface(ifs, |n| core::future::ready(self.probe(port, n))).await?;
        SimBus::open_interface(self, port, ifnum)
    }

    async fn reset(&self, port: &str, usb: (u16, u16)) -> Result<(), TransportError> {
        same_usb(self.usb_on(port), usb)?;
        SimBus::reset(self, port)
    }

    async fn list(&self) -> Option<Vec<Listing>> {
        Some(SimBus::list(self))
    }

    fn hotplug(&self) -> mpsc::Receiver<()> {
        let (tx, rx) = mpsc::channel(16);
        let mut sub = self.subscribe();
        tokio::spawn(async move {
            // Lagged: events were lost, one trigger covers them.
            while let Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) = sub.recv().await {
                if tx.send(()).await.is_err() {
                    break;
                }
            }
        });
        rx
    }
}

/// The real bus through `nusb`. Never constructed by tests.
#[derive(Debug, Clone, Copy, Default)]
pub struct NusbBus;

impl UsbBus for NusbBus {
    type Transport = NusbTransport;

    /// Code only: never run by tests.
    async fn open(
        &self,
        port: &str,
        usb: (u16, u16),
        timeout: Duration,
    ) -> Result<NusbTransport, TransportError> {
        let info = nusb::list_devices()
            .await
            .map_err(|_| TransportError::Gone)?
            .find(|i| port_path(i.busnum(), i.port_chain()) == port)
            .ok_or(TransportError::Gone)?;
        same_usb(Some((info.vendor_id(), info.product_id())), usb)?;
        let ifs: Vec<(u8, u8)> = info
            .interfaces()
            .map(|i| (i.class(), i.interface_number()))
            .collect();
        let settled = core::sync::atomic::AtomicBool::new(false);
        let ifnum =
            choose_interface(ifs, |n| probe_descriptor(&info, n, timeout, &settled)).await?;
        NusbTransport::open(&info, ifnum, timeout).await
    }

    /// Code only: never run by tests.
    async fn reset(&self, port: &str, usb: (u16, u16)) -> Result<(), TransportError> {
        let info = nusb::list_devices()
            .await
            .map_err(|_| TransportError::Gone)?
            .find(|i| port_path(i.busnum(), i.port_chain()) == port)
            .ok_or(TransportError::Gone)?;
        same_usb(Some((info.vendor_id(), info.product_id())), usb)?;
        let device = info.open().await.map_err(|e| nusb_err(&e))?;
        device.reset().await.map_err(|e| nusb_err(&e))
    }

    async fn list(&self) -> Option<Vec<Listing>> {
        match nusb::list_devices().await {
            Ok(it) => Some(
                it.map(|i| Listing {
                    port: port_path(i.busnum(), i.port_chain()),
                    usb: Some((i.vendor_id(), i.product_id())),
                    devnum: u32::from(i.device_address()),
                })
                .collect(),
            ),
            Err(e) => {
                tracing::warn!("usb list failed: {e}");
                None
            }
        }
    }

    /// The mtimes of `/dev/bus/usb` and its bus directories: device nodes
    /// are made and removed there, which bumps them. A handful of `stat`s,
    /// against a full sysfs walk for `list`.
    fn generation(&self) -> Option<u64> {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let root = std::path::Path::new("/dev/bus/usb");
        let stamp = |m: &std::fs::Metadata| {
            use std::os::unix::fs::MetadataExt;
            (m.mtime(), m.mtime_nsec(), m.ino())
        };
        let mut sum = {
            let mut h = DefaultHasher::new();
            stamp(&std::fs::metadata(root).ok()?).hash(&mut h);
            h.finish()
        };
        for e in std::fs::read_dir(root).ok()? {
            let e = e.ok()?;
            let mut h = DefaultHasher::new();
            e.file_name().hash(&mut h);
            stamp(&e.metadata().ok()?).hash(&mut h);
            // Order-free: read_dir promises no order.
            sum = sum.wrapping_add(h.finish());
        }
        Some(sum)
    }

    fn hotplug(&self) -> mpsc::Receiver<()> {
        let (tx, rx) = mpsc::channel(16);
        if let Ok(mut watch) = nusb::watch_devices() {
            tokio::spawn(async move {
                loop {
                    let ev = core::future::poll_fn(|cx| Pin::new(&mut watch).poll_next(cx)).await;
                    if ev.is_none() || tx.send(()).await.is_err() {
                        break;
                    }
                }
            });
        }
        rx
    }
}

/// Auto-name slug from a port path: `1-5` -> `ups_1_5`.
pub fn auto_name(port: &str) -> String {
    format!("ups_{}", port.replace(['-', '.'], "_"))
}

pub(crate) fn key_of(vid: u16, pid: u16, port: &str) -> DeviceKey {
    DeviceKey(format!("hid:{vid:04x}:{pid:04x}@{port}"))
}

/// The event stream of [`discover`].
#[derive(Debug)]
pub struct Discovery(mpsc::Receiver<DiscoverEvent>);

impl Stream for Discovery {
    type Item = DiscoverEvent;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<DiscoverEvent>> {
        self.0.poll_recv(cx)
    }
}

/// A timed rescan lists at least this often even when the bus
/// generation did not move, in case a change kept the same stamps.
const FULL_RESCAN: Duration = Duration::from_secs(60);

/// Merge hotplug triggers with a rescan every `rescan`. `filter` says
/// which VID:PIDs are UPSes. Must run inside a tokio runtime; dropping
/// the stream stops it.
pub fn discover<B, F>(bus: B, rescan: Duration, filter: F) -> Discovery
where
    B: UsbBus,
    F: Fn(u16, u16) -> bool + Send + 'static,
{
    let (tx, rx) = mpsc::channel(64);
    tokio::spawn(async move {
        let mut hot = bus.hotplug();
        let mut hot_open = true;
        let mut tick = crate::tick::Phased::new(rescan);
        let mut table: BTreeMap<DeviceKey, String> = BTreeMap::new();
        // The generation the table was listed at; `None` forces a list.
        let mut seen: Option<u64> = None;
        let mut last_list = tokio::time::Instant::now();
        loop {
            let timed = tokio::select! {
                () = tx.closed() => return,
                _ = tick.tick() => true,
                h = hot.recv(), if hot_open => {
                    if h.is_none() {
                        hot_open = false;
                    }
                    false
                }
            };
            // Read before listing: a change during the list shows next time.
            let now_gen = bus.generation();
            if timed && now_gen.is_some() && now_gen == seen && last_list.elapsed() < FULL_RESCAN {
                continue;
            }
            let Some(listed) = bus.list().await else {
                seen = None;
                continue;
            };
            seen = now_gen;
            last_list = tokio::time::Instant::now();
            let now: BTreeMap<DeviceKey, String> = listed
                .into_iter()
                .filter_map(|l| {
                    let (v, p) = l.usb?;
                    filter(v, p).then(|| (key_of(v, p, &l.port), l.devnum.to_string()))
                })
                .collect();
            let mut out = Vec::new();
            for (k, inst) in &table {
                if now.get(k) != Some(inst) {
                    out.push(DiscoverEvent::Removed {
                        key: k.clone(),
                        instance: inst.clone(),
                    });
                }
            }
            for (k, inst) in &now {
                if table.get(k) != Some(inst) {
                    out.push(DiscoverEvent::Added {
                        key: k.clone(),
                        instance: inst.clone(),
                    });
                }
            }
            table = now;
            for e in out {
                if tx.send(e).await.is_err() {
                    return;
                }
            }
        }
    });
    Discovery(rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_a_hid_interface_is_claimed() {
        assert_eq!(hid_interfaces([(0, 8), (3, 1)]), vec![1]);
        assert!(hid_interfaces([(0, 0), (8, 1)]).is_empty());
        let none = |_| core::future::ready(Probe::Unknown);
        assert_eq!(
            choose_interface([(0, 0), (8, 1)], none).await,
            Err(TransportError::Unsupported)
        );
        assert_eq!(
            choose_interface([], none).await,
            Err(TransportError::Unsupported)
        );
    }

    // Usage Page 0x84, Usage 0x04, Collection (Application), one Feature
    // byte, End Collection.
    const UPS: &[u8] = &[
        0x05, 0x84, 0x09, 0x04, 0xA1, 0x01, 0x09, 0x30, 0x75, 0x08, 0x95, 0x01, 0xB1, 0x02, 0xC0,
    ];
    // The same on a vendor page.
    const VENDOR: &[u8] = &[
        0x06, 0x00, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x09, 0x02, 0x75, 0x08, 0x95, 0x01, 0xB1, 0x02,
        0xC0,
    ];

    #[test]
    fn power_device_is_an_application_collection_on_0x84_or_0x85() {
        assert!(is_power_device(UPS));
        let battery: Vec<u8> = [&[0x05, 0x85][..], UPS.get(2..).unwrap_or_default()].concat();
        assert!(is_power_device(&battery));
        assert!(!is_power_device(VENDOR));
        assert!(!is_power_device(&[]));
        assert!(!is_power_device(&[0xFF, 0xFF]));
    }

    #[tokio::test]
    async fn one_hid_interface_never_probes() {
        let mut probes = 0;
        let n = choose_interface([(3, 0)], |_| {
            probes += 1;
            core::future::ready(Probe::Unknown)
        })
        .await;
        assert_eq!((n, probes), (Ok(0), 0));
        // A non-HID interface beside it does not make it "several".
        let n = choose_interface([(8, 0), (3, 2)], |_| {
            probes += 1;
            core::future::ready(Probe::Unknown)
        })
        .await;
        assert_eq!((n, probes), (Ok(2), 0));
    }

    #[tokio::test]
    async fn several_pick_the_power_device_else_the_first() {
        let desc = |n: u8| {
            core::future::ready(Probe::Descriptor(
                if n == 1 { UPS } else { VENDOR }.to_vec(),
            ))
        };
        assert_eq!(choose_interface([(3, 0), (3, 1)], desc).await, Ok(1));
        let vendor = |_| core::future::ready(Probe::Descriptor(VENDOR.to_vec()));
        assert_eq!(choose_interface([(3, 0), (3, 1)], vendor).await, Ok(0));
        let unknown = |_| core::future::ready(Probe::Unknown);
        assert_eq!(choose_interface([(3, 0), (3, 1)], unknown).await, Ok(0));
    }

    #[tokio::test]
    async fn a_held_interface_without_a_power_device_is_busy() {
        let held = |n: u8| {
            core::future::ready(if n == 1 {
                Probe::Held
            } else {
                Probe::Descriptor(VENDOR.to_vec())
            })
        };
        assert_eq!(
            choose_interface([(3, 0), (3, 1)], held).await,
            Err(TransportError::Busy)
        );
        // A power device found elsewhere still wins.
        let found = |n: u8| {
            core::future::ready(if n == 0 {
                Probe::Held
            } else {
                Probe::Descriptor(UPS.to_vec())
            })
        };
        assert_eq!(choose_interface([(3, 0), (3, 1)], found).await, Ok(1));
    }
}
