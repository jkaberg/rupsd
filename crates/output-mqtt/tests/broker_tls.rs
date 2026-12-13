//! Broker TLS integration. All tests are `#[ignore]` and skipped
//! unless a TLS broker is named; this file never starts one.
//!
//! `RUPSD_TEST_BROKER_TLS=host:port` is the broker's TLS listener and
//! `RUPSD_TEST_BROKER_CA=path` the PEM of the CA that signed its certificate
//! (the certificate must match `host`).
//!
//! `RUPSD_TEST_BROKER_TLS_WRONG_NAME=host:port` (host-name test only) is the
//! same broker reached by a name its certificate does not carry, e.g.
//! `127.0.0.1:8883` when the certificate names `localhost`; the right CA is
//! still `RUPSD_TEST_BROKER_CA`.
//!
//! `RUPSD_TEST_BROKER_TLS=localhost:8883 RUPSD_TEST_BROKER_CA=ca.pem \
//!  cargo test -p rupsd-output-mqtt --test broker_tls -- --ignored`
#![allow(clippy::unwrap_used, clippy::expect_used)]

use rumqttc::{AsyncClient, Event, Packet, QoS};
use rupsd_output_mqtt::client::{ClientConfig, options};
use rupsd_output_mqtt::publisher::{Publish, Qos};
use rupsd_output_mqtt::tls::client_config;
use std::time::Duration;

const WRONG_CA: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/test-ca.pem");

fn target() -> Option<(String, u16, String)> {
    let v = std::env::var("RUPSD_TEST_BROKER_TLS").ok()?;
    let ca = std::env::var("RUPSD_TEST_BROKER_CA").ok()?;
    let (h, p) = v.rsplit_once(':')?;
    Some((h.to_owned(), p.parse().ok()?, ca))
}

fn opts(host: &str, port: u16, ca: &str, id: &str) -> rumqttc::MqttOptions {
    let will = Publish {
        topic: format!("rupsd-it/{id}/availability"),
        payload: "offline".into(),
        retained: false,
        qos: Qos::AtMostOnce,
    };
    options(
        &ClientConfig {
            host: host.to_owned(),
            port,
            client_id: format!("rupsd-it-{id}-{}", std::process::id()),
            credentials: None,
            keep_alive: Duration::from_secs(5),
            tls: Some(client_config(Some(ca)).unwrap()),
        },
        &will,
    )
}

#[tokio::test]
#[ignore = "needs RUPSD_TEST_BROKER_TLS and RUPSD_TEST_BROKER_CA"]
async fn connects_and_publishes_over_tls() {
    let Some((host, port, ca)) = target() else {
        panic!("set RUPSD_TEST_BROKER_TLS=host:port and RUPSD_TEST_BROKER_CA=path");
    };
    let topic = format!("rupsd-it/tls-{}/echo", std::process::id());
    let (client, mut el) = AsyncClient::new(opts(&host, port, &ca, "ok"), 16);
    client.subscribe(&topic, QoS::AtLeastOnce).await.unwrap();
    client
        .publish(&topic, QoS::AtLeastOnce, false, "hello")
        .await
        .unwrap();
    let got = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Event::Incoming(Packet::Publish(p)) = el.poll().await.unwrap() {
                return p;
            }
        }
    })
    .await
    .expect("echo within 10 s");
    assert_eq!(got.topic, topic);
    assert_eq!(&got.payload[..], b"hello");
}

#[tokio::test]
#[ignore = "needs RUPSD_TEST_BROKER_TLS and RUPSD_TEST_BROKER_CA"]
async fn a_wrong_ca_fails_verification() {
    let Some((host, port, _)) = target() else {
        panic!("set RUPSD_TEST_BROKER_TLS=host:port and RUPSD_TEST_BROKER_CA=path");
    };
    let (_client, mut el) = AsyncClient::new(opts(&host, port, WRONG_CA, "bad"), 16);
    let r = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Event::Incoming(Packet::ConnAck(_)) = el.poll().await? {
                return Ok(());
            }
        }
    })
    .await
    .expect("an answer within 10 s");
    let e: rumqttc::ConnectionError = r.expect_err("the handshake must be refused");
    assert!(matches!(e, rumqttc::ConnectionError::Tls(_)), "{e:?}");
}

#[tokio::test]
#[ignore = "needs RUPSD_TEST_BROKER_TLS_WRONG_NAME and RUPSD_TEST_BROKER_CA"]
async fn a_name_the_certificate_does_not_carry_fails_verification() {
    let (Some(v), Ok(ca)) = (
        std::env::var("RUPSD_TEST_BROKER_TLS_WRONG_NAME").ok(),
        std::env::var("RUPSD_TEST_BROKER_CA"),
    ) else {
        panic!("set RUPSD_TEST_BROKER_TLS_WRONG_NAME=host:port and RUPSD_TEST_BROKER_CA=path");
    };
    let (host, port) = v.rsplit_once(':').expect("host:port");
    let (_client, mut el) =
        AsyncClient::new(opts(host, port.parse().expect("port"), &ca, "name"), 16);
    let r = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Event::Incoming(Packet::ConnAck(_)) = el.poll().await? {
                return Ok(());
            }
        }
    })
    .await
    .expect("an answer within 10 s");
    let e: rumqttc::ConnectionError = r.expect_err("the host name must be checked");
    assert!(matches!(e, rumqttc::ConnectionError::Tls(_)), "{e:?}");
}
