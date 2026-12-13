//! Thin rumqttc wrapper. Never connects in unit tests; the broker
//! integration test is `tests/broker.rs`. TLS config is built in `tls`.
use crate::publisher::{Publish, Qos};
use rumqttc::{AsyncClient, EventLoop, LastWill, MqttOptions, TlsConfiguration, Transport};
use std::time::Duration;

/// Broker connection settings (`outputs.mqtt.*`).
#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub host: String,
    pub port: u16,
    pub client_id: String,
    pub credentials: Option<(String, String)>,
    pub keep_alive: Duration,
    /// Verified TLS to the broker when set (see [`crate::tls`]).
    pub tls: Option<std::sync::Arc<rustls::ClientConfig>>,
}

fn qos(q: Qos) -> rumqttc::QoS {
    match q {
        Qos::AtMostOnce => rumqttc::QoS::AtMostOnce,
        Qos::AtLeastOnce => rumqttc::QoS::AtLeastOnce,
    }
}

/// Largest packet sent or accepted. rumqttc defaults to 10 KiB, which a
/// real UPS's discovery config (about 13 KB for the PPC unit) exceeds; the
/// client then refuses to send it and reconnects forever. Mosquitto's own
/// limit is 256 MB, so this only bounds what the client buffers.
pub const MAX_PACKET_SIZE: usize = 256 * 1024;

/// Options with the last will set; nothing is opened here.
pub fn options(cfg: &ClientConfig, will: &Publish) -> MqttOptions {
    let mut o = MqttOptions::new(&cfg.client_id, &cfg.host, cfg.port);
    o.set_keep_alive(cfg.keep_alive);
    o.set_max_packet_size(MAX_PACKET_SIZE, MAX_PACKET_SIZE);
    if let Some(tls) = &cfg.tls {
        o.set_transport(Transport::Tls(TlsConfiguration::Rustls(tls.clone())));
    }
    if let Some((u, p)) = &cfg.credentials {
        o.set_credentials(u, p);
    }
    o.set_last_will(LastWill::new(
        &will.topic,
        will.payload.clone(),
        qos(will.qos),
        will.retained,
    ));
    o
}

/// Create the client and its event loop (still not connected until polled).
pub fn new(cfg: &ClientConfig, will: &Publish) -> (Client, EventLoop) {
    let (c, l) = AsyncClient::new(options(cfg, will), 64);
    (Client(c), l)
}

/// The queue to the event loop. Every call is non-blocking: a full queue is
/// an error the caller handles, never something to await.
#[derive(Debug)]
pub struct Client(AsyncClient);

impl Client {
    pub fn try_publish(&self, m: &Publish) -> Result<(), rumqttc::ClientError> {
        self.0
            .try_publish(&m.topic, qos(m.qos), m.retained, m.payload.clone())
    }

    pub fn try_subscribe(&self, filter: &str) -> Result<(), rumqttc::ClientError> {
        self.0.try_subscribe(filter, rumqttc::QoS::AtLeastOnce)
    }

    pub fn try_unsubscribe(&self, filter: &str) -> Result<(), rumqttc::ClientError> {
        self.0.try_unsubscribe(filter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_carry_the_retained_offline_last_will() {
        let cfg = ClientConfig {
            host: "127.0.0.1".into(),
            port: 1883,
            client_id: "rupsd-rack1".into(),
            credentials: None,
            keep_alive: Duration::from_secs(30),
            tls: None,
        };
        let will = Publish {
            topic: "rupsd/rack1/availability".into(),
            payload: "offline".into(),
            retained: true,
            qos: Qos::AtLeastOnce,
        };
        let o = options(&cfg, &will);
        let w = o.last_will().unwrap();
        assert_eq!(w.topic, "rupsd/rack1/availability");
        assert_eq!(&w.message[..], b"offline");
        assert!(w.retain);
        assert_eq!(w.qos, rumqttc::QoS::AtLeastOnce);
        assert_eq!(o.client_id(), "rupsd-rack1");
        assert!(matches!(o.transport(), rumqttc::Transport::Tcp));
        assert_eq!(o.max_packet_size(), MAX_PACKET_SIZE);
    }

    #[test]
    fn discovery_configs_fit_well_inside_the_packet_limit() {
        // The goldens are real devices' discovery configs. Keep a 4x margin
        // so profiles with more variables still fit.
        for g in [
            include_str!("../tests/golden/ppc.json"),
            include_str!("../tests/golden/apc.json"),
        ] {
            let v: serde_json::Value = serde_json::from_str(g).unwrap();
            let compact = serde_json::to_vec(&v).unwrap();
            assert!(
                compact.len() > 10 * 1024,
                "golden smaller than the old limit"
            );
            assert!(
                compact.len() * 4 < MAX_PACKET_SIZE,
                "{} bytes",
                compact.len()
            );
        }
    }

    #[test]
    fn a_tls_config_selects_the_tls_transport() {
        let pem = include_bytes!("../tests/fixtures/test-ca.pem");
        let roots = crate::tls::roots_from_pem(pem, "t").unwrap();
        #[allow(deprecated)]
        let tls = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        let cfg = ClientConfig {
            host: "127.0.0.1".into(),
            port: 8883,
            client_id: "c".into(),
            credentials: None,
            keep_alive: Duration::from_secs(30),
            tls: Some(std::sync::Arc::new(tls)),
        };
        let will = Publish {
            topic: "t".into(),
            payload: "offline".into(),
            retained: true,
            qos: Qos::AtLeastOnce,
        };
        let o = options(&cfg, &will);
        assert!(matches!(o.transport(), rumqttc::Transport::Tls(_)));
    }
}
