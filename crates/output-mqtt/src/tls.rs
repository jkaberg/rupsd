//! Broker TLS: rustls with the ring provider, built explicitly (no
//! process-global default). Trust is `outputs.mqtt.ca_file` when set, else
//! the system bundle. There is no switch to skip verification.
use rustls::{ClientConfig, RootCertStore};
use std::path::PathBuf;
use std::sync::Arc;

const KEY: &str = "outputs.mqtt.ca_file";
const DISTRO_BUNDLES: [&str; 2] = [
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
];

/// Where the system bundle may live, first match wins: `SSL_CERT_FILE`
/// (the image sets it), then the usual distro paths.
pub fn system_bundle_candidates(ssl_cert_file: Option<&str>) -> Vec<PathBuf> {
    ssl_cert_file
        .filter(|p| !p.is_empty())
        .into_iter()
        .chain(DISTRO_BUNDLES)
        .map(PathBuf::from)
        .collect()
}

/// Roots from PEM bytes; `what` names the source in errors.
pub fn roots_from_pem(pem: &[u8], what: &str) -> Result<RootCertStore, String> {
    let mut roots = RootCertStore::empty();
    let mut reader = pem;
    for cert in rustls_pemfile::certs(&mut reader) {
        let cert = cert.map_err(|e| format!("{what}: bad PEM: {e}"))?;
        roots
            .add(cert)
            .map_err(|e| format!("{what}: bad certificate: {e}"))?;
    }
    if roots.is_empty() {
        return Err(format!("{what}: no certificates found"));
    }
    Ok(roots)
}

/// Roots from the first usable bundle in `candidates`.
fn roots_from_candidates(candidates: &[PathBuf]) -> Result<RootCertStore, String> {
    for path in candidates {
        let Ok(pem) = std::fs::read(path) else {
            continue;
        };
        let what = format!("system CA bundle {}", path.display());
        let (roots, skipped) = lenient_roots_from_pem(&pem, &what)?;
        if skipped > 0 {
            tracing::warn!("{what}: skipped {skipped} certificate(s) rustls rejects");
        }
        return Ok(roots);
    }
    let list: Vec<_> = candidates.iter().map(|p| p.display().to_string()).collect();
    Err(format!(
        "no system CA bundle found (tried {}); set {KEY}",
        list.join(", ")
    ))
}

/// Lenient variant for the system bundle: certificates rustls rejects are
/// skipped and counted.
pub fn lenient_roots_from_pem(pem: &[u8], what: &str) -> Result<(RootCertStore, usize), String> {
    let mut reader = pem;
    let certs = rustls_pemfile::certs(&mut reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("{what}: bad PEM: {e}"))?;
    let mut roots = RootCertStore::empty();
    let (_, skipped) = roots.add_parsable_certificates(certs);
    if roots.is_empty() {
        return Err(format!("{what}: no usable certificates found"));
    }
    Ok((roots, skipped))
}

fn roots(ca_file: Option<&str>) -> Result<RootCertStore, String> {
    if let Some(path) = ca_file {
        let what = format!("{KEY} {path}");
        let pem = std::fs::read(path).map_err(|e| format!("{what}: {e}"))?;
        return roots_from_pem(&pem, &what);
    }
    system_roots()
}

fn system_roots() -> Result<RootCertStore, String> {
    let env = std::env::var("SSL_CERT_FILE")
        .ok()
        .filter(|p| !p.is_empty());
    if let Some(p) = &env
        && !std::path::Path::new(p).is_file()
    {
        tracing::warn!("SSL_CERT_FILE {p} is not a readable file; trying the distro bundles");
    }
    roots_from_candidates(&system_bundle_candidates(env.as_deref()))
}

/// The client config for the broker link.
pub fn client_config(ca_file: Option<&str>) -> Result<Arc<ClientConfig>, String> {
    config_of(roots(ca_file)?)
}

/// A client config that trusts the system roots, and the certificates of
/// `extra` (a PEM file) as well when given. Without a system bundle, `extra`
/// alone is trusted. `key` names the setting in errors.
pub fn client_config_adding(extra: Option<&str>, key: &str) -> Result<Arc<ClientConfig>, String> {
    let Some(path) = extra else {
        return config_of(system_roots()?);
    };
    let what = format!("{key} {path}");
    let pem = std::fs::read(path).map_err(|e| format!("{what}: {e}"))?;
    let added = roots_from_pem(&pem, &what)?;
    let mut roots = system_roots().unwrap_or_else(|why| {
        tracing::warn!("{why}; trusting only {what}");
        RootCertStore::empty()
    });
    roots.extend(added.roots);
    config_of(roots)
}

fn config_of(roots: RootCertStore) -> Result<Arc<ClientConfig>, String> {
    // Deprecated only for lacking post-quantum groups; the broker link
    // does not need them and this keeps the provider explicit.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS setup: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const CA: &[u8] = include_bytes!("../tests/fixtures/test-ca.pem");

    fn tmp(tag: &str, bytes: &[u8]) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rupsd-tls-{tag}-{}", std::process::id()));
        std::fs::write(&d, bytes).unwrap();
        d
    }

    #[test]
    fn a_pem_file_becomes_a_root_store() {
        let roots = roots_from_pem(CA, "x").unwrap();
        assert_eq!(roots.len(), 1);
    }

    #[test]
    fn an_empty_or_certless_pem_is_an_error_naming_the_source() {
        let e = roots_from_pem(b"", "outputs.mqtt.ca_file").unwrap_err();
        assert!(e.contains("outputs.mqtt.ca_file"), "{e}");
        let e = roots_from_pem(b"not a pem\n", "outputs.mqtt.ca_file").unwrap_err();
        assert!(e.contains("outputs.mqtt.ca_file"), "{e}");
    }

    #[test]
    fn a_ca_file_builds_a_client_config() {
        let p = tmp("ok", CA);
        let r = client_config(p.to_str());
        std::fs::remove_file(&p).unwrap();
        r.unwrap();
    }

    #[test]
    fn an_unreadable_ca_file_names_the_key() {
        let e = client_config(Some("/nonexistent/rupsd-ca.pem")).unwrap_err();
        assert!(e.contains("outputs.mqtt.ca_file"), "{e}");
        assert!(e.contains("/nonexistent/rupsd-ca.pem"), "{e}");
    }

    #[test]
    fn an_empty_ca_file_names_the_key() {
        let p = tmp("empty", b"");
        let r = client_config(p.to_str());
        std::fs::remove_file(&p).unwrap();
        assert!(r.unwrap_err().contains("outputs.mqtt.ca_file"));
    }

    // Valid PEM framing around bytes that are not a certificate.
    const BAD: &str = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";

    #[test]
    fn strict_loading_rejects_a_bad_certificate() {
        let pem = [CA, BAD.as_bytes()].concat();
        let e = roots_from_pem(&pem, "outputs.mqtt.ca_file").unwrap_err();
        assert!(e.contains("outputs.mqtt.ca_file"), "{e}");
    }

    #[test]
    fn lenient_loading_skips_and_counts_bad_certificates() {
        let pem = [CA, BAD.as_bytes()].concat();
        let (roots, skipped) = lenient_roots_from_pem(&pem, "bundle").unwrap();
        assert_eq!((roots.len(), skipped), (1, 1));
        assert!(lenient_roots_from_pem(BAD.as_bytes(), "bundle").is_err());
    }

    #[test]
    fn an_unusable_first_candidate_falls_back_to_the_next() {
        let good = tmp("cand", CA);
        let dir = std::env::temp_dir();
        let r = roots_from_candidates(&[dir, PathBuf::from("/nonexistent/x"), good.clone()]);
        std::fs::remove_file(&good).unwrap();
        assert_eq!(r.unwrap().len(), 1);
        assert!(roots_from_candidates(&[PathBuf::from("/nonexistent/x")]).is_err());
    }

    #[test]
    fn the_system_bundle_prefers_ssl_cert_file_then_distro_paths() {
        let c = system_bundle_candidates(Some("/img/ca.pem"));
        assert_eq!(c[0], PathBuf::from("/img/ca.pem"));
        assert!(c.contains(&PathBuf::from("/etc/ssl/certs/ca-certificates.crt")));
        assert!(c.contains(&PathBuf::from("/etc/pki/tls/certs/ca-bundle.crt")));
        let c = system_bundle_candidates(None);
        assert_eq!(c[0], PathBuf::from("/etc/ssl/certs/ca-certificates.crt"));
    }
}
