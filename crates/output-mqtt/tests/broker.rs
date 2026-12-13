//! Broker integration. Every test is `#[ignore]` and skipped unless
//! `RUPSD_TEST_BROKER=host:port` points at a throwaway broker; the tests use
//! a unique node name each so they can share one broker in parallel:
//!
//! `RUPSD_TEST_BROKER=127.0.0.1:1883 cargo test -p rupsd-output-mqtt --test broker -- --ignored`
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use rumqttc::{AsyncClient, Event as Ev, MqttOptions, Packet, QoS};
use rupsd_output_mqtt::adapter::*;
use rupsd_output_mqtt::client::{ClientConfig, new as new_client};
use rupsd_output_mqtt::discovery::DiscoveryConfig;
use rupsd_output_mqtt::publisher::{Plan, PlanConfig};
use rupsd_output_mqtt::topics::Topics;
use rupsd_types::*;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;

type Seen = Arc<Mutex<Vec<(String, String, bool)>>>;

fn broker() -> Option<(String, u16)> {
    let v = std::env::var("RUPSD_TEST_BROKER").ok()?;
    let (h, p) = v.rsplit_once(':')?;
    Some((h.to_owned(), p.parse().ok()?))
}

fn node(tag: &str) -> String {
    static N: AtomicU32 = AtomicU32::new(0);
    format!(
        "it-{tag}-{}-{}",
        std::process::id() % 100_000,
        N.fetch_add(1, Ordering::Relaxed)
    )
}

/// Polls `f` against a deadline, not a count of sleeps: the broker is a
/// real process and a busy machine can take seconds.
async fn until(what: &str, mut f: impl FnMut() -> bool) {
    let end = std::time::Instant::now() + Duration::from_secs(30);
    while !f() {
        assert!(
            std::time::Instant::now() < end,
            "timed out waiting for: {what}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A client subscribed to this node's topics and its discovery configs. The
/// subscription is confirmed before it returns: discovery is not retained.
async fn subscriber(host: &str, port: u16, node: &str) -> (AsyncClient, Seen) {
    let mut o = MqttOptions::new(format!("sub-{node}"), host, port);
    o.set_keep_alive(Duration::from_secs(5));
    let (c, mut l) = AsyncClient::new(o, 64);
    c.subscribe(format!("rupsd/{node}/#"), QoS::AtLeastOnce)
        .await
        .unwrap();
    c.subscribe("homeassistant/device/+/config", QoS::AtLeastOnce)
        .await
        .unwrap();
    let seen: Seen = Arc::default();
    let mut acks = 0;
    while acks < 2 {
        if let Ev::Incoming(Packet::SubAck(_)) = l.poll().await.unwrap() {
            acks += 1;
        }
    }
    let s = seen.clone();
    let node = node.to_owned();
    tokio::spawn(async move {
        while let Ok(ev) = l.poll().await {
            if let Ev::Incoming(Packet::Publish(p)) = ev
                && (p.topic.starts_with(&format!("rupsd/{node}/")) || p.topic.contains(&node))
            {
                s.lock().unwrap().push((
                    p.topic,
                    String::from_utf8_lossy(&p.payload).into_owned(),
                    p.retain,
                ));
            }
        }
    });
    (c, seen)
}

fn has(seen: &Seen, topic: &str, f: impl Fn(&str) -> bool) -> bool {
    seen.lock()
        .unwrap()
        .iter()
        .any(|(t, p, _)| t == topic && f(p))
}

fn count(seen: &Seen, pred: impl Fn(&str) -> bool) -> usize {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|(t, ..)| pred(t))
        .count()
}

fn view() -> DeviceView {
    let mut values: BTreeMap<Arc<str>, Value> = BTreeMap::new();
    values.insert(
        "battery.charge".into(),
        Value {
            v: Scalar::Int(90),
            unit: Some(Unit::Percent),
            provenance: Provenance::Measured,
            source: "x".into(),
            inputs: BTreeMap::new(),
            ts: BootTime(Duration::from_millis(1)),
        },
    );
    DeviceView {
        name: "server".into(),
        key: DeviceKey("hid:1".into()),
        lifecycle: LifecycleState::Online,
        snapshot: Some(Arc::new(CanonicalSnapshot {
            values,
            status: Status {
                power: Power::OnLine,
                flags: StatusFlags::default(),
                unknown: StatusFlags::default(),
            },
            read_at: BootTime(Duration::from_millis(1)),
        })),
        last_ok: Some(BootTime(Duration::from_millis(1))),
        profile: None,
    }
}

fn policy() -> PolicyState {
    PolicyState {
        sources: vec![],
        min_supplies: 1,
        countdown: None,
        commit: None,
        actions: vec![],
        health: BTreeMap::new(),
        hooks: Vec::new(),
        armed: false,
    }
}

struct Adapter {
    task: tokio::task::JoinHandle<()>,
    health: watch::Receiver<Health>,
    cancel: CancellationToken,
    _keep: Box<dyn std::any::Any>,
}

fn start(host: &str, port: u16, node: &str) -> Adapter {
    let topics = Topics::new(node).unwrap();
    let mut plan = Plan::new(PlanConfig {
        topics: topics.clone(),
        debounce: Duration::from_millis(100),
        heartbeat: Duration::from_secs(30),
        cleanup_window: Duration::from_millis(600),
    });
    plan.enable_discovery(DiscoveryConfig {
        topics,
        entity_prefix: None,
        heartbeat: Duration::from_secs(30),
    });
    let (link, outbox) = rumqtt_transport(
        &ClientConfig {
            host: host.to_owned(),
            port,
            client_id: format!("rupsd-{node}"),
            credentials: None,
            keep_alive: Duration::from_secs(5),
            tls: None,
        },
        &plan,
    );
    let (views, views_rx) = watch::channel(vec![view()]);
    let (pol, policy_rx) = watch::channel(policy());
    let (names, names_rx) = watch::channel(BTreeSet::from(["server".to_owned()]));
    let (events, events_rx) = broadcast::channel(64);
    let (health_tx, health) = watch::channel(Health {
        state: HealthState::Down,
        detail: String::new(),
    });
    let cancel = CancellationToken::new();
    let adapter = MqttAdapter::new(
        plan,
        AdapterConfig {
            backoff_min: Duration::from_millis(200),
            backoff_max: Duration::from_secs(1),
            birth_delay: Some(Duration::from_millis(200)),
            ..AdapterConfig::default()
        },
    );
    let task = tokio::spawn(adapter.run(
        link,
        outbox,
        TokioClock::system(),
        AdapterInputs {
            views: views_rx,
            policy: policy_rx,
            events: events_rx,
            known_names: names_rx,
        },
        health_tx,
        cancel.clone(),
    ));
    Adapter {
        task,
        health,
        cancel,
        _keep: Box::new((views, pol, names, events)),
    }
}

#[tokio::test]
#[ignore = "needs RUPSD_TEST_BROKER=host:port"]
async fn publishes_state_policy_availability_and_discovery() {
    let Some((h, p)) = broker() else { return };
    let node = node("pub");
    let (_c, seen) = subscriber(&h, p, &node).await;
    let a = start(&h, p, &node);
    until("availability online", || {
        has(&seen, &format!("rupsd/{node}/availability"), |x| {
            x == "online"
        })
    })
    .await;
    until("state and policy", || {
        has(&seen, &format!("rupsd/{node}/server/state"), |x| {
            x.contains("battery")
        }) && has(&seen, &format!("rupsd/{node}/policy"), |_| true)
    })
    .await;
    until("discovery", || {
        has(
            &seen,
            &format!("homeassistant/device/rupsd_{node}_server/config"),
            |x| !x.is_empty(),
        )
    })
    .await;
    assert_eq!(a.health.borrow().state, HealthState::Ok);
    a.cancel.cancel();
    a.task.await.unwrap();
}

#[tokio::test]
#[ignore = "needs RUPSD_TEST_BROKER=host:port"]
async fn aborted_adapter_goes_offline_via_the_last_will() {
    let Some((h, p)) = broker() else { return };
    let node = node("will");
    let (_c, seen) = subscriber(&h, p, &node).await;
    let a = start(&h, p, &node);
    let avail = format!("rupsd/{node}/availability");
    until("online", || has(&seen, &avail, |x| x == "online")).await;
    a.task.abort();
    until("offline via will", || {
        has(&seen, &avail, |x| x == "offline")
    })
    .await;
}

#[tokio::test]
#[ignore = "needs RUPSD_TEST_BROKER=host:port"]
async fn ha_birth_republishes_discovery() {
    let Some((h, p)) = broker() else { return };
    let node = node("birth");
    let (c, seen) = subscriber(&h, p, &node).await;
    let a = start(&h, p, &node);
    let is_disc = |t: &str| t.starts_with("homeassistant/device/") && t.contains(&node);
    until("first discovery", || count(&seen, is_disc) >= 2).await;
    let before = count(&seen, is_disc);
    c.publish("homeassistant/status", QoS::AtLeastOnce, false, "online")
        .await
        .unwrap();
    // Birth delay is 200 ms; allow a generous margin.
    until("discovery again", || count(&seen, is_disc) >= before + 2).await;
    a.cancel.cancel();
    a.task.await.unwrap();
}

#[tokio::test]
#[ignore = "needs RUPSD_TEST_BROKER=host:port"]
async fn stale_retained_device_topics_are_cleared() {
    let Some((h, p)) = broker() else { return };
    let node = node("stale");
    let (c, seen) = subscriber(&h, p, &node).await;
    let stale = format!("rupsd/{node}/oldups/state");
    c.publish(&stale, QoS::AtLeastOnce, true, r#"{"v":1}"#)
        .await
        .unwrap();
    until("seed seen", || has(&seen, &stale, |x| !x.is_empty())).await;
    let a = start(&h, p, &node);
    until("stale cleared", || has(&seen, &stale, str::is_empty)).await;
    // The current device is untouched.
    assert!(!has(
        &seen,
        &format!("rupsd/{node}/server/state"),
        str::is_empty
    ));
    a.cancel.cancel();
    a.task.await.unwrap();
    c.publish(&stale, QoS::AtLeastOnce, true, "").await.unwrap();
}

#[tokio::test]
#[ignore = "needs RUPSD_TEST_BROKER=host:port"]
async fn unreachable_broker_keeps_running_and_reports_down() {
    if broker().is_none() {
        return;
    }
    // A local port nothing listens on.
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let a = start("127.0.0.1", port, &node("down"));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!a.task.is_finished(), "run() must keep going");
    assert_eq!(a.health.borrow().state, HealthState::Down);
    assert!(!a.health.borrow().detail.is_empty());
    a.cancel.cancel();
    a.task.await.unwrap();
}

#[test]
fn client_module_is_linked() {
    // Keeps the shared imports honest when every broker test is ignored.
    let _ = new_client;
}
