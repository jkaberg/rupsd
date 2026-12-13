//! A non-HID driver implements the seam traits.
use core::future::Future;
use core::pin::{Pin, pin};
use core::task::{Context, Poll, Waker};
use core::time::Duration;
use futures_core::Stream;
use rupsd_types::*;
use std::collections::BTreeMap;

struct FakeDriver;
struct FakeConn {
    id: Identity,
    cat: FieldCatalogue,
}

fn path(s: &str) -> FieldPath {
    FieldPath(s.to_owned())
}

impl Driver for FakeDriver {
    type Conn = FakeConn;
    fn discover(&self) -> impl Stream<Item = DiscoverEvent> + Send {
        struct Once(Option<DiscoverEvent>);
        impl Stream for Once {
            type Item = DiscoverEvent;
            fn poll_next(
                mut self: Pin<&mut Self>,
                _: &mut Context<'_>,
            ) -> Poll<Option<DiscoverEvent>> {
                Poll::Ready(self.0.take())
            }
        }
        Once(Some(DiscoverEvent::Added {
            key: DeviceKey("fake:bench-1".into()),
            instance: "bench".into(),
        }))
    }
    fn open(&self, key: &DeviceKey) -> impl Future<Output = Result<FakeConn, DriverError>> + Send {
        let key = key.clone();
        async move {
            Ok(FakeConn {
                id: Identity {
                    physical_key: key,
                    matching_keys: BTreeMap::from([("fake.model".into(), "bench".to_owned())]),
                    auto_name: "bench-1".into(),
                },
                cat: FieldCatalogue {
                    fields: vec![path("1.3.6.1.2.1.33.1.2.4.0"), path("fake:battery.charge")],
                },
            })
        }
    }
}

impl Connection for FakeConn {
    fn identity(&self) -> &Identity {
        &self.id
    }
    fn catalogue(&self) -> &FieldCatalogue {
        &self.cat
    }
    async fn read_status(&mut self, _: Duration) -> Result<RawSnapshot, DriverError> {
        {
            let at = BootTime(Duration::from_secs(1));
            let f = |value| RawField {
                value,
                scaled: None,
                out_of_range: false,
                read_at: at,
            };
            Ok(RawSnapshot {
                fields: BTreeMap::from([
                    (path("1.3.6.1.2.1.33.1.2.4.0"), f(RawValue::Int(97))),
                    (path("fake:battery.charge"), f(RawValue::Float(97.0))),
                ]),
            })
        }
    }
    fn read_all(
        &mut self,
        _: Duration,
    ) -> impl Future<Output = Result<RawSnapshot, DriverError>> + Send {
        self.read_status(Duration::ZERO)
    }
    async fn write(&mut self, _: &FieldPath, _: RawValue) -> Result<(), DriverError> {
        Err(DriverError {
            class: ErrorClass::Config,
            detail: "read-only".into(),
        })
    }
    async fn recover(&mut self) -> Recovery {
        Recovery::Gone
    }
}

fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = pin!(f);
    let mut cx = Context::from_waker(Waker::noop());
    match f.as_mut().poll(&mut cx) {
        Poll::Ready(v) => v,
        Poll::Pending => panic!("fake future not ready"),
    }
}

#[test]
fn fake_driver_reads_snapshot() {
    let d = FakeDriver;
    let mut s = pin!(d.discover());
    let mut cx = Context::from_waker(Waker::noop());
    let Poll::Ready(Some(DiscoverEvent::Added { key, .. })) = s.as_mut().poll_next(&mut cx) else {
        panic!("expected Added");
    };
    assert_eq!(key.0, "fake:bench-1");
    let mut c = block_on(d.open(&key)).unwrap();
    assert_eq!(&*c.identity().auto_name, "bench-1");
    assert_eq!(c.catalogue().fields.len(), 2);
    let snap = block_on(c.read_all(Duration::from_secs(1))).unwrap();
    assert_eq!(
        snap.fields[&path("fake:battery.charge")].value,
        RawValue::Float(97.0)
    );
    let e = block_on(c.write(&path("x"), RawValue::Bool(true))).unwrap_err();
    assert_eq!(e.class, ErrorClass::Config);
    assert_eq!(block_on(c.recover()), Recovery::Gone);
}

#[test]
fn a_driver_without_a_diagnostic_dump_says_so() {
    let d = FakeDriver;
    let key = DeviceKey("fake:bench-1".into());
    let mut c = block_on(d.open(&key)).unwrap();
    let e = block_on(c.diagnostic_step(Duration::from_secs(1))).unwrap_err();
    assert_eq!(e.class, ErrorClass::Config);
    assert!(e.detail.contains("diagnostic dump"), "{}", e.detail);
}
