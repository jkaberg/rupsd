//! The command interpreter: pure, one line in, one reply out.
//!
//! Reply forms follow the NUT network protocol (`NETVER` 1.3): a single
//! line, or `BEGIN LIST <what>` ... `END LIST <what>`; errors are
//! `ERR <CODE>`.
use crate::config::Users;
use crate::logins::Logins;
use crate::status::{Overlay, ups_status_with};
use crate::wire::{quote, token_ok, tokenize};
use rupsd_types::{DeviceView, LifecycleState, Scalar};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::net::IpAddr;

/// What the session sends back.
#[derive(Debug, PartialEq, Eq)]
pub struct Outcome {
    pub reply: String,
    pub close: bool,
    /// The reply carries a status with `FSD`: the server notes it for the
    /// client once the reply was written, not before.
    pub read_fsd: bool,
}

/// What a command can see.
#[derive(Debug)]
pub struct World<'a> {
    pub devices: &'a [DeviceView],
    pub overlay: &'a Overlay,
    pub users: &'a Users,
    pub logins: &'a Logins,
}

const HELP: &str = "Commands: HELP VER GET LIST SET INSTCMD LOGIN LOGOUT USERNAME PASSWORD STARTTLS MASTER PRIMARY FSD";

/// One connection's state.
#[derive(Debug)]
pub struct Session {
    id: u64,
    ip: IpAddr,
    /// Took a reserved slot: nothing but logging in is allowed.
    restricted: bool,
    username: Option<String>,
    password: Option<String>,
    logged_in: Option<String>,
}

impl Session {
    pub fn new(id: u64, ip: IpAddr, restricted: bool) -> Session {
        Session {
            id,
            ip,
            restricted,
            username: None,
            password: None,
            logged_in: None,
        }
    }

    pub fn logged_in(&self) -> bool {
        self.logged_in.is_some()
    }

    pub fn handle(&mut self, line: &str, w: &World<'_>) -> Outcome {
        let Ok(words) = tokenize(line) else {
            return err("INVALID-ARGUMENT");
        };
        let Some((cmd, args)) = words.split_first() else {
            return Outcome {
                reply: String::new(),
                close: false,
                read_fsd: false,
            };
        };
        let cmd = cmd.to_ascii_uppercase();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut out = self.dispatch(&cmd, &args, w);
        out.read_fsd =
            w.overlay.fsd() && !out.reply.starts_with("ERR") && reads_status(&cmd, &args);
        out
    }

    fn dispatch(&mut self, cmd: &str, args: &[&str], w: &World<'_>) -> Outcome {
        // A reserved place is for logging in: anything else ends it.
        if self.restricted
            && !self.logged_in()
            && !matches!(
                cmd,
                "USERNAME"
                    | "PASSWORD"
                    | "LOGIN"
                    | "LOGOUT"
                    | "VER"
                    | "NETVER"
                    | "PROTVER"
                    | "HELP"
            )
        {
            return Outcome {
                reply: "ERR ACCESS-DENIED\n".into(),
                close: true,
                read_fsd: false,
            };
        }
        match (cmd, args) {
            ("VER", _) => ok_line(&format!(
                "rupsd {} (read-only NUT protocol server)",
                env!("CARGO_PKG_VERSION")
            )),
            ("NETVER" | "PROTVER", _) => ok_line("1.3"),
            ("HELP", _) => ok_line(HELP),
            ("LOGOUT", _) => Outcome {
                reply: "OK Goodbye\n".into(),
                close: true,
                read_fsd: false,
            },
            ("USERNAME", [u]) => {
                if self.username.is_some() {
                    return err("ALREADY-SET-USERNAME");
                }
                self.username = Some((*u).to_owned());
                ok_line("OK")
            }
            ("PASSWORD", [p]) => {
                if self.password.is_some() {
                    return err("ALREADY-SET-PASSWORD");
                }
                self.password = Some((*p).to_owned());
                ok_line("OK")
            }
            ("USERNAME" | "PASSWORD", _) => err("INVALID-ARGUMENT"),
            ("LOGIN", [ups]) => self.login(ups, w),
            ("LOGIN", _) => err("INVALID-ARGUMENT"),
            ("LIST", args) => self.list(args, w),
            ("GET", args) => get(args, w),
            // Nothing a client can say here is allowed: there are no
            // writable variables and no commands, and no one may stop the
            // host through this port yet.
            ("SET" | "INSTCMD" | "FSD" | "PRIMARY" | "MASTER", _) => err("ACCESS-DENIED"),
            ("STARTTLS", _) => err("FEATURE-NOT-CONFIGURED"),
            _ => err("UNKNOWN-COMMAND"),
        }
    }

    fn login(&mut self, ups: &str, w: &World<'_>) -> Outcome {
        if self.logged_in() {
            return err("ALREADY-LOGGED-IN");
        }
        if find(w.devices, ups).is_none() {
            return err("UNKNOWN-UPS");
        }
        let (Some(u), Some(p)) = (&self.username, &self.password) else {
            return err(if self.username.is_none() {
                "USERNAME-REQUIRED"
            } else {
                "PASSWORD-REQUIRED"
            });
        };
        if !w.users.verify(u, p) {
            return err("ACCESS-DENIED");
        }
        w.logins.add(ups, self.id, self.ip);
        self.logged_in = Some(ups.to_owned());
        ok_line("OK")
    }

    fn list(&self, args: &[&str], w: &World<'_>) -> Outcome {
        match args {
            [what] if is_word(what, "UPS") => {
                let mut out = String::from("BEGIN LIST UPS\n");
                for d in sorted(w.devices) {
                    if token_ok(&d.name) {
                        let _ = writeln!(out, "UPS {} {}", d.name, quote(&description(d)));
                    }
                }
                out.push_str("END LIST UPS\n");
                reply(out)
            }
            [what, ups] if is_word(what, "VAR") => match find(w.devices, ups) {
                None => err("UNKNOWN-UPS"),
                Some(d) => {
                    let Some(vars) = readable(d, w.overlay, None) else {
                        return err("DATA-STALE");
                    };
                    let mut out = format!("BEGIN LIST VAR {ups}\n");
                    for (k, v) in vars {
                        let _ = writeln!(out, "VAR {ups} {k} {}", quote(&v));
                    }
                    let _ = writeln!(out, "END LIST VAR {ups}");
                    reply(out)
                }
            },
            [what, ups] if is_word(what, "CMD") || is_word(what, "RW") => {
                let what = what.to_ascii_uppercase();
                match find(w.devices, ups) {
                    None => err("UNKNOWN-UPS"),
                    Some(_) => reply(format!("BEGIN LIST {what} {ups}\nEND LIST {what} {ups}\n")),
                }
            }
            [what, ups] if is_word(what, "CLIENT") => {
                if !self.logged_in() {
                    return err("ACCESS-DENIED");
                }
                if find(w.devices, ups).is_none() {
                    return err("UNKNOWN-UPS");
                }
                let mut out = format!("BEGIN LIST CLIENT {ups}\n");
                for ip in w.logins.list(ups) {
                    let _ = writeln!(out, "CLIENT {ups} {ip}");
                }
                let _ = writeln!(out, "END LIST CLIENT {ups}");
                reply(out)
            }
            [what, ups, _] if is_word(what, "ENUM") || is_word(what, "RANGE") => {
                match find(w.devices, ups) {
                    None => err("UNKNOWN-UPS"),
                    Some(_) => err("VAR-NOT-SUPPORTED"),
                }
            }
            _ => err("INVALID-ARGUMENT"),
        }
    }
}

fn get(args: &[&str], w: &World<'_>) -> Outcome {
    match args {
        [what, ups, var] if is_word(what, "VAR") => match find(w.devices, ups) {
            None => err("UNKNOWN-UPS"),
            Some(d) => match readable(d, w.overlay, Some(var)) {
                None => err("DATA-STALE"),
                Some(vars) => match vars.get(*var) {
                    Some(v) => reply(format!("VAR {ups} {var} {}\n", quote(v))),
                    None => err("VAR-NOT-SUPPORTED"),
                },
            },
        },
        [what, ups] if is_word(what, "NUMLOGINS") => match find(w.devices, ups) {
            None => err("UNKNOWN-UPS"),
            Some(_) => reply(format!("NUMLOGINS {ups} {}\n", w.logins.count(ups))),
        },
        [what, ups] if is_word(what, "UPSDESC") => match find(w.devices, ups) {
            None => err("UNKNOWN-UPS"),
            Some(d) => reply(format!("UPSDESC {ups} {}\n", quote(&description(d)))),
        },
        [what, ups, var] if is_word(what, "DESC") || is_word(what, "TYPE") => {
            match find(w.devices, ups) {
                None => err("UNKNOWN-UPS"),
                Some(d) => {
                    let Some(vars) = readable(d, w.overlay, Some(var)) else {
                        return err("DATA-STALE");
                    };
                    let Some(v) = vars.get(*var).cloned() else {
                        return err("VAR-NOT-SUPPORTED");
                    };
                    if is_word(what, "DESC") {
                        return reply(format!("DESC {ups} {var} \"Description unavailable\"\n"));
                    }
                    // Read-only: no `RW`. Numbers are `NUMBER` (also what a
                    // type-less variable means); text is a string up to the
                    // value cap.
                    let ty = if v.parse::<f64>().is_ok() {
                        "NUMBER".to_owned()
                    } else {
                        format!("STRING:{}", crate::wire::MAX_VALUE)
                    };
                    reply(format!("TYPE {ups} {var} {ty}\n"))
                }
            }
        }
        _ => err("INVALID-ARGUMENT"),
    }
}

fn is_word(got: &str, want: &str) -> bool {
    got.eq_ignore_ascii_case(want)
}

fn ok_line(s: &str) -> Outcome {
    reply(format!("{s}\n"))
}

fn reply(s: String) -> Outcome {
    Outcome {
        reply: s,
        close: false,
        read_fsd: false,
    }
}

/// An error reply.
pub fn err(code: &str) -> Outcome {
    reply(format!("ERR {code}\n"))
}

fn find<'a>(devices: &'a [DeviceView], name: &str) -> Option<&'a DeviceView> {
    devices
        .iter()
        .find(|d| &*d.name == name && token_ok(&d.name))
}

fn sorted(devices: &[DeviceView]) -> Vec<&DeviceView> {
    let mut v: Vec<&DeviceView> = devices.iter().collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v
}

/// Comms are not good: the variables are stale the NUT way.
fn stale(d: &DeviceView) -> bool {
    d.snapshot.is_none()
        || !matches!(
            d.lifecycle,
            LifecycleState::Online | LifecycleState::Degraded
        )
}

/// What a client may read now: everything while comms are good. When they
/// are not it is stale (`None`), except that a live commit makes
/// `ups.status` answer `FSD` (plus what is known) so no client misses the
/// forced shutdown behind a stale answer. `var` is the one variable asked
/// for, if any: every other one stays stale.
fn readable(
    d: &DeviceView,
    overlay: &Overlay,
    var: Option<&str>,
) -> Option<BTreeMap<String, String>> {
    if !stale(d) {
        return Some(variables(d, overlay));
    }
    (overlay.fsd() && var.is_none_or(|v| v == "ups.status"))
        .then(|| BTreeMap::from([("ups.status".to_owned(), ups_status_with(d, overlay))]))
}

/// The two commands that hand out `ups.status`.
fn reads_status(cmd: &str, args: &[&str]) -> bool {
    match (cmd, args) {
        ("GET", [what, _, var]) => is_word(what, "VAR") && *var == "ups.status",
        ("LIST", [what, _]) => is_word(what, "VAR"),
        _ => false,
    }
}

fn description(d: &DeviceView) -> String {
    match variables(d, &Overlay::default()).get("ups.model") {
        Some(m) if !m.is_empty() => m.clone(),
        _ => d.name.to_string(),
    }
}

fn render(v: &Scalar) -> Option<String> {
    match v {
        Scalar::Bool(b) => Some(if *b { "1" } else { "0" }.to_owned()),
        Scalar::Int(i) => Some(i.to_string()),
        Scalar::Float(f) if f.is_finite() => Some(f.to_string()),
        Scalar::Float(_) => None,
        Scalar::Text(t) => Some(t.clone()),
    }
}

/// The variables of a device under their canonical names, with
/// `ups.status` from the one mapping function.
pub fn variables(d: &DeviceView, overlay: &Overlay) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    let Some(snap) = &d.snapshot else {
        return m;
    };
    for (name, value) in &snap.values {
        if token_ok(name)
            && let Some(s) = render(&value.v)
        {
            m.insert(name.to_string(), s);
        }
    }
    m.insert("ups.status".to_owned(), ups_status_with(d, overlay));
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Users;
    use rupsd_types::{
        BootTime, CanonicalSnapshot, CommitRecord, DeviceKey, Flag, PolicyState, Power, Rfc3339,
        Status, StatusFlags,
    };

    fn device() -> DeviceView {
        let mut f = StatusFlags::default();
        f.insert(Flag::Discharging);
        DeviceView {
            name: "a".into(),
            key: DeviceKey("k".into()),
            lifecycle: LifecycleState::Online,
            snapshot: Some(std::sync::Arc::new(CanonicalSnapshot {
                values: BTreeMap::new(),
                status: Status {
                    power: Power::OnBattery,
                    flags: f,
                    unknown: StatusFlags::default(),
                },
                read_at: BootTime(std::time::Duration::ZERO),
            })),
            last_ok: None,
            profile: None,
        }
    }

    /// Apparent power, temperatures, currents and capacity are listed under
    /// their names, as plain numbers.
    #[test]
    fn power_temperature_current_and_capacity_are_listed() {
        use rupsd_types::{Provenance, Unit, Value};
        let mut d = device();
        let mut snap = (**d.snapshot.as_ref().unwrap()).clone();
        for (name, x, u) in [
            ("ups.power", 430.0, Unit::VA),
            ("ups.temperature", 24.9, Unit::Celsius),
            ("battery.temperature", 21.0, Unit::Celsius),
            ("input.current", 0.1, Unit::A),
            ("output.current", 1.7, Unit::A),
            ("battery.capacity", 7.2, Unit::Ah),
        ] {
            snap.values.insert(
                name.into(),
                Value {
                    v: Scalar::Float(x),
                    unit: Some(u),
                    provenance: Provenance::Measured,
                    source: "x".into(),
                    inputs: BTreeMap::new(),
                    ts: BootTime(std::time::Duration::ZERO),
                },
            );
        }
        d.snapshot = Some(std::sync::Arc::new(snap));
        let v = variables(&d, &Overlay::default());
        for (name, want) in [
            ("ups.power", "430"),
            ("ups.temperature", "24.9"),
            ("battery.temperature", "21"),
            ("input.current", "0.1"),
            ("output.current", "1.7"),
            ("battery.capacity", "7.2"),
        ] {
            assert_eq!(v.get(name).map(String::as_str), Some(want), "{name}");
        }
    }

    #[test]
    fn reading_fsd_is_reported_not_recorded() {
        let live = PolicyState {
            sources: vec![],
            min_supplies: 1,
            countdown: None,
            commit: Some(CommitRecord::Live {
                boot_id: "b".into(),
                reason: "r".into(),
                committed_at: Rfc3339("2026-12-10T10:00:00Z".into()),
                committed_boottime: None,
                hook_budget_ms: None,
                early_starts: 0,
                actions: BTreeMap::new(),
            }),
            actions: vec![],
            health: BTreeMap::new(),
            hooks: Vec::new(),
            armed: true,
        };
        let overlay = Overlay::from_policy(&live);
        let users = Users::from_pairs([("mon", "pw")]);
        let logins = Logins::default();
        let devices = [device()];
        let w = World {
            devices: &devices,
            overlay: &overlay,
            users: &users,
            logins: &logins,
        };
        let mut s = Session::new(1, "127.0.0.1".parse().unwrap(), false);
        for l in ["USERNAME mon", "PASSWORD pw", "LOGIN a"] {
            s.handle(l, &w);
        }
        let out = s.handle("GET VAR a ups.status", &w);
        assert!(out.reply.contains("FSD"), "{out:?}");
        assert!(out.read_fsd);
        // Nothing is on the wire yet, so nothing is recorded.
        assert_eq!(logins.fsd_counts().read, 0);
        let out = s.handle("NETVER", &w);
        assert!(!out.read_fsd);
    }
}
