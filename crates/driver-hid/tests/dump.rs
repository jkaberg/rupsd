//! `rupsd dump` body over the simulated bus. Never a real device.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use core::time::Duration;

use rupsd_driver_hid::dump::{DumpError, DumpOptions, HostSummary, dump, known_ups};
use rupsd_driver_hid::fixture::HidFixture;
use rupsd_driver_hid::profiles::HidIdentity;
use rupsd_driver_hid::sim::{Script, SimBus, SimDevice};

const ROOT: &str = env!("CARGO_MANIFEST_DIR");

fn ppc() -> HidFixture {
    let t = std::fs::read_to_string(format!(
        "{ROOT}/../../fixtures/powerwalker/06da-ffff-vi-1200-shl/replay.dump"
    ))
    .unwrap();
    HidFixture::parse(&t).unwrap()
}

fn host() -> HostSummary {
    HostSummary {
        kernel: "6.8.0".into(),
        distro: "debian".into(),
        rupsd_version: "0.1.0".into(),
        node_id: "node-1".into(),
    }
}

fn opts(port: Option<&str>, redact: bool) -> DumpOptions {
    DumpOptions {
        port: port.map(str::to_owned),
        redact,
        host: host(),
        timeout: Duration::from_secs(1),
        pacing: Duration::ZERO,
        profiles: None,
    }
}

fn bus_with(devs: &[(&str, HidFixture)]) -> SimBus {
    let bus = SimBus::new();
    for (p, f) in devs {
        bus.add(p, SimDevice::new(f.clone(), Script::new()));
    }
    bus
}

#[tokio::test]
async fn ppc_round_trips_with_same_descriptor_hash() {
    let src = ppc();
    let bus = bus_with(&[("1-5", src.clone())]);
    let out = dump(&bus, &opts(None, true), known_ups).await.unwrap();
    let back = HidFixture::parse(&out.text).unwrap();
    let sha = |f: &HidFixture| {
        HidIdentity::from_fixture(f)
            .unwrap()
            .descriptor_sha256
            .unwrap()
    };
    assert_eq!(sha(&back), sha(&src));
    assert_eq!(back.feature, src.feature);
    assert_eq!(back.usb, src.usb);
    assert_eq!(back.port.as_deref(), Some("1-5"));
    assert!(out.text.contains("kernel 6.8.0"));
    assert!(out.text.contains("node-1"));
    assert!(out.text.contains("profile "));
}

#[tokio::test]
async fn garbage_serial_kept_matches_profile() {
    // PPC family marks serials garbage: kept.
    let bus = bus_with(&[("1-5", ppc())]);
    let out = dump(&bus, &opts(None, true), known_ups).await.unwrap();
    let back = HidFixture::parse(&out.text).unwrap();
    assert_eq!(back.strings.get("serial").unwrap(), "000000000   ");
}

#[tokio::test]
async fn serial_removed_for_non_garbage_profile() {
    let mut f = ppc();
    f.usb = Some((0x1234, 0x5678));
    f.strings.insert("serial".into(), "SECRET123".into());
    let bus = bus_with(&[("1-2", f)]);
    let out = dump(&bus, &opts(Some("1-2"), true), known_ups)
        .await
        .unwrap();
    assert!(!out.text.contains("SECRET123"));
    let out = dump(
        &bus_with(&[("1-2", {
            let mut f = ppc();
            f.usb = Some((0x1234, 0x5678));
            f.strings.insert("serial".into(), "SECRET123".into());
            f
        })]),
        &opts(Some("1-2"), false),
        known_ups,
    )
    .await
    .unwrap();
    assert!(out.text.contains("SECRET123"));
    assert!(out.warning.is_some());
}

#[tokio::test]
async fn several_devices_without_port_is_an_error() {
    let bus = bus_with(&[("1-5", ppc()), ("1-6", ppc())]);
    match dump(&bus, &opts(None, true), known_ups).await {
        Err(DumpError::Several(ports)) => assert_eq!(ports, vec!["1-5", "1-6"]),
        other => panic!("{other:?}"),
    }
    let out = dump(&bus, &opts(Some("1-6"), true), known_ups)
        .await
        .unwrap();
    assert!(out.text.contains("port 1-6"));
}

#[tokio::test]
async fn no_device_and_unknown_port() {
    let bus = SimBus::new();
    assert!(matches!(
        dump(&bus, &opts(None, true), known_ups).await,
        Err(DumpError::NoDevice)
    ));
    let bus = bus_with(&[("1-5", ppc())]);
    assert!(matches!(
        dump(&bus, &opts(Some("9-9"), true), known_ups).await,
        Err(DumpError::NoDevice)
    ));
}

mod flaky {
    use super::*;
    use rupsd_driver_hid::descriptor::ReportKind;
    use rupsd_driver_hid::discover::UsbBus;
    use rupsd_driver_hid::replay::{DeviceIdentity, TransportError};
    use rupsd_driver_hid::sim::{Listing, SimTransport};
    use rupsd_driver_hid::transport::HidTransport;
    use tokio::sync::mpsc;

    pub struct Flaky {
        pub inner: SimBus,
        pub list_fails: bool,
        pub reads_gone: bool,
        pub hang_open: bool,
    }

    pub struct T(SimTransport, bool);

    impl HidTransport for T {
        fn report_descriptor(&self) -> &[u8] {
            self.0.report_descriptor()
        }
        async fn get_report(
            &self,
            k: ReportKind,
            id: u8,
            len: usize,
        ) -> Result<Vec<u8>, TransportError> {
            if self.1 {
                return Err(TransportError::Gone);
            }
            self.0.get_report(k, id, len).await
        }
        async fn set_report(&self, k: ReportKind, id: u8, d: &[u8]) -> Result<(), TransportError> {
            self.0.set_report(k, id, d).await
        }
        async fn read_interrupt(&self, t: Duration) -> Result<Vec<u8>, TransportError> {
            self.0.read_interrupt(t).await
        }
        fn identity(&self) -> &DeviceIdentity {
            self.0.identity()
        }
    }

    impl UsbBus for Flaky {
        type Transport = T;
        async fn list(&self) -> Option<Vec<Listing>> {
            if self.list_fails {
                None
            } else {
                Some(self.inner.list())
            }
        }
        fn hotplug(&self) -> mpsc::Receiver<()> {
            mpsc::channel(1).1
        }
        async fn open(&self, port: &str, _: (u16, u16), _: Duration) -> Result<T, TransportError> {
            if self.hang_open {
                core::future::pending::<()>().await;
            }
            Ok(T(self.inner.open(port)?, self.reads_gone))
        }
        async fn reset(&self, _: &str, _: (u16, u16)) -> Result<(), TransportError> {
            panic!("a dump must never reset");
        }
    }
}

fn flaky(list_fails: bool, reads_gone: bool, hang_open: bool) -> flaky::Flaky {
    flaky::Flaky {
        inner: bus_with(&[("1-5", ppc())]),
        list_fails,
        reads_gone,
        hang_open,
    }
}

#[tokio::test]
async fn gone_mid_dump_fails() {
    use rupsd_driver_hid::replay::TransportError;
    let r = dump(&flaky(false, true, false), &opts(None, true), known_ups).await;
    assert!(
        matches!(r, Err(DumpError::Read(TransportError::Gone))),
        "{r:?}"
    );
}

#[tokio::test]
async fn failed_list_is_its_own_error() {
    let r = dump(&flaky(true, false, false), &opts(None, true), known_ups).await;
    let e = r.unwrap_err();
    assert!(matches!(e, DumpError::List), "{e:?}");
    assert!(e.to_string().contains("--port"));
}

#[tokio::test(start_paused = true)]
async fn claim_deadline_is_two_seconds() {
    let r = dump(&flaky(false, false, true), &opts(None, true), known_ups).await;
    assert!(matches!(r, Err(DumpError::ClaimTimeout)), "{r:?}");
}
