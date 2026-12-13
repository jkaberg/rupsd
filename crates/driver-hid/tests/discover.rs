//! Discovery over SimBus only (never the real USB bus).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use core::future::poll_fn;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use core::time::Duration;
use std::sync::Arc;

use futures_core::Stream;
use rupsd_driver_hid::discover::{Probe, UsbBus, auto_name, discover};
use rupsd_driver_hid::fixture::HidFixture;
use rupsd_driver_hid::replay::TransportError;
use rupsd_driver_hid::sim::{
    Fault, Listing, Script, SimBus, SimDevice, SimInterface, SimTransport,
};
use rupsd_driver_hid::transport::HidTransport;
use rupsd_types::device::{DeviceKey, DiscoverEvent};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, timeout};

const S: fn(u64) -> Duration = Duration::from_secs;

fn dev(vid: u16, pid: u16, faults: Vec<Fault>) -> SimDevice {
    let fx = HidFixture {
        usb: Some((vid, pid)),
        ..HidFixture::default()
    };
    let mut script = Script::new();
    for f in faults {
        script = script.with(f);
    }
    SimDevice::new(fx, script)
}

fn ups(faults: Vec<Fault>) -> SimDevice {
    dev(0x06da, 0xffff, faults)
}

async fn next<St: Stream + Unpin>(s: &mut St) -> Option<St::Item> {
    poll_fn(|cx| Pin::new(&mut *s).poll_next(cx)).await
}

async fn next_within<St: Stream + Unpin>(s: &mut St, d: Duration) -> Option<St::Item> {
    timeout(d, next(s)).await.ok().flatten()
}

fn key(s: &str) -> DeviceKey {
    DeviceKey(s.into())
}

fn added(k: &str, i: &str) -> DiscoverEvent {
    DiscoverEvent::Added {
        key: key(k),
        instance: i.into(),
    }
}

fn removed(k: &str, i: &str) -> DiscoverEvent {
    DiscoverEvent::Removed {
        key: key(k),
        instance: i.into(),
    }
}

fn all(_: u16, _: u16) -> bool {
    true
}

#[test]
fn auto_name_slug() {
    assert_eq!(auto_name("1-5"), "ups_1_5");
    assert_eq!(auto_name("3-1.4.2"), "ups_3_1_4_2");
}

#[tokio::test(start_paused = true)]
async fn add_and_remove_arrive_via_hotplug_not_rescan() {
    let bus = SimBus::new();
    let mut s = Box::pin(discover(bus.clone(), S(1), all));
    // The first tick has passed; the next is at 2 s.
    sleep(Duration::from_millis(1500)).await;
    bus.add("1-5", ups(vec![]));
    let t0 = Instant::now();
    assert_eq!(next(&mut s).await, Some(added("hid:06da:ffff@1-5", "1")));
    assert!(t0.elapsed() < Duration::from_millis(10));
    bus.remove("1-5");
    let t1 = Instant::now();
    assert_eq!(next(&mut s).await, Some(removed("hid:06da:ffff@1-5", "1")));
    assert!(t1.elapsed() < Duration::from_millis(10));
    // Rescans add nothing further.
    assert_eq!(next_within(&mut s, S(5)).await, None);
}

#[tokio::test(start_paused = true)]
async fn self_reset_is_removed_then_added_with_new_instance() {
    let bus = SimBus::new();
    let mut s = Box::pin(discover(bus.clone(), S(1), all));
    bus.add("1-5", ups(vec![Fault::SelfReset { at: S(3) }]));
    assert_eq!(next(&mut s).await, Some(added("hid:06da:ffff@1-5", "1")));
    assert_eq!(next(&mut s).await, Some(removed("hid:06da:ffff@1-5", "1")));
    assert_eq!(next(&mut s).await, Some(added("hid:06da:ffff@1-5", "2")));
}

#[tokio::test(start_paused = true)]
async fn rescan_catches_a_missed_hotplug() {
    let bus = SimBus::new();
    let mut s = Box::pin(discover(bus.clone(), S(1), all));
    sleep(Duration::from_millis(1500)).await;
    bus.add("1-5", ups(vec![Fault::MissHotplug { at: S(0) }]));
    let t0 = Instant::now();
    assert_eq!(next(&mut s).await, Some(added("hid:06da:ffff@1-5", "1")));
    assert!(t0.elapsed() > Duration::ZERO);
    assert!(t0.elapsed() <= S(1));
}

/// A bus whose `list` can fail, and counts calls.
#[derive(Clone)]
struct Flaky {
    inner: SimBus,
    fail: Arc<AtomicBool>,
    calls: Arc<AtomicUsize>,
}

impl UsbBus for Flaky {
    type Transport = SimTransport;

    async fn open(
        &self,
        port: &str,
        _u: (u16, u16),
        _t: Duration,
    ) -> Result<SimTransport, TransportError> {
        self.inner.open(port)
    }

    async fn reset(&self, port: &str, _u: (u16, u16)) -> Result<(), TransportError> {
        self.inner.reset(port)
    }

    async fn list(&self) -> Option<Vec<Listing>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail.swap(false, Ordering::SeqCst) {
            None
        } else {
            Some(self.inner.list())
        }
    }

    fn hotplug(&self) -> mpsc::Receiver<()> {
        self.inner.hotplug()
    }
}

fn flaky() -> (Flaky, SimBus) {
    let sim = SimBus::new();
    (
        Flaky {
            inner: sim.clone(),
            fail: Arc::new(AtomicBool::new(false)),
            calls: Arc::new(AtomicUsize::new(0)),
        },
        sim,
    )
}

#[tokio::test(start_paused = true)]
async fn a_failed_list_keeps_the_table() {
    let (bus, sim) = flaky();
    let mut s = Box::pin(discover(bus.clone(), S(1), all));
    sim.add("1-5", ups(vec![]));
    assert_eq!(next(&mut s).await, Some(added("hid:06da:ffff@1-5", "1")));
    bus.fail.store(true, Ordering::SeqCst);
    // The failing rescan emits nothing; the next one sees the same
    // device, so no Removed and no second Added.
    assert_eq!(next_within(&mut s, S(5)).await, None);
    assert!(!bus.fail.load(Ordering::SeqCst));
    sim.remove("1-5");
    assert_eq!(next(&mut s).await, Some(removed("hid:06da:ffff@1-5", "1")));
}

#[tokio::test(start_paused = true)]
async fn dropping_the_stream_stops_the_task() {
    let (bus, _sim) = flaky();
    let s = discover(bus.clone(), S(1), all);
    sleep(S(3)).await;
    assert!(bus.calls.load(Ordering::SeqCst) >= 3);
    drop(s);
    sleep(S(1)).await;
    let n = bus.calls.load(Ordering::SeqCst);
    sleep(S(10)).await;
    assert_eq!(bus.calls.load(Ordering::SeqCst), n);
}

#[tokio::test(start_paused = true)]
async fn two_devices_are_independent() {
    let bus = SimBus::new();
    let mut s = Box::pin(discover(bus.clone(), S(1), all));
    bus.add("1-5", ups(vec![]));
    bus.add("1-6", dev(0x051d, 0x0002, vec![]));
    let mut got = vec![next(&mut s).await.unwrap(), next(&mut s).await.unwrap()];
    got.sort_by_key(|e| format!("{e:?}"));
    assert_eq!(
        got,
        vec![
            added("hid:051d:0002@1-6", "2"),
            added("hid:06da:ffff@1-5", "1")
        ]
    );
    bus.remove("1-5");
    assert_eq!(next(&mut s).await, Some(removed("hid:06da:ffff@1-5", "1")));
    assert_eq!(next_within(&mut s, S(3)).await, None);
}

#[tokio::test(start_paused = true)]
async fn filter_drops_other_vid_pid() {
    let bus = SimBus::new();
    let mut s = Box::pin(discover(bus.clone(), S(1), |v, p| {
        (v, p) == (0x06da, 0xffff)
    }));
    bus.add("1-6", dev(0x1234, 0x5678, vec![]));
    bus.add("1-5", ups(vec![]));
    assert_eq!(next(&mut s).await, Some(added("hid:06da:ffff@1-5", "2")));
    assert_eq!(next_within(&mut s, S(3)).await, None);
    sleep(S(1)).await;
}

// ---- interface choice ----------------------------------------

fn fixture(rel: &str) -> HidFixture {
    let path = format!(
        "{}/../../fixtures/{rel}/replay.dump",
        env!("CARGO_MANIFEST_DIR")
    );
    HidFixture::parse(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// A vendor-page application collection with one feature byte.
const VENDOR: &[u8] = &[
    0x06, 0x00, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x09, 0x02, 0x15, 0x00, 0x26, 0xFF, 0x00, 0x75, 0x08,
    0x95, 0x01, 0xB1, 0x02, 0xC0,
];

fn hid_if(number: u8, probe: Option<&[u8]>) -> SimInterface {
    SimInterface {
        number,
        class: 3,
        probe: probe.map_or(Probe::Unknown, |d| Probe::Descriptor(d.to_vec())),
    }
}

fn psi5_vendor_first() -> SimDevice {
    let fx = fixture("liebert/10af-0002-psi5");
    let pdc = fx.descriptor.clone();
    SimDevice::new(fx, Script::new())
        .with_interfaces(vec![hid_if(0, Some(VENDOR)), hid_if(1, Some(&pdc))], 1)
}

const T: Duration = Duration::from_secs(1);

#[tokio::test(start_paused = true)]
async fn single_hid_interface_opens_as_before_without_a_probe() {
    let fx = fixture("powerwalker/06da-ffff-vi-1200-shl");
    let desc = fx.descriptor.clone();
    let bus = SimBus::new();
    bus.add("1-5", SimDevice::new(fx, Script::new()));
    let t = UsbBus::open(&bus, "1-5", (0x06da, 0xffff), T)
        .await
        .unwrap();
    assert_eq!(t.report_descriptor(), desc.as_slice());
    assert_eq!(bus.opened_interface("1-5"), Some(0));
    assert_eq!(bus.probes("1-5"), 0);
}

#[tokio::test(start_paused = true)]
async fn vendor_interface_first_opens_the_power_device_one() {
    let fx = fixture("liebert/10af-0002-psi5");
    let pdc = fx.descriptor.clone();
    let dev = SimDevice::new(fx, Script::new())
        .with_interfaces(vec![hid_if(0, Some(VENDOR)), hid_if(1, Some(&pdc))], 1);
    let bus = SimBus::new();
    bus.add("1-5", dev);
    let t = UsbBus::open(&bus, "1-5", (0x10af, 0x0002), T)
        .await
        .unwrap();
    assert_eq!(t.report_descriptor(), pdc.as_slice());
    assert_eq!(bus.opened_interface("1-5"), Some(1));
}

#[tokio::test(start_paused = true)]
async fn no_power_device_anywhere_opens_the_first() {
    let fx = fixture("liebert/10af-0002-psi5");
    let dev = SimDevice::new(fx, Script::new())
        .with_interfaces(vec![hid_if(0, Some(VENDOR)), hid_if(1, Some(VENDOR))], 0);
    let bus = SimBus::new();
    bus.add("1-5", dev);
    UsbBus::open(&bus, "1-5", (0x10af, 0x0002), T)
        .await
        .unwrap();
    assert_eq!(bus.opened_interface("1-5"), Some(0));
    assert_eq!(bus.probes("1-5"), 2);
}

#[tokio::test(start_paused = true)]
async fn failed_probes_open_the_first() {
    let fx = fixture("liebert/10af-0002-psi5");
    let dev = SimDevice::new(fx, Script::new())
        .with_interfaces(vec![hid_if(0, None), hid_if(1, None)], 0);
    let bus = SimBus::new();
    bus.add("1-5", dev);
    UsbBus::open(&bus, "1-5", (0x10af, 0x0002), T)
        .await
        .unwrap();
    assert_eq!(bus.opened_interface("1-5"), Some(0));
}

#[tokio::test(start_paused = true)]
async fn non_hid_interfaces_are_never_probed_or_claimed() {
    let fx = fixture("powerwalker/06da-ffff-vi-1200-shl");
    let desc = fx.descriptor.clone();
    let other = SimInterface {
        number: 0,
        class: 8,
        probe: Probe::Descriptor(desc.clone()),
    };
    let dev =
        SimDevice::new(fx, Script::new()).with_interfaces(vec![other, hid_if(1, Some(&desc))], 1);
    let bus = SimBus::new();
    bus.add("1-5", dev);
    UsbBus::open(&bus, "1-5", (0x06da, 0xffff), T)
        .await
        .unwrap();
    assert_eq!(bus.opened_interface("1-5"), Some(1));
    assert_eq!(bus.probes("1-5"), 0);
}

#[tokio::test(start_paused = true)]
async fn a_held_power_device_interface_is_busy_and_the_vendor_one_untouched() {
    let bus = SimBus::new();
    bus.add("1-5", psi5_vendor_first());
    let held = UsbBus::open(&bus, "1-5", (0x10af, 0x0002), T)
        .await
        .unwrap();
    assert_eq!(bus.opened_interface("1-5"), Some(1));
    // Interface 1 now probes as held by usbfs; interface 0 is vendor.
    let again = UsbBus::open(&bus, "1-5", (0x10af, 0x0002), T).await;
    assert!(matches!(again, Err(TransportError::Busy)));
    assert_eq!(bus.opened_interface("1-5"), Some(1));
    drop(held);
}

#[tokio::test(start_paused = true)]
async fn a_second_open_picks_the_same_interface() {
    let bus = SimBus::new();
    bus.add("1-5", psi5_vendor_first());
    drop(
        UsbBus::open(&bus, "1-5", (0x10af, 0x0002), T)
            .await
            .unwrap(),
    );
    assert_eq!(bus.opened_interface("1-5"), Some(1));
    UsbBus::open(&bus, "1-5", (0x10af, 0x0002), T)
        .await
        .unwrap();
    assert_eq!(bus.opened_interface("1-5"), Some(1));
}
