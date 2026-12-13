//! `HidTransport` over `nusb`.
//!
//! `NusbTransport::open` touches real hardware: it detaches the kernel
//! driver and claims the interface. Nothing in this crate's tests may call
//! it; the tests below cover only the pure helpers.

use core::time::Duration;

use nusb::descriptors::TransferType;
use nusb::transfer::{
    Buffer, ControlIn, ControlOut, ControlType, Direction, In, Interrupt, Recipient, TransferError,
};
use nusb::{Device, DeviceInfo, Endpoint, ErrorKind, Interface};
use tokio::sync::Mutex;

use crate::descriptor::ReportKind;
use crate::discover::Probe;
use crate::replay::{DeviceIdentity, TransportError};
use crate::transport::HidTransport;

const HID_GET_REPORT: u8 = 0x01;
const HID_SET_REPORT: u8 = 0x09;
const GET_DESCRIPTOR: u8 = 0x06;
const DESC_HID: u8 = 0x21;
const DESC_REPORT: u8 = 0x22;
/// Fallback `wLength` for the report descriptor.
const MAX_DESC_LEN: u16 = 4096;

// Linux errno values; only meaningful on Linux.
#[cfg(target_os = "linux")]
const EPERM: u32 = 1;
#[cfg(target_os = "linux")]
const EACCES: u32 = 13;
#[cfg(target_os = "linux")]
const EBUSY: u32 = 16;
#[cfg(target_os = "linux")]
const ENODEV: u32 = 19;
#[cfg(target_os = "linux")]
const ESHUTDOWN: u32 = 108;
#[cfg(target_os = "linux")]
const ETIMEDOUT: u32 = 110;

/// A control request's setup packet minus `wLength`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Setup {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
}

const fn kind_code(kind: ReportKind) -> u8 {
    match kind {
        ReportKind::Input => 1,
        ReportKind::Output => 2,
        ReportKind::Feature => 3,
    }
}

/// HID class GET_REPORT (bmRequestType 0xA1).
pub fn get_report_setup(kind: ReportKind, id: u8, interface: u8) -> Setup {
    Setup {
        request_type: 0xA1,
        request: HID_GET_REPORT,
        value: u16::from_be_bytes([kind_code(kind), id]),
        index: u16::from(interface),
    }
}

/// HID class SET_REPORT (bmRequestType 0x21).
pub fn set_report_setup(kind: ReportKind, id: u8, interface: u8) -> Setup {
    Setup {
        request_type: 0x21,
        request: HID_SET_REPORT,
        value: u16::from_be_bytes([kind_code(kind), id]),
        index: u16::from(interface),
    }
}

/// Standard GET_DESCRIPTOR of the HID report descriptor, to the interface.
pub fn report_descriptor_setup(interface: u8) -> Setup {
    Setup {
        request_type: 0x81,
        request: GET_DESCRIPTOR,
        value: u16::from_be_bytes([DESC_REPORT, 0]),
        index: u16::from(interface),
    }
}

/// Length of the report descriptor from the HID class descriptor bytes
/// (`bLength, 0x21, bcdHID, country, n, (type, lenLo, lenHi) * n`). A zero
/// length counts as unknown.
pub fn hid_report_len(hid: &[u8]) -> Option<u16> {
    hid.get(6..)?
        .chunks_exact(3)
        .find_map(|c| match c {
            [DESC_REPORT, lo, hi] => Some(u16::from_le_bytes([*lo, *hi])),
            _ => None,
        })
        .filter(|&n| n > 0)
}

/// `bus-port.port...`, as the kernel names a device in sysfs.
pub fn port_path(bus: u8, chain: &[u8]) -> String {
    let ports: Vec<String> = chain.iter().map(u8::to_string).collect();
    format!("{bus}-{}", ports.join("."))
}

/// Name of interface `ifnum`'s sysfs directory under the device's:
/// `<port>:<config>.<interface>`.
pub fn sysfs_interface_dir(port: &str, config: u8, ifnum: u8) -> String {
    format!("{port}:{config}.{ifnum}")
}

/// Prefix of the kernel HID device node under a USB interface directory:
/// `<HID bus 0003 (USB)>:<VID>:<PID>.`, upper-case hex.
pub fn sysfs_hid_prefix(vid: u16, pid: u16) -> String {
    format!("0003:{vid:04X}:{pid:04X}.")
}

/// What the name of a driver bound to an interface says, when sysfs
/// has no descriptor for it: `usbfs` is another user space claim.
pub fn bound_driver_probe(driver: &str) -> Probe {
    if driver == "usbfs" {
        Probe::Held
    } else {
        Probe::Unknown
    }
}

/// How long an interface with no kernel driver gets to bind one before
/// the claim probe, once per open.
#[cfg(target_os = "linux")]
const SETTLE: Duration = Duration::from_millis(500);

/// Interface `ifnum`'s sysfs directory, built from the device's sysfs
/// directory, port path, active configuration and interface number.
/// `None` when /sys is missing, unreadable or laid out differently.
#[cfg(target_os = "linux")]
fn sysfs_interface(info: &DeviceInfo, ifnum: u8) -> Option<std::path::PathBuf> {
    let dev = info.sysfs_path();
    let config: u8 = std::fs::read_to_string(dev.join("bConfigurationValue"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let port = port_path(info.busnum(), info.port_chain());
    let intf = dev.join(sysfs_interface_dir(&port, config, ifnum));
    intf.is_dir().then_some(intf)
}

/// The report descriptor the kernel HID driver read at bind time. Read
/// only; the one directory listed is the interface's own, to find its
/// HID node.
#[cfg(target_os = "linux")]
fn sysfs_descriptor(intf: &std::path::Path, vid: u16, pid: u16) -> Option<Vec<u8>> {
    let prefix = sysfs_hid_prefix(vid, pid);
    let node = std::fs::read_dir(intf)
        .ok()?
        .filter_map(Result::ok)
        .find(|e| e.file_name().to_string_lossy().starts_with(&prefix))?;
    let bytes = std::fs::read(node.path().join("report_descriptor")).ok()?;
    (!bytes.is_empty()).then_some(bytes)
}

/// Name of the driver bound to the interface, `None` when none is.
#[cfg(target_os = "linux")]
fn sysfs_driver(intf: &std::path::Path) -> Option<String> {
    let target = std::fs::read_link(intf.join("driver")).ok()?;
    Some(target.file_name()?.to_string_lossy().into_owned())
}

/// Read interface `ifnum`'s report descriptor without detaching any
/// kernel driver, to choose the interface to claim. Linux only; needs
/// sysfs, else `Unknown`. The kernel's copy in sysfs first; a bound
/// `usbfs` is `Held`, another driver without a copy `Unknown`. With no
/// driver bound, after one `SETTLE` wait per open (`settled`) so a
/// kernel driver binding after enumeration is not blocked, claim the
/// interface without detaching, GET_DESCRIPTOR, release. Touches real
/// hardware; never run by tests.
#[cfg(target_os = "linux")]
pub async fn probe_descriptor(
    info: &DeviceInfo,
    ifnum: u8,
    timeout: Duration,
    settled: &core::sync::atomic::AtomicBool,
) -> Probe {
    use core::sync::atomic::Ordering;
    let Some(intf) = sysfs_interface(info, ifnum) else {
        tracing::debug!("interface {ifnum}: no sysfs directory, not probed");
        return Probe::Unknown;
    };
    for attempt in 0..2 {
        if let Some(d) = sysfs_descriptor(&intf, info.vendor_id(), info.product_id()) {
            return Probe::Descriptor(d);
        }
        match sysfs_driver(&intf) {
            Some(driver) => {
                tracing::debug!("interface {ifnum}: driver {driver}, no sysfs descriptor");
                return bound_driver_probe(&driver);
            }
            None if attempt == 0 && !settled.swap(true, Ordering::Relaxed) => {
                tokio::time::sleep(SETTLE).await;
            }
            None => break,
        }
    }
    claim_probe(info, ifnum, timeout).await
}

/// No sysfs to read or to tell a bound interface by: never probed.
#[cfg(not(target_os = "linux"))]
pub async fn probe_descriptor(
    _info: &DeviceInfo,
    _ifnum: u8,
    _timeout: Duration,
    _settled: &core::sync::atomic::AtomicBool,
) -> Probe {
    Probe::Unknown
}

/// Claim without detaching (a bound interface refuses it), read the
/// report descriptor, release before returning.
#[cfg(target_os = "linux")]
async fn claim_probe(info: &DeviceInfo, ifnum: u8, timeout: Duration) -> Probe {
    let Ok(device) = info.open().await else {
        return Probe::Unknown;
    };
    let claimed = match device.claim_interface(ifnum).await {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!("interface {ifnum}: probe claim refused: {e}");
            return Probe::Unknown;
        }
    };
    let hid_len = claimed.descriptor().and_then(|d| {
        d.descriptors()
            .find(|x| x.descriptor_type() == DESC_HID)
            .and_then(|x| hid_report_len(x.as_bytes()))
    });
    let setup = report_descriptor_setup(ifnum);
    let read = claimed
        .control_in(
            ControlIn {
                control_type: ControlType::Standard,
                recipient: Recipient::Interface,
                request: setup.request,
                value: setup.value,
                index: setup.index,
                length: hid_len.unwrap_or(MAX_DESC_LEN).min(MAX_DESC_LEN),
            },
            timeout,
        )
        .await;
    // Release before returning, so the chosen interface is free to claim.
    drop(claimed);
    match read {
        Ok(d) if !d.is_empty() => Probe::Descriptor(d),
        Ok(_) => Probe::Unknown,
        Err(e) => {
            tracing::debug!("interface {ifnum}: probe read failed: {e}");
            Probe::Unknown
        }
    }
}

#[cfg(not(target_os = "linux"))]
const fn map_errno(_errno: u32) -> Option<TransportError> {
    None
}

#[cfg(target_os = "linux")]
fn map_errno(errno: u32) -> Option<TransportError> {
    match errno {
        ETIMEDOUT => Some(TransportError::Timeout),
        ENODEV | ESHUTDOWN => Some(TransportError::Gone),
        EBUSY => Some(TransportError::Busy),
        EACCES | EPERM => Some(TransportError::Access),
        _ => None,
    }
}

/// Map a non-transfer `nusb` error (open, claim, reset). The OS errno wins
/// over the coarse kind. Unclassified errors become `Stall` (retriable).
pub fn map_error(kind: ErrorKind, errno: Option<u32>) -> TransportError {
    if let Some(e) = errno.and_then(map_errno) {
        return e;
    }
    match kind {
        ErrorKind::Disconnected => TransportError::Gone,
        ErrorKind::Busy => TransportError::Busy,
        ErrorKind::PermissionDenied => TransportError::Access,
        ErrorKind::NotFound | ErrorKind::Unsupported => TransportError::Unsupported,
        _ => TransportError::Stall,
    }
}

/// Map a transfer error. `Cancelled` is how `nusb` reports a timeout;
/// `Fault` (protocol error) and unknown codes become `Stall` (retriable).
pub fn map_transfer_error(e: TransferError) -> TransportError {
    match e {
        TransferError::Cancelled => TransportError::Timeout,
        TransferError::Stall | TransferError::Fault => TransportError::Stall,
        TransferError::Disconnected => TransportError::Gone,
        TransferError::InvalidArgument => TransportError::Unsupported,
        TransferError::Unknown(code) => map_errno(code).unwrap_or(TransportError::Stall),
    }
}

pub(crate) fn nusb_err(e: &nusb::Error) -> TransportError {
    map_error(e.kind(), e.os_error())
}

/// An open, claimed HID interface.
#[derive(Debug)]
pub struct NusbTransport {
    device: Device,
    interface: Interface,
    ifnum: u8,
    timeout: Duration,
    descriptor: Vec<u8>,
    identity: DeviceIdentity,
    interrupt: Option<Mutex<Endpoint<Interrupt, In>>>,
}

impl NusbTransport {
    /// Open the device, detach the kernel driver, claim `interface`, read
    /// the report descriptor once. Touches real hardware.
    pub async fn open(
        info: &DeviceInfo,
        interface: u8,
        timeout: Duration,
    ) -> Result<Self, TransportError> {
        let device = info.open().await.map_err(|e| nusb_err(&e))?;
        let claimed = device
            .detach_and_claim_interface(interface)
            .await
            .map_err(|e| nusb_err(&e))?;

        let (hid_len, in_ep) = claimed.descriptor().map_or((None, None), |d| {
            let hid = d
                .descriptors()
                .find(|x| x.descriptor_type() == DESC_HID)
                .and_then(|x| hid_report_len(x.as_bytes()));
            let ep = d
                .endpoints()
                .find(|e| {
                    e.direction() == Direction::In && e.transfer_type() == TransferType::Interrupt
                })
                .map(|e| e.address());
            (hid, ep)
        });
        let interrupt = match in_ep {
            Some(a) => Some(Mutex::new(
                claimed
                    .endpoint::<Interrupt, In>(a)
                    .map_err(|e| nusb_err(&e))?,
            )),
            None => None,
        };

        let setup = report_descriptor_setup(interface);
        let descriptor = claimed
            .control_in(
                ControlIn {
                    control_type: ControlType::Standard,
                    recipient: Recipient::Interface,
                    request: setup.request,
                    value: setup.value,
                    index: setup.index,
                    length: hid_len.unwrap_or(MAX_DESC_LEN).min(MAX_DESC_LEN),
                },
                timeout,
            )
            .await
            .map_err(map_transfer_error)?;
        if descriptor.is_empty() {
            return Err(TransportError::ShortRead);
        }

        let mut identity = DeviceIdentity {
            usb: Some((info.vendor_id(), info.product_id())),
            bcd_device: Some(info.device_version()),
            port: Some(port_path(info.busnum(), info.port_chain())),
            devnum: Some(u32::from(info.device_address())),
            ..DeviceIdentity::default()
        };
        for (key, val) in [
            ("manufacturer", info.manufacturer_string()),
            ("product", info.product_string()),
            ("serial", info.serial_number()),
        ] {
            if let Some(v) = val {
                identity.strings.insert(key.into(), v.into());
            }
        }

        Ok(Self {
            device,
            interface: claimed,
            ifnum: interface,
            timeout,
            descriptor,
            identity,
            interrupt,
        })
    }
}

impl HidTransport for NusbTransport {
    fn report_descriptor(&self) -> &[u8] {
        &self.descriptor
    }

    async fn get_report(
        &self,
        kind: ReportKind,
        id: u8,
        len: usize,
    ) -> Result<Vec<u8>, TransportError> {
        let s = get_report_setup(kind, id, self.ifnum);
        self.interface
            .control_in(
                ControlIn {
                    control_type: ControlType::Class,
                    recipient: Recipient::Interface,
                    request: s.request,
                    value: s.value,
                    index: s.index,
                    length: u16::try_from(len).unwrap_or(u16::MAX),
                },
                self.timeout,
            )
            .await
            .map_err(map_transfer_error)
    }

    async fn set_report(
        &self,
        kind: ReportKind,
        id: u8,
        data: &[u8],
    ) -> Result<(), TransportError> {
        let s = set_report_setup(kind, id, self.ifnum);
        self.interface
            .control_out(
                ControlOut {
                    control_type: ControlType::Class,
                    recipient: Recipient::Interface,
                    request: s.request,
                    value: s.value,
                    index: s.index,
                    data,
                },
                self.timeout,
            )
            .await
            .map_err(map_transfer_error)
    }

    /// Cancel safe: a timeout cancels the transfer and drains it, so no
    /// transfer stays pending. A completion that lands while draining is
    /// returned rather than lost; a transfer left pending by a dropped
    /// future is drained before the next submit.
    async fn read_interrupt(&self, timeout: Duration) -> Result<Vec<u8>, TransportError> {
        let Some(ep) = &self.interrupt else {
            return Err(TransportError::Unsupported);
        };
        let mut ep = ep.lock().await;
        let size = ep.max_packet_size();
        if ep.pending() == 0 {
            ep.submit(Buffer::new(size));
        }
        match tokio::time::timeout(timeout, ep.next_complete()).await {
            Ok(c) => c
                .into_result()
                .map(Buffer::into_vec)
                .map_err(map_transfer_error),
            Err(_) => {
                ep.cancel_all();
                let mut done = None;
                while ep.pending() > 0 {
                    let c = ep.next_complete().await;
                    if c.status.is_ok() && done.is_none() {
                        done = Some(c);
                    }
                }
                match done {
                    Some(c) => c
                        .into_result()
                        .map(Buffer::into_vec)
                        .map_err(map_transfer_error),
                    None => Err(TransportError::Timeout),
                }
            }
        }
    }

    fn identity(&self) -> &DeviceIdentity {
        &self.identity
    }

    async fn reset(&self) -> Result<(), TransportError> {
        self.device.reset().await.map_err(|e| nusb_err(&e))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn get_report_packets() {
        let s = get_report_setup(ReportKind::Input, 0x07, 2);
        assert_eq!(
            (s.request_type, s.request, s.value, s.index),
            (0xA1, 0x01, 0x0107, 2)
        );
        let s = get_report_setup(ReportKind::Feature, 0x0c, 0);
        assert_eq!((s.value, s.index), (0x030c, 0));
        assert_eq!(get_report_setup(ReportKind::Output, 0, 0).value, 0x0200);
    }

    #[test]
    fn set_report_packets() {
        let s = set_report_setup(ReportKind::Feature, 0x21, 1);
        assert_eq!(
            (s.request_type, s.request, s.value, s.index),
            (0x21, 0x09, 0x0321, 1)
        );
        assert_eq!(set_report_setup(ReportKind::Output, 5, 0).value, 0x0205);
    }

    #[test]
    fn descriptor_packet_and_length() {
        let s = report_descriptor_setup(3);
        assert_eq!(
            (s.request_type, s.request, s.value, s.index),
            (0x81, 0x06, 0x2200, 3)
        );
        // bLength 9, HID, bcd 1.11, country 0, 1 descriptor: report, 0x0456.
        let hid = [9, 0x21, 0x11, 0x01, 0, 1, 0x22, 0x56, 0x04];
        assert_eq!(hid_report_len(&hid), Some(0x0456));
        assert_eq!(hid_report_len(&hid[..8]), None);
        assert_eq!(hid_report_len(&[]), None);
    }

    #[test]
    fn sysfs_names() {
        assert_eq!(sysfs_interface_dir("1-5", 1, 1), "1-5:1.1");
        assert_eq!(sysfs_interface_dir("3-1.4", 2, 0), "3-1.4:2.0");
        assert_eq!(sysfs_hid_prefix(0x10af, 0x0002), "0003:10AF:0002.");
        assert_eq!(bound_driver_probe("usbfs"), Probe::Held);
        assert_eq!(bound_driver_probe("usbhid"), Probe::Unknown);
    }

    #[test]
    fn port_path_format() {
        assert_eq!(port_path(1, &[2]), "1-2");
        assert_eq!(port_path(3, &[1, 4, 2]), "3-1.4.2");
    }

    #[test]
    fn zero_report_length_is_unknown() {
        let hid = [9, 0x21, 0x11, 0x01, 0, 1, 0x22, 0, 0];
        assert_eq!(hid_report_len(&hid), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn error_classes_stay_distinct() {
        use TransportError as T;
        assert_eq!(map_transfer_error(TransferError::Stall), T::Stall);
        assert_eq!(map_transfer_error(TransferError::Cancelled), T::Timeout);
        assert_eq!(map_transfer_error(TransferError::Disconnected), T::Gone);
        assert_eq!(
            map_transfer_error(TransferError::Unknown(ETIMEDOUT)),
            T::Timeout
        );
        assert_eq!(map_transfer_error(TransferError::Unknown(ENODEV)), T::Gone);
        assert_eq!(map_transfer_error(TransferError::Unknown(EBUSY)), T::Busy);
        assert_eq!(
            map_transfer_error(TransferError::Unknown(EACCES)),
            T::Access
        );
        assert_eq!(map_transfer_error(TransferError::Unknown(EPERM)), T::Access);
        assert_eq!(map_transfer_error(TransferError::Unknown(5)), T::Stall);
        assert_eq!(map_error(ErrorKind::Busy, None), T::Busy);
        assert_eq!(map_error(ErrorKind::Disconnected, None), T::Gone);
        assert_eq!(map_error(ErrorKind::PermissionDenied, None), T::Access);
        assert_eq!(map_error(ErrorKind::Other, Some(ENODEV)), T::Gone);
        assert_eq!(map_error(ErrorKind::Other, Some(EBUSY)), T::Busy);
        assert_eq!(map_error(ErrorKind::Other, Some(EACCES)), T::Access);
        assert_eq!(map_error(ErrorKind::Other, Some(ETIMEDOUT)), T::Timeout);
    }
}
