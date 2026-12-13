//! Resolved settings of the listener, the CIDR allow list and the users.
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;
use std::time::Duration;

/// Connection limits and timeouts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    /// Connections in total.
    pub connections: usize,
    /// Connections from one address.
    pub per_address: usize,
    /// The last slots of `connections`: a connection that takes one can do
    /// nothing but log in, so a flood of anonymous readers never locks the
    /// configured users out.
    pub reserved: usize,
    /// How long a new connection has for its first line.
    pub pre_login_timeout: Duration,
    /// How long a connection has for each later line.
    pub idle_timeout: Duration,
    /// How long one reply may take to be accepted by the peer.
    pub write_timeout: Duration,
    /// Longest accepted line, in bytes, without the line end.
    pub max_line: usize,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            connections: 64,
            per_address: 8,
            reserved: 4,
            pre_login_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(120),
            write_timeout: Duration::from_secs(5),
            max_line: 1024,
        }
    }
}

/// An address range from the allow list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    addr: IpAddr,
    prefix: u8,
}

impl Cidr {
    /// Whether `ip` is inside the range. IPv4-mapped IPv6 addresses count
    /// as the IPv4 address.
    pub fn contains(&self, ip: IpAddr) -> bool {
        let (a, b) = match (self.addr, ip.to_canonical()) {
            (IpAddr::V4(a), IpAddr::V4(b)) => (u128::from(u32::from(a)), u128::from(u32::from(b))),
            (IpAddr::V6(a), IpAddr::V6(b)) => (u128::from(a), u128::from(b)),
            _ => return false,
        };
        let bits: u32 = if self.addr.is_ipv4() { 32 } else { 128 };
        let shift = bits - u32::from(self.prefix);
        if shift >= 128 {
            return true;
        }
        (a >> shift) == (b >> shift)
    }
}

impl FromStr for Cidr {
    type Err = String;

    /// `a.b.c.d/n`, `x::y/n` or a bare address (a single host).
    fn from_str(s: &str) -> Result<Cidr, String> {
        let (host, prefix) = match s.split_once('/') {
            Some((h, p)) => (h, Some(p)),
            None => (s, None),
        };
        let addr: IpAddr = host
            .parse()
            .map_err(|_| format!("{s:?} is not an address or CIDR range"))?;
        let addr = addr.to_canonical();
        let max: u8 = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            None => max,
            Some(p) => p
                .parse::<u8>()
                .ok()
                .filter(|n| *n <= max)
                .ok_or_else(|| format!("{s:?}: the prefix length must be 0-{max}"))?,
        };
        Ok(Cidr { addr, prefix })
    }
}

/// Everything the output needs to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NutConfig {
    pub listen: SocketAddr,
    /// Empty allows every address.
    pub allow: Vec<Cidr>,
    /// User name to the path of its password file.
    pub users: BTreeMap<String, String>,
    pub limits: Limits,
    /// `outputs.nut.hostsync`: how long the local power-off may wait, after
    /// a live commit, for the clients logged in then to read `FSD`. Zero
    /// turns host sync off.
    pub hostsync: Duration,
}

impl NutConfig {
    /// Misconfigurations worth a warning at start.
    pub fn warnings(&self) -> Vec<String> {
        let mut w = Vec::new();
        if !self.users.is_empty() && self.listen.ip().is_loopback() {
            w.push(format!(
                "outputs.nut.users are set but the listener is {} (loopback only): \
                 no other host can log in; set outputs.nut.listen to an address they reach",
                self.listen
            ));
        }
        w
    }

    /// Settings that cannot work together.
    pub fn validate(&self) -> Result<(), String> {
        let l = &self.limits;
        if l.reserved >= l.connections {
            return Err(format!(
                "outputs.nut.limits.reserved ({}) must be below outputs.nut.limits.connections ({}): \
                 anonymous readers would get no place at all",
                l.reserved, l.connections
            ));
        }
        Ok(())
    }

    pub fn allows(&self, ip: IpAddr) -> bool {
        self.allow.is_empty() || self.allow.iter().any(|c| c.contains(ip))
    }
}

/// `outputs.nut.users` as written: a map of user name to
/// `{ password_file: <path> }`.
pub fn parse_users(v: &serde_json::Value) -> Result<BTreeMap<String, String>, String> {
    let obj = v
        .as_object()
        .ok_or("outputs.nut.users: expected a map of user name to settings")?;
    let mut out = BTreeMap::new();
    for (name, entry) in obj {
        if name.is_empty()
            || name.len() > 64
            || name
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || c == '"' || c == '\\')
        {
            return Err(format!(
                "outputs.nut.users.{name}: a user name is 1-64 characters without spaces or quotes"
            ));
        }
        let e = entry
            .as_object()
            .ok_or_else(|| format!("outputs.nut.users.{name}: expected a map"))?;
        if let Some(k) = e.keys().find(|k| *k != "password_file") {
            return Err(format!("outputs.nut.users.{name}.{k}: unknown key"));
        }
        let path = e
            .get("password_file")
            .and_then(serde_json::Value::as_str)
            .filter(|p| !p.is_empty())
            .ok_or_else(|| format!("outputs.nut.users.{name}.password_file: expected a path"))?;
        out.insert(name.clone(), path.to_owned());
    }
    Ok(out)
}

/// The loaded passwords. The values are never printed.
#[derive(Clone, Default)]
pub struct Users(BTreeMap<String, String>);

impl std::fmt::Debug for Users {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.0.keys()).finish()
    }
}

impl Users {
    /// Read every password file: mode 0600 or 0640 (never readable by
    /// others), first line, not empty.
    pub fn load(specs: &BTreeMap<String, String>) -> Result<Users, String> {
        let mut m = BTreeMap::new();
        for (name, path) in specs {
            m.insert(name.clone(), read_password(path)?);
        }
        Ok(Users(m))
    }

    pub fn from_pairs<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> Users {
        Users(
            pairs
                .into_iter()
                .map(|(a, b)| (a.to_owned(), b.to_owned()))
                .collect(),
        )
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether the pair is valid. The comparison takes the same time for a
    /// wrong user as for a wrong password.
    pub fn verify(&self, user: &str, password: &str) -> bool {
        use sha2::{Digest, Sha256};
        let known = self.0.get(user);
        let expected = known.map_or("", String::as_str);
        // Fixed-length digests: the comparison does not depend on the
        // length of the expected password.
        let a = Sha256::digest(password.as_bytes());
        let b = Sha256::digest(expected.as_bytes());
        ct_eq(&a, &b) & known.is_some()
    }
}

/// Constant-time equality over the longer of the two lengths (callers
/// that must not leak a length compare fixed-length digests).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let n = a.len().max(b.len());
    let mut diff = a.len() ^ b.len();
    for i in 0..n {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    std::hint::black_box(diff) == 0
}

fn read_password(path: &str) -> Result<String, String> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    let mode = meta.permissions().mode() & 0o7777;
    if mode & !0o640 != 0 {
        return Err(format!("{path} has mode {mode:o}; it must be 0600 or 0640"));
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    let line = text.lines().next().unwrap_or("");
    if line.is_empty() {
        return Err(format!("{path} holds no password"));
    }
    Ok(line.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn cidr(s: &str) -> Cidr {
        s.parse().unwrap()
    }

    #[test]
    fn cidr_membership() {
        assert!(cidr("192.168.1.0/24").contains("192.168.1.77".parse().unwrap()));
        assert!(!cidr("192.168.1.0/24").contains("192.168.2.1".parse().unwrap()));
        assert!(cidr("10.0.0.5").contains("10.0.0.5".parse().unwrap()));
        assert!(!cidr("10.0.0.5").contains("10.0.0.6".parse().unwrap()));
        assert!(cidr("0.0.0.0/0").contains("8.8.8.8".parse().unwrap()));
        assert!(cidr("fd00::/8").contains("fd12::1".parse().unwrap()));
        assert!(!cidr("fd00::/8").contains("fe80::1".parse().unwrap()));
        assert!(!cidr("10.0.0.0/8").contains("fd00::1".parse().unwrap()));
        assert!(cidr("10.0.0.0/8").contains("::ffff:10.1.2.3".parse().unwrap()));
    }

    #[test]
    fn cidr_rejects_garbage() {
        for bad in ["", "x", "10.0.0.0/33", "10.0.0.0/-1", "::/129", "10.0.0/8"] {
            assert!(bad.parse::<Cidr>().is_err(), "{bad}");
        }
    }

    #[test]
    fn users_parse_and_reject() {
        let ok = serde_json::json!({"upsmon": {"password_file": "/etc/rupsd/nut.pass"}});
        assert_eq!(parse_users(&ok).unwrap()["upsmon"], "/etc/rupsd/nut.pass");
        for bad in [
            serde_json::json!([]),
            serde_json::json!({"a b": {"password_file": "/x"}}),
            serde_json::json!({"a": {}}),
            serde_json::json!({"a": {"password_file": "/x", "password": "p"}}),
            serde_json::json!({"a": "pw"}),
        ] {
            assert!(parse_users(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn verify_and_redaction() {
        let u = Users::from_pairs([("mon", "s3cret")]);
        assert!(u.verify("mon", "s3cret"));
        assert!(!u.verify("mon", "s3cre"));
        assert!(!u.verify("mon", "s3cret!"));
        assert!(!u.verify("other", "s3cret"));
        assert!(!u.verify("other", ""));
        assert!(!format!("{u:?}").contains("s3cret"));
        assert!(ct_eq(b"", b""));
        assert!(!ct_eq(b"a", b""));
    }

    #[test]
    fn password_files_must_not_be_readable_by_others() {
        let dir = std::env::temp_dir().join(format!("rupsd-nut-pw-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pw");
        std::fs::write(&path, "hunter2\nignored\n").unwrap();
        let specs: BTreeMap<String, String> = [("u".to_owned(), path.display().to_string())].into();
        for (mode, ok) in [(0o600, true), (0o640, true), (0o644, false), (0o660, false)] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            let r = Users::load(&specs);
            assert_eq!(r.is_ok(), ok, "{mode:o}");
            if let Ok(u) = r {
                assert!(u.verify("u", "hunter2"));
            }
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&path, "\n").unwrap();
        assert!(Users::load(&specs).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn warns_when_users_and_loopback_only() {
        let mut c = NutConfig {
            listen: "127.0.0.1:3493".parse().unwrap(),
            allow: vec![],
            users: BTreeMap::new(),
            limits: Limits::default(),
            hostsync: Duration::ZERO,
        };
        assert!(c.warnings().is_empty());
        c.users.insert("u".into(), "/p".into());
        assert_eq!(c.warnings().len(), 1);
        c.listen = "0.0.0.0:3493".parse().unwrap();
        assert!(c.warnings().is_empty());
    }

    #[test]
    fn reserved_must_leave_room_for_readers() {
        let mut c = NutConfig {
            listen: "127.0.0.1:3493".parse().unwrap(),
            allow: vec![],
            users: BTreeMap::new(),
            limits: Limits::default(),
            hostsync: Duration::ZERO,
        };
        assert!(c.validate().is_ok());
        c.limits.reserved = c.limits.connections;
        let e = c.validate().unwrap_err();
        assert!(e.contains("outputs.nut.limits.reserved"), "{e}");
        c.limits.reserved = c.limits.connections + 1;
        assert!(c.validate().is_err());
        c.limits.reserved = 0;
        assert!(c.validate().is_ok());
    }

    #[test]
    fn allow_list_decides() {
        let mut c = NutConfig {
            listen: "0.0.0.0:3493".parse().unwrap(),
            allow: vec![],
            users: BTreeMap::new(),
            limits: Limits::default(),
            hostsync: Duration::ZERO,
        };
        assert!(c.allows("1.2.3.4".parse().unwrap()));
        c.allow = vec![cidr("10.0.0.0/8")];
        assert!(c.allows("10.9.9.9".parse().unwrap()));
        assert!(!c.allows("1.2.3.4".parse().unwrap()));
    }
}
