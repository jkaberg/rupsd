//! Simulated USB bus with fault scripts.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use core::time::Duration;

use rupsd_driver_hid::descriptor::ReportKind;
use rupsd_driver_hid::fixture::HidFixture;
use rupsd_driver_hid::replay::TransportError;
use rupsd_driver_hid::sim::{Fault, HotplugKind, Script, SimBus, SimDevice};
use rupsd_driver_hid::transport::{HidTransport, Paced, PacedConfig};
use tokio::sync::broadcast::error::TryRecvError;
use tokio::time::{Instant, sleep};

const S: fn(u64) -> Duration = Duration::from_secs;
const MS: fn(u64) -> Duration = Duration::from_millis;

fn fixture() -> HidFixture {
    let mut fx = HidFixture {
        usb: Some((0x06da, 0xffff)),
        ..HidFixture::default()
    };
    fx.feature.insert(1, vec![1, 2, 3]);
    fx
}

fn bus_with(port: &str, faults: Vec<Fault>) -> SimBus {
    let bus = SimBus::new();
    let mut script = Script::new();
    for f in faults {
        script = script.with(f);
    }
    bus.add(port, SimDevice::new(fixture(), script));
    bus
}

async fn read<T: HidTransport>(t: &T) -> Result<Vec<u8>, TransportError> {
    t.get_report(ReportKind::Feature, 1, 8).await
}

fn paced<T: HidTransport>(t: T, timeout_ms: u64, retries: u32) -> Paced<T> {
    Paced::new(
        t,
        PacedConfig {
            pacing: Duration::ZERO,
            timeout: MS(timeout_ms),
            retries,
        },
    )
}

#[tokio::test(start_paused = true)]
async fn initial_add_event_and_list() {
    let bus = SimBus::new();
    let mut rx = bus.subscribe();
    bus.add("1-2", SimDevice::new(fixture(), Script::new()));
    let ev = rx.recv().await.unwrap();
    assert_eq!(ev.kind, HotplugKind::Add);
    assert_eq!(ev.port, "1-2");
    assert_eq!(ev.usb, Some((0x06da, 0xffff)));
    assert_eq!(ev.devnum, 1);
    assert_eq!(bus.list().len(), 1);
    let t = bus.open("1-2").unwrap();
    assert_eq!(read(&t).await.unwrap(), vec![1, 2, 3]);
    assert_eq!(bus.reads("1-2"), 1);
    assert_eq!(bus.enumerations("1-2"), 1);
}

#[tokio::test(start_paused = true)]
async fn self_reset_kills_handle_and_reenumerates_with_new_devnum() {
    let bus = bus_with("1-2", vec![Fault::SelfReset { at: S(100) }]);
    let mut rx = bus.subscribe();
    let old = bus.open("1-2").unwrap();
    assert_eq!(read(&old).await.unwrap(), vec![1, 2, 3]);
    sleep(S(101)).await;
    assert_eq!(read(&old).await, Err(TransportError::Gone));
    assert_eq!(bus.open("1-2").err(), Some(TransportError::Gone));
    assert!(bus.list().is_empty());
    assert_eq!(rx.recv().await.unwrap().kind, HotplugKind::Remove);
    let add = rx.recv().await.unwrap();
    assert_eq!((add.kind, add.devnum), (HotplugKind::Add, 2));
    let new = bus.open("1-2").unwrap();
    assert_eq!(read(&new).await.unwrap(), vec![1, 2, 3]);
    assert_eq!(read(&old).await, Err(TransportError::Gone));
    assert_eq!(bus.enumerations("1-2"), 2);
}

#[tokio::test(start_paused = true)]
async fn drop_unless_read_drops_when_unread() {
    let bus = bus_with("1-2", vec![Fault::DropUnlessRead { after: MS(13_700) }]);
    let mut rx = bus.subscribe();
    let t = bus.open("1-2").unwrap();
    sleep(MS(13_600)).await;
    assert_eq!(bus.list().len(), 1);
    sleep(MS(200)).await;
    assert!(bus.list().is_empty());
    assert_eq!(read(&t).await, Err(TransportError::Gone));
    assert_eq!(rx.recv().await.unwrap().kind, HotplugKind::Remove);
    assert_eq!(rx.recv().await.unwrap().devnum, 2);
}

#[tokio::test(start_paused = true)]
async fn drop_unless_read_spares_a_device_read_at_1s() {
    let bus = bus_with("1-2", vec![Fault::DropUnlessRead { after: MS(13_700) }]);
    let t = bus.open("1-2").unwrap();
    sleep(S(1)).await;
    read(&t).await.unwrap();
    sleep(S(60)).await;
    assert_eq!(bus.enumerations("1-2"), 1);
    assert_eq!(read(&t).await.unwrap(), vec![1, 2, 3]);
}

#[tokio::test(start_paused = true)]
async fn wedge_times_out_resets_do_nothing_replug_restores() {
    let bus = bus_with("1-2", vec![Fault::Wedge { at: S(10) }]);
    let t = bus.open("1-2").unwrap();
    let p = paced(t, 500, 1);
    read(&p).await.unwrap();
    sleep(S(10)).await;
    let t0 = Instant::now();
    assert_eq!(read(&p).await, Err(TransportError::Timeout));
    assert_eq!(t0.elapsed(), MS(1000)); // two attempts of 500 ms
    assert_eq!(bus.list().len(), 1);
    p.inner().reset().await.unwrap();
    p.inner().reset().await.unwrap();
    assert_eq!(bus.resets("1-2"), 2);
    assert_eq!(bus.list().len(), 1);
    assert_eq!(bus.enumerations("1-2"), 1);
    assert_eq!(read(&p).await, Err(TransportError::Timeout));

    let mut rx = bus.subscribe();
    bus.replug("1-2");
    assert_eq!(rx.recv().await.unwrap().kind, HotplugKind::Remove);
    assert_eq!(rx.recv().await.unwrap().devnum, 2);
    let fresh = bus.open("1-2").unwrap();
    assert_eq!(read(&fresh).await.unwrap(), vec![1, 2, 3]);
    assert_eq!(read(p.inner()).await, Err(TransportError::Gone));
}

#[tokio::test(start_paused = true)]
async fn reset_on_healthy_device_reenumerates_briefly() {
    let bus = bus_with("1-2", vec![]);
    let mut rx = bus.subscribe();
    let t = bus.open("1-2").unwrap();
    t.reset().await.unwrap();
    assert_eq!(bus.resets("1-2"), 1);
    assert_eq!(read(&t).await, Err(TransportError::Gone));
    assert_eq!(rx.recv().await.unwrap().kind, HotplugKind::Remove);
    assert_eq!(rx.recv().await.unwrap().devnum, 2);
    // Off the bus: Gone, still counted.
    bus.remove("1-2");
    assert_eq!(t.reset().await, Err(TransportError::Gone));
    assert_eq!(bus.resets("1-2"), 1, "only live on-bus resets count");
    assert_eq!(bus.reset_attempts("1-2"), 2);
}

#[tokio::test(start_paused = true)]
async fn miss_hotplug_hides_the_add_event_but_not_the_listing() {
    let bus = bus_with("1-2", vec![Fault::MissHotplug { at: S(5) }]);
    let mut rx = bus.subscribe();
    sleep(S(5)).await;
    // The next add (after `at`) is not announced.
    bus.replug("1-2");
    assert_eq!(rx.recv().await.unwrap().kind, HotplugKind::Remove);
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(bus.list().len(), 1);
    assert_eq!(bus.list()[0].devnum, 2);
}

#[tokio::test(start_paused = true)]
async fn stall_and_timeouts_through_paced() {
    let bus = bus_with(
        "1-2",
        vec![
            Fault::Stall { at: S(5), count: 2 },
            Fault::Timeouts {
                at: S(20),
                count: 1,
            },
        ],
    );
    let p = paced(bus.open("1-2").unwrap(), 500, 1);
    read(&p).await.unwrap();
    sleep(S(5)).await;
    // Stall is retried once, then surfaces when the count is not spent.
    assert_eq!(read(&p).await, Err(TransportError::Stall));
    // The second stall was consumed by the retry; now healthy again.
    assert_eq!(read(&p).await.unwrap(), vec![1, 2, 3]);
    sleep(S(20)).await;
    // One timeout hangs the request; the retry absorbs it, and the time
    // cost is real.
    let t0 = Instant::now();
    assert_eq!(read(&p).await.unwrap(), vec![1, 2, 3]);
    assert!(t0.elapsed() >= MS(500));
    drop(p); // one handle per instance
    let p0 = paced(bus.open("1-2").unwrap(), 500, 0);
    assert_eq!(read(&p0).await.unwrap(), vec![1, 2, 3]);
}

#[tokio::test(start_paused = true)]
async fn slow_answers_delay_and_can_exceed_the_paced_timeout() {
    let bus = bus_with(
        "1-2",
        vec![Fault::SlowAnswers {
            from: S(5),
            delay: MS(800),
        }],
    );
    let p = paced(bus.open("1-2").unwrap(), 500, 0);
    let t0 = Instant::now();
    read(&p).await.unwrap();
    assert_eq!(t0.elapsed(), Duration::ZERO);
    sleep(S(5)).await;
    assert_eq!(read(&p).await, Err(TransportError::Timeout));
    drop(p);
    let slow = paced(bus.open("1-2").unwrap(), 2000, 0);
    let t1 = Instant::now();
    assert_eq!(read(&slow).await.unwrap(), vec![1, 2, 3]);
    assert_eq!(t1.elapsed(), MS(800));
}

#[tokio::test(start_paused = true)]
async fn two_devices_are_independent() {
    let bus = SimBus::new();
    bus.add(
        "1-1",
        SimDevice::new(fixture(), Script::new().with(Fault::Wedge { at: S(1) })),
    );
    bus.add("1-2", SimDevice::new(fixture(), Script::new()));
    let a = paced(bus.open("1-1").unwrap(), 500, 0);
    let b = paced(bus.open("1-2").unwrap(), 500, 0);
    sleep(S(2)).await;
    assert_eq!(read(&a).await, Err(TransportError::Timeout));
    assert_eq!(read(&b).await.unwrap(), vec![1, 2, 3]);
    assert_eq!(bus.reads("1-1"), 0);
    assert_eq!(bus.reads("1-2"), 1);
    assert_eq!(bus.list().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn remove_during_the_reenumeration_gap_stays_removed() {
    let bus = bus_with("1-2", vec![Fault::SelfReset { at: S(10) }]);
    let mut rx = bus.subscribe();
    sleep(S(11)).await;
    assert!(bus.list().is_empty());
    bus.remove("1-2");
    sleep(S(5)).await;
    assert!(bus.list().is_empty());
    assert_eq!(rx.recv().await.unwrap().kind, HotplugKind::Remove);
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(bus.enumerations("1-2"), 1);
    // A later replug brings it back.
    bus.replug("1-2");
    assert_eq!(bus.list().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn replacing_a_device_cancels_the_old_ones_pending_tasks() {
    let bus = bus_with("1-2", vec![Fault::DropUnlessRead { after: S(10) }]);
    sleep(S(5)).await;
    let mut rx = bus.subscribe();
    bus.add("1-2", SimDevice::new(fixture(), Script::new()));
    let ev = rx.recv().await.unwrap();
    assert_eq!((ev.kind, ev.devnum), (HotplugKind::Remove, 1));
    let ev = rx.recv().await.unwrap();
    assert_eq!((ev.kind, ev.devnum), (HotplugKind::Add, 2));
    // A's drop would be due at t=10 s; B must not be dropped.
    sleep(S(30)).await;
    assert_eq!(bus.list().len(), 1);
    assert_eq!(bus.list()[0].devnum, 2);
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
}

#[tokio::test(start_paused = true)]
async fn replacing_a_device_cancels_the_old_self_resets() {
    let bus = bus_with("1-2", vec![Fault::SelfReset { at: S(10) }]);
    bus.add("1-2", SimDevice::new(fixture(), Script::new()));
    sleep(S(30)).await;
    assert_eq!(bus.enumerations("1-2"), 1);
    assert_eq!(bus.list().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn every_self_reset_in_a_script_fires() {
    let bus = bus_with(
        "1-2",
        vec![
            Fault::SelfReset { at: S(10) },
            Fault::SelfReset { at: S(100) },
        ],
    );
    sleep(S(50)).await;
    assert_eq!(bus.enumerations("1-2"), 2);
    sleep(S(100)).await;
    assert_eq!(bus.enumerations("1-2"), 3);
    assert_eq!(bus.list().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_hanging_request_ends_gone_on_replug_or_remove() {
    let bus = bus_with("1-2", vec![Fault::Wedge { at: S(1) }]);
    sleep(S(2)).await;
    let t = bus.open("1-2").unwrap();
    let h = tokio::spawn(async move { read(&t).await });
    sleep(S(5)).await;
    assert!(!h.is_finished());
    bus.replug("1-2");
    assert_eq!(h.await.unwrap(), Err(TransportError::Gone));

    let bus = bus_with("1-3", vec![Fault::Wedge { at: S(1) }]);
    sleep(S(2)).await;
    let t = bus.open("1-3").unwrap();
    let h = tokio::spawn(async move { read(&t).await });
    sleep(S(5)).await;
    bus.remove("1-3");
    assert_eq!(h.await.unwrap(), Err(TransportError::Gone));
}

#[tokio::test(start_paused = true)]
async fn reset_through_the_trait_and_paced_forwards_without_retry() {
    let bus = bus_with("1-2", vec![]);
    let p = paced(bus.open("1-2").unwrap(), 500, 3);
    HidTransport::reset(&p).await.unwrap();
    assert_eq!(bus.resets("1-2"), 1);
    assert_eq!(HidTransport::reset(&p).await, Err(TransportError::Gone));
    assert_eq!(bus.resets("1-2"), 1);
    assert_eq!(bus.reset_attempts("1-2"), 2);
}

#[tokio::test(start_paused = true)]
async fn miss_hotplug_through_a_self_reset_reenumeration() {
    let bus = bus_with(
        "1-2",
        vec![
            Fault::SelfReset { at: S(10) },
            Fault::MissHotplug { at: S(5) },
        ],
    );
    let mut rx = bus.subscribe();
    sleep(S(12)).await;
    assert_eq!(rx.recv().await.unwrap().kind, HotplugKind::Remove);
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(bus.list().len(), 1);
    assert_eq!(bus.list()[0].devnum, 2);
    assert_eq!(bus.enumerations("1-2"), 2);
}

#[tokio::test(start_paused = true)]
async fn a_second_open_is_busy_until_the_handle_drops() {
    let bus = bus_with("1-2", vec![]);
    let first = bus.open("1-2").unwrap();
    assert_eq!(bus.open("1-2").err(), Some(TransportError::Busy));
    drop(first);
    let again = bus.open("1-2").unwrap();
    assert_eq!(read(&again).await.unwrap(), vec![1, 2, 3]);
}

#[tokio::test(start_paused = true)]
async fn a_new_instance_can_be_opened_while_the_old_handle_lives() {
    let bus = bus_with("1-2", vec![]);
    let stale = bus.open("1-2").unwrap();
    bus.replug("1-2");
    let fresh = bus.open("1-2").unwrap();
    assert_eq!(read(&stale).await, Err(TransportError::Gone));
    drop(stale); // must not free the fresh handle's claim
    assert_eq!(bus.open("1-2").err(), Some(TransportError::Busy));
    assert!(read(&fresh).await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn bus_reset_hits_the_current_instance_without_a_handle() {
    let bus = bus_with("1-2", vec![]);
    bus.reset("1-2").unwrap();
    assert_eq!(bus.resets("1-2"), 1);
    sleep(S(1)).await;
    bus.remove("1-2");
    assert_eq!(bus.reset("1-2"), Err(TransportError::Gone));
    assert_eq!((bus.resets("1-2"), bus.reset_attempts("1-2")), (1, 2));
}

#[tokio::test]
async fn a_write_is_kept_and_read_back_per_report() {
    let bus = bus_with("1-1", vec![]);
    let t = bus.open("1-1").unwrap();
    t.set_report(ReportKind::Feature, 1, &[1, 9, 9])
        .await
        .unwrap();
    assert_eq!(read(&t).await.unwrap(), vec![1, 9, 9]);
    // Only that report changed; a short ask gets a short answer.
    assert_eq!(
        t.get_report(ReportKind::Feature, 1, 2).await.unwrap(),
        vec![1, 9]
    );
    // The write belongs to the device, not the handle: it survives a reopen.
    drop(t);
    let t = bus.open("1-1").unwrap();
    assert_eq!(read(&t).await.unwrap(), vec![1, 9, 9]);
}
