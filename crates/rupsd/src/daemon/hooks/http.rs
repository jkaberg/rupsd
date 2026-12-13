//! The `http` backend of hooks: one POST of the
//! hook's fields as JSON to a fixed URL, an optional bearer token read
//! from a file at each call, one attempt, no redirects, and a deadline
//! that covers name resolution, connect, TLS and the answer.
//!
//! The client is small on purpose: HTTP/1.1 over a plain or rustls
//! stream, `Connection: close`, only the status line of the answer is
//! read (at most [`ANSWER_CAP`] bytes). TLS trust is the MQTT output's
//! (`rupsd_output_mqtt::tls`), with no switch to skip verification.
//!
//! Nothing here keeps the token: it is read, put on the wire and dropped,
//! and no message below contains it.

use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rupsd_action_host::hook_env;
use rupsd_model::yaml::parse_duration;
use rupsd_types::{HookEvent, HookReport, HookResult};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;

use super::{MAX_TIMEOUT, MIN_TIMEOUT, bad};

/// Of the answer, no more than this is read: the status line is all that
/// is used.
const ANSWER_CAP: usize = 4096;
/// A token longer than this is not a token.
const SECRET_CAP: usize = 4096;
const KEYS: [&str; 4] = ["url", "secret_file", "ca_file", "timeout"];

type Tls = Result<Arc<ClientConfig>, String>;

/// A hook that calls a URL.
#[derive(Clone)]
pub struct HttpHook {
    pub url: String,
    pub secret_file: Option<String>,
    /// A PEM file of certificates trusted for this hook in addition to the
    /// system roots (a private CA).
    pub ca_file: Option<String>,
    /// The TLS client config, built on first use (at the first check of
    /// this definition, off the runtime) and shared by its clones, so a
    /// definition builds it once and a reload builds it again.
    tls: Arc<OnceLock<Tls>>,
    #[cfg(test)]
    built: Arc<std::sync::atomic::AtomicUsize>,
}

impl PartialEq for HttpHook {
    fn eq(&self, o: &Self) -> bool {
        (&self.url, &self.secret_file, &self.ca_file) == (&o.url, &o.secret_file, &o.ca_file)
    }
}
impl Eq for HttpHook {}

/// The URL carries a secret more often than not (a webhook id), so Debug
/// shows the scheme and the host only.
impl std::fmt::Debug for HttpHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpHook")
            .field("url", &self.shown())
            .field("secret_file", &self.secret_file)
            .field("ca_file", &self.ca_file)
            .finish()
    }
}

impl HttpHook {
    /// What `status` and the policy payload show of the URL: the scheme
    /// and the host, never user information, path, query or fragment (a
    /// path often carries a webhook id).
    pub fn shown(&self) -> String {
        let lower = self.url.to_ascii_lowercase();
        let Some(split) = lower.find("://") else {
            return "<invalid>".to_owned();
        };
        let (scheme, rest) = (&self.url[..split], &self.url[split + 3..]);
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let host = rest[..end].rsplit('@').next().unwrap_or("");
        match target_of(&format!("{scheme}://{host}")) {
            Ok(t) => format!(
                "{}://{}/...",
                if t.tls { "https" } else { "http" },
                t.authority
            ),
            Err(_) => "<invalid>".to_owned(),
        }
    }

    pub fn new(url: &str, secret_file: Option<&str>, ca_file: Option<&str>) -> HttpHook {
        HttpHook {
            url: url.to_owned(),
            secret_file: secret_file.map(str::to_owned),
            ca_file: ca_file.map(str::to_owned),
            tls: Arc::default(),
            #[cfg(test)]
            built: Arc::default(),
        }
    }

    /// The TLS client config. Blocking the first time (it reads files).
    fn tls_config(&self) -> Result<Arc<ClientConfig>, String> {
        self.tls
            .get_or_init(|| {
                #[cfg(test)]
                self.built.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                rupsd_output_mqtt::tls::client_config_adding(self.ca_file.as_deref(), "ca_file")
            })
            .clone()
    }

    #[cfg(test)]
    pub fn builds(&self) -> usize {
        self.built.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Where a URL points.
#[derive(Debug, PartialEq, Eq)]
struct Target {
    tls: bool,
    /// Without brackets.
    host: String,
    port: u16,
    /// As the `Host` header wants it.
    authority: String,
    /// Path and query, always starting with `/`.
    path: String,
}

fn target_of(url: &str) -> Result<Target, String> {
    if url.bytes().any(|b| b <= b' ' || b == 0x7f) {
        return Err("must not contain spaces or control characters".into());
    }
    let lower = url.to_ascii_lowercase();
    let (tls, rest) = if lower.starts_with("https://") {
        (true, &url["https://".len()..])
    } else if lower.starts_with("http://") {
        (false, &url["http://".len()..])
    } else {
        return Err("must start with http:// or https://".into());
    };
    let rest = rest.split('#').next().unwrap_or("");
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    if authority.contains('@') {
        return Err("must not carry user information (user:password@); use secret_file".into());
    }
    let (host, port) = match authority.strip_prefix('[') {
        Some(inner) => {
            let (h, after) = inner
                .split_once(']')
                .ok_or("an IPv6 host needs a closing ]")?;
            (h, after.strip_prefix(':'))
        }
        None => match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        },
    };
    if host.is_empty() {
        return Err("has no host".into());
    }
    if !host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b':'))
    {
        return Err("the host is not a name or an address".into());
    }
    let port = match port {
        Some(p) => p
            .parse::<u16>()
            .ok()
            .filter(|p| *p != 0)
            .ok_or("the port must be a number from 1 to 65535")?,
        None if tls => 443,
        None => 80,
    };
    let path = match tail {
        "" => "/".to_owned(),
        t if t.starts_with('?') => format!("/{t}"),
        t => t.to_owned(),
    };
    Ok(Target {
        tls,
        host: host.to_owned(),
        port,
        authority: authority.to_owned(),
        path,
    })
}

/// `actions.hooks.<name>.http` as written, and its own `timeout` when set.
pub fn parse(name: &str, v: &Value) -> Result<(HttpHook, Option<Duration>), String> {
    let m = v.as_object().ok_or_else(|| {
        bad(
            name,
            "http",
            "expected a mapping with url, secret_file and timeout",
        )
    })?;
    if let Some(k) = m.keys().find(|k| !KEYS.contains(&k.as_str())) {
        return Err(bad(
            name,
            &format!("http.{k}"),
            &format!("unknown key; http has {}", KEYS.join(", ")),
        ));
    }
    let url = match m.get("url") {
        None => return Err(bad(name, "http.url", "required")),
        Some(u) => u
            .as_str()
            .ok_or_else(|| bad(name, "http.url", "expected a string"))?,
    };
    // The text of the URL is never echoed: it may carry a credential.
    target_of(url).map_err(|e| bad(name, "http.url", &e))?;
    let secret_file = match m.get("secret_file") {
        None => None,
        Some(f) => match f.as_str() {
            Some(p) if p.starts_with('/') => Some(p.to_owned()),
            _ => {
                return Err(bad(
                    name,
                    "http.secret_file",
                    "expected an absolute path to a file",
                ));
            }
        },
    };
    let ca_file = match m.get("ca_file") {
        None => None,
        Some(f) => match f.as_str() {
            Some(p) if p.starts_with('/') => Some(p),
            _ => {
                return Err(bad(
                    name,
                    "http.ca_file",
                    "expected an absolute path to a PEM file",
                ));
            }
        },
    };
    let timeout = match m.get("timeout") {
        None => None,
        Some(t) => {
            let text = t
                .as_str()
                .ok_or_else(|| bad(name, "http.timeout", "expected a duration such as 10s"))?;
            let d = parse_duration(text).map_err(|e| bad(name, "http.timeout", &e.to_string()))?;
            if !(MIN_TIMEOUT..=MAX_TIMEOUT).contains(&d) {
                return Err(bad(name, "http.timeout", "must be between 1s and 60s"));
            }
            Some(d)
        }
    };
    Ok((HttpHook::new(url, secret_file.as_deref(), ca_file), timeout))
}

/// The token in `path`, trimmed. The file must be a regular file nobody
/// but the owner and its group can touch. Blocking.
fn read_secret(path: &str) -> Result<String, String> {
    let what = |why: &str| format!("secret_file {path}: {why}");
    let mut f = std::fs::File::open(path).map_err(|e| what(&e.to_string()))?;
    let meta = f.metadata().map_err(|e| what(&e.to_string()))?;
    if !meta.is_file() {
        return Err(what("not a regular file"));
    }
    if meta.mode() & 0o007 != 0 {
        return Err(what(&format!(
            "readable by others (mode {:o}); run chmod o-rwx on it",
            meta.mode() & 0o777
        )));
    }
    let mut raw = Vec::new();
    (&mut f)
        .take(SECRET_CAP as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(|e| what(&e.to_string()))?;
    if raw.len() > SECRET_CAP {
        return Err(what("too large for a token"));
    }
    let text = std::str::from_utf8(&raw).map_err(|_| what("not a usable bearer token"))?;
    let token = text.trim();
    if token.is_empty() {
        return Err(what("empty"));
    }
    if !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(what(
            "not a usable bearer token (visible ASCII without spaces only)",
        ));
    }
    Ok(token.to_owned())
}

/// What the file system says of the secret file, if there is one, and of
/// the trust roots of an `https` URL. Blocking.
pub fn check(h: &HttpHook) -> Result<(), String> {
    if let Some(p) = &h.secret_file {
        read_secret(p)?;
    }
    if target_of(&h.url).is_ok_and(|t| t.tls) {
        h.tls_config()?;
    }
    Ok(())
}

/// The fields the command backend passes in its environment, as one flat
/// object: the names without `RUPSD_`, in lower case; numbers as numbers,
/// `dry_run` and `test` as booleans, an unknown value as `null`. `test`
/// is there only under `rupsd hook test`.
pub(super) fn body(name: &str, node: &str, ev: &HookEvent) -> Vec<u8> {
    let mut m = serde_json::Map::new();
    for (k, v) in hook_env(name, node, ev) {
        let Some(k) = k.strip_prefix("RUPSD_") else {
            continue;
        };
        let key = k.to_ascii_lowercase();
        let val = match key.as_str() {
            "dry_run" => json!(v == "1"),
            "test" => json!(true),
            "deadline_secs" | "after_s" | "battery_charge" | "battery_runtime"
            | "on_battery_secs" => v.parse::<i64>().map_or(Value::Null, |n| json!(n)),
            "device" | "power" if v.is_empty() => Value::Null,
            _ => json!(v),
        };
        m.insert(key, val);
    }
    Value::Object(m).to_string().into_bytes()
}

fn request(t: &Target, token: Option<&str>, body: &[u8]) -> Vec<u8> {
    let mut head = format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: rupsd\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        t.path,
        t.authority,
        body.len()
    );
    if let Some(token) = token {
        head.push_str("Authorization: Bearer ");
        head.push_str(token);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    let mut out = head.into_bytes();
    out.extend_from_slice(body);
    out
}

/// The status code of an HTTP/1.x status line.
fn status_of(line: &[u8]) -> Option<u16> {
    let line = std::str::from_utf8(line).ok()?;
    let mut parts = line.split(' ');
    if !parts.next()?.starts_with("HTTP/1.") {
        return None;
    }
    let code = parts.next()?;
    if code.len() != 3 {
        return None;
    }
    code.parse().ok().filter(|c| (100..600).contains(c))
}

/// Interim `1xx` answers skipped before the final one.
const MAX_INTERIM: usize = 8;

/// What the bytes read so far say.
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    /// The status of the final answer.
    Final(u16),
    More,
    Bad,
}

/// The final status in `buf`: an interim `1xx` answer (except 101, which
/// is a protocol switch nobody asked for) is skipped with its headers. A
/// line ends at `\n`, with or without the `\r` before it.
fn answer_of(buf: &[u8]) -> Answer {
    let mut rest = buf;
    for _ in 0..=MAX_INTERIM {
        let Some(nl) = rest.iter().position(|b| *b == b'\n') else {
            return Answer::More;
        };
        let line = rest[..nl].strip_suffix(b"\r").unwrap_or(&rest[..nl]);
        let Some(code) = status_of(line) else {
            return Answer::Bad;
        };
        if !(100..200).contains(&code) || code == 101 {
            return Answer::Final(code);
        }
        // Skip the headers: up to an empty line.
        let mut at = nl + 1;
        loop {
            let Some(n) = rest[at..].iter().position(|b| *b == b'\n') else {
                return Answer::More;
            };
            let l = &rest[at..at + n];
            at += n + 1;
            if l.is_empty() || l == b"\r" {
                break;
            }
        }
        rest = &rest[at..];
    }
    Answer::Bad
}

/// Send `req`, read up to the status of the final answer, stop there.
async fn roundtrip<S: AsyncRead + AsyncWrite + Unpin>(mut s: S, req: &[u8]) -> Result<u16, String> {
    s.write_all(req)
        .await
        .map_err(|e| format!("sending the request: {e}"))?;
    s.flush()
        .await
        .map_err(|e| format!("sending the request: {e}"))?;
    let mut buf = Vec::with_capacity(ANSWER_CAP);
    let mut chunk = [0u8; 256];
    loop {
        match answer_of(&buf) {
            Answer::Final(code) => return Ok(code),
            Answer::Bad => return Err("the answer is not HTTP".into()),
            Answer::More if buf.len() >= ANSWER_CAP => {
                return Err("the answer is not HTTP".into());
            }
            Answer::More => {}
        }
        match s.read(&mut chunk).await {
            Ok(0) => return Err("the server closed the connection without an answer".into()),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) => return Err(format!("reading the answer: {e}")),
        }
    }
}

async fn exchange(h: &HttpHook, body: &[u8]) -> Result<u16, String> {
    let t = target_of(&h.url)?;
    let token = match h.secret_file.clone() {
        Some(p) => Some(
            tokio::task::spawn_blocking(move || read_secret(&p))
                .await
                .map_err(|e| format!("reading the secret: {e}"))??,
        ),
        None => None,
    };
    let req = request(&t, token.as_deref(), body);
    drop(token);
    let tcp = TcpStream::connect((t.host.as_str(), t.port))
        .await
        .map_err(|e| format!("connecting: {e}"))?;
    // The request is one small write; a delayed ACK has no use here.
    let _ = tcp.set_nodelay(true);
    if !t.tls {
        return roundtrip(tcp, &req).await;
    }
    let hook = h.clone();
    let config = tokio::task::spawn_blocking(move || hook.tls_config())
        .await
        .map_err(|e| format!("TLS setup: {e}"))??;
    let name = ServerName::try_from(t.host.clone())
        .map_err(|_| "the host is not a valid TLS server name".to_owned())?;
    let tls = TlsConnector::from(config)
        .connect(name, tcp)
        .await
        .map_err(|e| format!("TLS: {e}"))?;
    roundtrip(tls, &req).await
}

/// One POST, for at most `timeout` in all. The future owns the socket: a
/// run that is dropped closes it.
pub async fn run(
    h: &HttpHook,
    name: &str,
    node: &str,
    ev: &HookEvent,
    timeout: Duration,
) -> HookReport {
    let started = Instant::now();
    let body = body(name, node, ev);
    let (result, http_status, note) = match tokio::time::timeout(timeout, exchange(h, &body)).await
    {
        Err(_) => (
            HookResult::Timeout,
            None,
            Some(format!("no answer within {} s", timeout.as_secs())),
        ),
        Ok(Ok(code)) if (200..300).contains(&code) => (HookResult::Ok, Some(code), None),
        Ok(Ok(code)) => (
            HookResult::Failed,
            Some(code),
            Some(format!("HTTP status {code}")),
        ),
        Ok(Err(e)) => (HookResult::Failed, None, Some(e)),
    };
    HookReport {
        result,
        exit: None,
        duration: started.elapsed(),
        stdout: String::new(),
        stderr: String::new(),
        truncated: false,
        note,
        http_status,
        unit_result: None,
    }
}
