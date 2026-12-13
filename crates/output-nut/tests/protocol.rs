//! The listener over 127.0.0.1 on an ephemeral port: exact replies, error
//! codes, escaping, login, limits, allow list, stale data, two devices.
use rupsd_output_nut::{Cidr, FsdCounts, Limits, NutConfig, NutHandle, NutServer, Users, bind};
use rupsd_types::request::{OutputRequest, PeerSync, RequestPort, SubmitError};
use rupsd_types::{
    BootTime, CanonicalSnapshot, CommitRecord, Comms, DeviceKey, DeviceView, Flag, Health,
    HealthState, LifecycleState, PolicyState, Power, Provenance, Rfc3339, Scalar, SourceState,
    Status, StatusFlags, Value,
};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

const WAIT: Duration = Duration::from_secs(10);
/// How long a test waits for the server to act on real sockets. A busy
/// machine can take seconds; the deadline only bounds a test that would
/// otherwise hang.
const PATIENCE: Duration = Duration::from_secs(30);

fn view(name: &str, life: LifecycleState, vals: &[(&str, Scalar)], flags: &[Flag]) -> DeviceView {
    let values: BTreeMap<Arc<str>, Value> = vals
        .iter()
        .map(|(k, v)| {
            (
                Arc::from(*k),
                Value {
                    v: v.clone(),
                    unit: None,
                    provenance: Provenance::Measured,
                    source: "x".into(),
                    inputs: BTreeMap::new(),
                    ts: BootTime(Duration::from_millis(1)),
                },
            )
        })
        .collect();
    let mut f = StatusFlags::default();
    for x in flags {
        f.insert(*x);
    }
    DeviceView {
        name: name.into(),
        key: DeviceKey(format!("hid:{name}")),
        lifecycle: life,
        snapshot: Some(Arc::new(CanonicalSnapshot {
            values,
            status: Status {
                power: if flags.contains(&Flag::OnBattery) {
                    Power::OnBattery
                } else {
                    Power::OnLine
                },
                flags: f,
                unknown: StatusFlags::default(),
            },
            read_at: BootTime(Duration::from_millis(1)),
        })),
        last_ok: Some(BootTime(Duration::from_millis(1))),
        profile: None,
    }
}

fn text(s: &str) -> Scalar {
    Scalar::Text(s.to_owned())
}

fn ups() -> DeviceView {
    view(
        "ups",
        LifecycleState::Online,
        &[
            ("ups.model", text("Smart-UPS 1500")),
            ("battery.charge", Scalar::Int(100)),
            ("battery.voltage", Scalar::Float(13.5)),
            ("ups.beeper.enabled", Scalar::Bool(true)),
        ],
        &[Flag::OnLine, Flag::Charging],
    )
}

fn config(limits: Limits) -> NutConfig {
    NutConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        allow: vec![],
        users: BTreeMap::new(),
        limits,
        hostsync: Duration::ZERO,
    }
}

fn quick() -> Limits {
    Limits {
        pre_login_timeout: Duration::from_millis(300),
        idle_timeout: Duration::from_millis(300),
        write_timeout: Duration::from_millis(300),
        ..Limits::default()
    }
}

struct Harness {
    addr: std::net::SocketAddr,
    tx: watch::Sender<Vec<DeviceView>>,
    policy: Option<watch::Sender<PolicyState>>,
    handle: NutHandle,
    cancel: CancellationToken,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

async fn start(cfg: NutConfig, devices: Vec<DeviceView>) -> Harness {
    let (tx, rx) = watch::channel(devices);
    let listener = bind(&cfg).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let users = Users::from_pairs([("mon", "s3cret"), ("other", "pw2")]);
    let server = NutServer::with_users(cfg, users, rx);
    let cancel = CancellationToken::new();
    let handle = server.handle();
    tokio::spawn(server.run(listener, cancel.clone()));
    Harness {
        addr,
        tx,
        policy: None,
        handle,
        cancel,
    }
}

async fn start_policy(cfg: NutConfig, devices: Vec<DeviceView>, policy: PolicyState) -> Harness {
    let (tx, rx) = watch::channel(devices);
    let (ptx, prx) = watch::channel(policy);
    let listener = bind(&cfg).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let users = Users::from_pairs([("mon", "s3cret"), ("other", "pw2")]);
    let server = NutServer::with_users(cfg, users, rx).with_policy(prx);
    let handle = server.handle();
    let cancel = CancellationToken::new();
    tokio::spawn(server.run(listener, cancel.clone()));
    Harness {
        addr,
        tx,
        policy: Some(ptx),
        handle,
        cancel,
    }
}

fn source(name: &str, critical: bool) -> SourceState {
    SourceState {
        name: name.into(),
        power_value: 1,
        critical,
        last_power: Power::OnBattery,
        on_battery_since: None,
        comms: Comms::Ok,
        inactive_thresholds: vec![],
        hold: None,
    }
}

fn policy_of(sources: Vec<SourceState>, commit: Option<CommitRecord>) -> PolicyState {
    PolicyState {
        sources,
        min_supplies: 1,
        countdown: None,
        commit,
        actions: vec![],
        health: BTreeMap::new(),
        hooks: Vec::new(),
        armed: true,
    }
}

fn live() -> CommitRecord {
    CommitRecord::Live {
        boot_id: "b".into(),
        reason: "r".into(),
        committed_at: Rfc3339("2026-12-10T10:00:00Z".into()),
        committed_boottime: None,
        hook_budget_ms: None,
        early_starts: 0,
        actions: BTreeMap::new(),
    }
}

fn dry() -> CommitRecord {
    CommitRecord::DryRun {
        boot_id: "b".into(),
        reason: "r".into(),
        committed_at: Rfc3339("2026-12-10T10:00:00Z".into()),
    }
}

fn on_battery(name: &str) -> DeviceView {
    view(
        name,
        LifecycleState::Online,
        &[],
        &[Flag::OnBattery, Flag::Discharging],
    )
}

async fn status(c: &mut Client, ups: &str) -> String {
    c.one(&format!("GET VAR {ups} ups.status")).await
}

/// Wait until `cmd` answers `want` (the server reads the watch lazily).
async fn settles(c: &mut Client, ups: &str, want: &str) {
    for _ in 0..100 {
        if status(c, ups).await == want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(status(c, ups).await, want);
}

struct Client {
    r: BufReader<TcpStream>,
}

impl Client {
    async fn connect(h: &Harness) -> Client {
        Client {
            r: BufReader::new(TcpStream::connect(h.addr).await.unwrap()),
        }
    }

    async fn line(&mut self) -> String {
        let mut s = String::new();
        let n = tokio::time::timeout(WAIT, self.r.read_line(&mut s))
            .await
            .expect("reply in time")
            .unwrap();
        assert!(n > 0, "connection closed");
        assert!(s.ends_with('\n'));
        s.pop();
        s
    }

    /// One reply: a single line, or a whole `BEGIN LIST` block.
    async fn cmd(&mut self, c: &str) -> Vec<String> {
        self.r
            .get_mut()
            .write_all(format!("{c}\n").as_bytes())
            .await
            .unwrap();
        let first = self.line().await;
        let mut out = vec![first.clone()];
        if first.starts_with("BEGIN LIST") {
            loop {
                let l = self.line().await;
                let end = l.starts_with("END LIST");
                out.push(l);
                if end {
                    break;
                }
            }
        }
        out
    }

    async fn one(&mut self, c: &str) -> String {
        let r = self.cmd(c).await;
        assert_eq!(r.len(), 1, "{r:?}");
        r.into_iter().next().unwrap()
    }

    /// True when the server closes the connection within `WAIT`.
    async fn closed(&mut self) -> bool {
        let mut b = [0u8; 64];
        match tokio::time::timeout(WAIT, self.r.read(&mut b)).await {
            Ok(Ok(0) | Err(_)) => true,
            Ok(Ok(_)) => false,
            Err(_) => false,
        }
    }
}

#[tokio::test]
async fn ver_netver_help() {
    let h = start(config(Limits::default()), vec![ups()]).await;
    let mut c = Client::connect(&h).await;
    assert!(c.one("VER").await.starts_with("rupsd "));
    assert_eq!(c.one("NETVER").await, "1.3");
    assert_eq!(
        c.one("HELP").await,
        "Commands: HELP VER GET LIST SET INSTCMD LOGIN LOGOUT USERNAME PASSWORD STARTTLS MASTER PRIMARY FSD"
    );
}

#[tokio::test]
async fn list_ups_uses_name_and_model() {
    let h = start(config(Limits::default()), vec![ups()]).await;
    let mut c = Client::connect(&h).await;
    assert_eq!(
        c.cmd("LIST UPS").await,
        [
            "BEGIN LIST UPS",
            "UPS ups \"Smart-UPS 1500\"",
            "END LIST UPS"
        ]
    );
}

#[tokio::test]
async fn list_var_and_get_var_exact() {
    let h = start(config(Limits::default()), vec![ups()]).await;
    let mut c = Client::connect(&h).await;
    assert_eq!(
        c.cmd("LIST VAR ups").await,
        [
            "BEGIN LIST VAR ups",
            "VAR ups battery.charge \"100\"",
            "VAR ups battery.voltage \"13.5\"",
            "VAR ups ups.beeper.enabled \"1\"",
            "VAR ups ups.model \"Smart-UPS 1500\"",
            "VAR ups ups.status \"OL CHRG\"",
            "END LIST VAR ups"
        ]
    );
    assert_eq!(
        c.one("GET VAR ups battery.charge").await,
        "VAR ups battery.charge \"100\""
    );
    assert_eq!(
        c.one("GET VAR ups ups.status").await,
        "VAR ups ups.status \"OL CHRG\""
    );
    // Commands are not case sensitive, names are.
    assert_eq!(
        c.one("get var ups battery.charge").await,
        "VAR ups battery.charge \"100\""
    );
    assert_eq!(c.one("GET VAR UPS battery.charge").await, "ERR UNKNOWN-UPS");
}

#[tokio::test]
async fn read_errors() {
    let h = start(config(Limits::default()), vec![ups()]).await;
    let mut c = Client::connect(&h).await;
    assert_eq!(
        c.one("GET VAR ups nope.nope").await,
        "ERR VAR-NOT-SUPPORTED"
    );
    assert_eq!(
        c.one("GET VAR nope battery.charge").await,
        "ERR UNKNOWN-UPS"
    );
    assert_eq!(c.one("LIST VAR nope").await, "ERR UNKNOWN-UPS");
    assert_eq!(c.one("LIST VAR").await, "ERR INVALID-ARGUMENT");
    assert_eq!(c.one("GET VAR ups").await, "ERR INVALID-ARGUMENT");
    assert_eq!(c.one("GET").await, "ERR INVALID-ARGUMENT");
    assert_eq!(c.one("LIST").await, "ERR INVALID-ARGUMENT");
    assert_eq!(c.one("LIST BOGUS ups").await, "ERR INVALID-ARGUMENT");
    assert_eq!(
        c.one("GET VAR ups \"unterminated").await,
        "ERR INVALID-ARGUMENT"
    );
    assert_eq!(c.one("FROB").await, "ERR UNKNOWN-COMMAND");
    assert_eq!(
        c.one("LIST ENUM ups battery.charge").await,
        "ERR VAR-NOT-SUPPORTED"
    );
}

#[tokio::test]
async fn cmd_and_rw_lists_are_empty() {
    let h = start(config(Limits::default()), vec![ups()]).await;
    let mut c = Client::connect(&h).await;
    assert_eq!(
        c.cmd("LIST CMD ups").await,
        ["BEGIN LIST CMD ups", "END LIST CMD ups"]
    );
    assert_eq!(
        c.cmd("LIST RW ups").await,
        ["BEGIN LIST RW ups", "END LIST RW ups"]
    );
    assert_eq!(c.one("LIST CMD nope").await, "ERR UNKNOWN-UPS");
}

#[tokio::test]
async fn writes_and_control_commands_get_protocol_errors() {
    let h = start(config(Limits::default()), vec![ups()]).await;
    let mut c = Client::connect(&h).await;
    for cmd in [
        "SET VAR ups battery.charge 5",
        "INSTCMD ups beeper.off",
        "FSD ups",
        "PRIMARY ups",
        "MASTER ups",
    ] {
        assert_eq!(c.one(cmd).await, "ERR ACCESS-DENIED", "{cmd}");
    }
    assert_eq!(c.one("STARTTLS").await, "ERR FEATURE-NOT-CONFIGURED");
    // Still logged out and still serving after all that.
    assert_eq!(c.one("NETVER").await, "1.3");
}

#[tokio::test]
async fn values_are_escaped_stripped_and_capped() {
    let long = "x".repeat(400);
    let d = view(
        "ups",
        LifecycleState::Online,
        &[
            ("ups.model", text("He said \"hi\" \\ a\u{1}b\u{7f}c\td")),
            ("ups.mfr", text(&long)),
        ],
        &[],
    );
    let h = start(config(Limits::default()), vec![d]).await;
    let mut c = Client::connect(&h).await;
    assert_eq!(
        c.one("GET VAR ups ups.model").await,
        "VAR ups ups.model \"He said \\\"hi\\\" \\\\ abcd\""
    );
    let l = c.one("GET VAR ups ups.mfr").await;
    assert_eq!(l, format!("VAR ups ups.mfr \"{}\"", "x".repeat(255)));
    // The description in LIST UPS is escaped the same way.
    let r = c.cmd("LIST UPS").await;
    assert_eq!(r[1], "UPS ups \"He said \\\"hi\\\" \\\\ abcd\"");
}

#[tokio::test]
async fn quoted_arguments_are_understood() {
    let h = start(config(Limits::default()), vec![ups()]).await;
    let mut c = Client::connect(&h).await;
    assert_eq!(
        c.one("GET VAR \"ups\" \"battery.charge\"").await,
        "VAR ups battery.charge \"100\""
    );
}

#[tokio::test]
async fn login_flow_and_numlogins() {
    let h = start(config(Limits::default()), vec![ups()]).await;
    let mut c = Client::connect(&h).await;
    assert_eq!(c.one("GET NUMLOGINS ups").await, "NUMLOGINS ups 0");
    assert_eq!(c.cmd("LIST CLIENT ups").await, ["ERR ACCESS-DENIED"]);
    assert_eq!(c.one("LOGIN ups").await, "ERR USERNAME-REQUIRED");
    assert_eq!(c.one("USERNAME mon").await, "OK");
    assert_eq!(c.one("USERNAME mon").await, "ERR ALREADY-SET-USERNAME");
    assert_eq!(c.one("LOGIN ups").await, "ERR PASSWORD-REQUIRED");
    assert_eq!(c.one("PASSWORD s3cret").await, "OK");
    assert_eq!(c.one("PASSWORD s3cret").await, "ERR ALREADY-SET-PASSWORD");
    assert_eq!(c.one("LOGIN nope").await, "ERR UNKNOWN-UPS");
    assert_eq!(c.one("LOGIN").await, "ERR INVALID-ARGUMENT");
    assert_eq!(c.one("LOGIN ups").await, "OK");
    assert_eq!(c.one("LOGIN ups").await, "ERR ALREADY-LOGGED-IN");
    // As upsd does: already logged in wins over an unknown ups.
    assert_eq!(c.one("LOGIN nope").await, "ERR ALREADY-LOGGED-IN");
    assert_eq!(c.one("GET NUMLOGINS ups").await, "NUMLOGINS ups 1");
    assert_eq!(
        c.cmd("LIST CLIENT ups").await,
        [
            "BEGIN LIST CLIENT ups",
            "CLIENT ups 127.0.0.1",
            "END LIST CLIENT ups"
        ]
    );
    // A second client sees the login, then it goes with the logout.
    let mut d = Client::connect(&h).await;
    assert_eq!(d.one("GET NUMLOGINS ups").await, "NUMLOGINS ups 1");
    assert_eq!(c.one("LOGOUT").await, "OK Goodbye");
    assert!(c.closed().await);
    for _ in 0..50 {
        if d.one("GET NUMLOGINS ups").await == "NUMLOGINS ups 0" {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the login stayed after LOGOUT");
}

#[tokio::test]
async fn bad_password_and_unknown_user_are_alike() {
    let h = start(config(Limits::default()), vec![ups()]).await;
    for (u, p) in [("mon", "wrong"), ("nobody", "s3cret"), ("mon", "")] {
        let mut c = Client::connect(&h).await;
        assert_eq!(c.one(&format!("USERNAME {u}")).await, "OK");
        assert_eq!(c.one(&format!("PASSWORD \"{p}\"")).await, "OK");
        assert_eq!(c.one("LOGIN ups").await, "ERR ACCESS-DENIED", "{u}/{p}");
        // The connection stays usable and logged out.
        assert_eq!(c.one("GET NUMLOGINS ups").await, "NUMLOGINS ups 0");
    }
}

#[tokio::test]
async fn disconnect_without_logout_removes_the_login() {
    let h = start(config(Limits::default()), vec![ups()]).await;
    let mut c = Client::connect(&h).await;
    c.one("USERNAME mon").await;
    c.one("PASSWORD s3cret").await;
    assert_eq!(c.one("LOGIN ups").await, "OK");
    drop(c);
    let mut d = Client::connect(&h).await;
    for _ in 0..50 {
        if d.one("GET NUMLOGINS ups").await == "NUMLOGINS ups 0" {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the login stayed after the disconnect");
}

#[tokio::test]
async fn line_too_long_closes() {
    let limits = Limits {
        max_line: 64,
        ..Limits::default()
    };
    let h = start(config(limits), vec![ups()]).await;
    let mut c = Client::connect(&h).await;
    assert_eq!(
        c.one(&format!("GET VAR ups {}", "a".repeat(40))).await,
        "ERR VAR-NOT-SUPPORTED"
    );
    let long = format!("GET VAR ups {}", "a".repeat(200));
    c.r.get_mut()
        .write_all(format!("{long}\n").as_bytes())
        .await
        .unwrap();
    assert_eq!(c.line().await, "ERR INVALID-ARGUMENT");
    assert!(c.closed().await);
    // A long line with no end at all is cut off too.
    let mut d = Client::connect(&h).await;
    d.r.get_mut().write_all(&[b'a'; 500]).await.unwrap();
    assert_eq!(d.line().await, "ERR INVALID-ARGUMENT");
    assert!(d.closed().await);
}

#[tokio::test]
async fn per_address_cap() {
    let limits = Limits {
        per_address: 2,
        ..Limits::default()
    };
    let h = start(config(limits), vec![ups()]).await;
    let mut a = Client::connect(&h).await;
    let mut b = Client::connect(&h).await;
    assert_eq!(a.one("NETVER").await, "1.3");
    assert_eq!(b.one("NETVER").await, "1.3");
    let mut c = Client::connect(&h).await;
    assert!(c.closed().await, "the third connection from one address");
    drop(a);
    let mut d = None;
    for _ in 0..50 {
        let mut x = Client::connect(&h).await;
        if x.cmd("NETVER").await == ["1.3"] {
            d = Some(x);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(d.is_some(), "a slot freed by a disconnect is reusable");
}

#[tokio::test]
async fn total_cap_and_reserved_slots() {
    let limits = Limits {
        connections: 3,
        per_address: 10,
        reserved: 1,
        ..Limits::default()
    };
    let h = start(config(limits), vec![ups()]).await;
    let mut a = Client::connect(&h).await;
    let mut b = Client::connect(&h).await;
    assert_eq!(a.one("NETVER").await, "1.3");
    assert_eq!(b.one("NETVER").await, "1.3");
    // The third slot is reserved: it may say hello, not read, and a
    // refused command ends it.
    let mut r = Client::connect(&h).await;
    assert_eq!(r.one("NETVER").await, "1.3");
    assert_eq!(
        r.one("GET VAR ups battery.charge").await,
        "ERR ACCESS-DENIED"
    );
    assert!(r.closed().await);
    // A user can log in on it.
    let mut r = Client::connect(&h).await;
    assert_eq!(r.one("USERNAME mon").await, "OK");
    assert_eq!(r.one("PASSWORD s3cret").await, "OK");
    assert_eq!(r.one("LOGIN ups").await, "OK");
    assert_eq!(
        r.one("GET VAR ups battery.charge").await,
        "VAR ups battery.charge \"100\""
    );
    // Four is over the total.
    let mut x = Client::connect(&h).await;
    assert!(x.closed().await);
    // The logged-in client now holds a regular place: the reserved slot is
    // free again for the next login.
    drop(a);
    let mut again = None;
    for _ in 0..50 {
        let mut y = Client::connect(&h).await;
        if y.cmd("NETVER").await == ["1.3"] {
            again = Some(y);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(again.is_some());
}

#[tokio::test]
async fn silent_connection_is_dropped_before_login() {
    let h = start(config(quick()), vec![ups()]).await;
    let mut c = Client::connect(&h).await;
    let t = tokio::time::Instant::now();
    assert!(c.closed().await);
    assert!(t.elapsed() < Duration::from_secs(6), "{:?}", t.elapsed());
}

#[tokio::test]
async fn slow_line_does_not_extend_the_deadline() {
    let h = start(config(quick()), vec![ups()]).await;
    let mut c = Client::connect(&h).await;
    let t = tokio::time::Instant::now();
    // One byte every 100 ms, never a line end.
    let w = c.r.get_mut();
    for _ in 0..30 {
        if w.write_all(b"V").await.is_err() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        if t.elapsed() > Duration::from_secs(4) {
            break;
        }
    }
    assert!(c.closed().await);
    assert!(t.elapsed() < Duration::from_secs(6), "{:?}", t.elapsed());
}

#[tokio::test]
async fn idle_connection_is_dropped() {
    let h = start(config(quick()), vec![ups()]).await;
    let mut c = Client::connect(&h).await;
    assert_eq!(c.one("NETVER").await, "1.3");
    let t = tokio::time::Instant::now();
    assert!(c.closed().await);
    assert!(t.elapsed() < Duration::from_secs(6), "{:?}", t.elapsed());
}

#[tokio::test]
async fn busy_connection_is_not_idle() {
    let h = start(config(quick()), vec![ups()]).await;
    let mut c = Client::connect(&h).await;
    for _ in 0..8 {
        assert_eq!(c.one("NETVER").await, "1.3");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn a_reader_that_never_reads_cannot_hold_its_slot() {
    let limits = Limits {
        per_address: 1,
        ..quick()
    };
    let h = start(config(limits), vec![ups()]).await;
    let s = TcpStream::connect(h.addr).await.unwrap();
    let (_rd, mut wr) = s.into_split();
    // Ask for far more than the socket buffers hold, read nothing.
    let flood = tokio::spawn(async move {
        let line = b"LIST VAR ups\n".repeat(2000);
        // Until the server closes: a busy machine can stall one write
        // for seconds while the server is still reading.
        for _ in 0..200 {
            if !matches!(
                tokio::time::timeout(PATIENCE, wr.write_all(&line)).await,
                Ok(Ok(()))
            ) {
                break;
            }
        }
        wr
    });
    let mut got = None;
    let end = std::time::Instant::now() + PATIENCE;
    while std::time::Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(100)).await;
        // The flooding socket is still open on our side; the server must
        // have given up on it.
        let mut x = Client::connect(&h).await;
        let _ = x.r.get_mut().write_all(b"NETVER\n").await;
        let mut s = String::new();
        if let Ok(Ok(n)) = tokio::time::timeout(WAIT, x.r.read_line(&mut s)).await
            && n > 0
        {
            got = Some(s);
            break;
        }
    }
    assert_eq!(got.as_deref(), Some("1.3\n"));
    flood.abort();
}

#[tokio::test]
async fn allow_list_refuses_other_addresses() {
    let mut cfg = config(Limits::default());
    cfg.allow = vec!["10.0.0.0/8".parse::<Cidr>().unwrap()];
    let h = start(cfg, vec![ups()]).await;
    let mut c = Client::connect(&h).await;
    assert!(c.closed().await);
    let mut cfg = config(Limits::default());
    cfg.allow = vec!["127.0.0.0/8".parse::<Cidr>().unwrap()];
    let h = start(cfg, vec![ups()]).await;
    let mut c = Client::connect(&h).await;
    assert_eq!(c.one("NETVER").await, "1.3");
}

#[tokio::test]
async fn comms_lost_is_data_stale_and_recovers() {
    let h = start(config(Limits::default()), vec![ups()]).await;
    let mut c = Client::connect(&h).await;
    assert_eq!(
        c.one("GET VAR ups battery.charge").await,
        "VAR ups battery.charge \"100\""
    );
    let mut lost = ups();
    lost.lifecycle = LifecycleState::Lost;
    h.tx.send(vec![lost]).unwrap();
    for cmd in [
        "GET VAR ups battery.charge",
        "GET VAR ups ups.status",
        "LIST VAR ups",
    ] {
        assert_eq!(c.one(cmd).await, "ERR DATA-STALE", "{cmd}");
    }
    // The ups is still listed, and logins still work.
    assert_eq!(c.cmd("LIST UPS").await.len(), 3);
    assert_eq!(c.one("GET NUMLOGINS ups").await, "NUMLOGINS ups 0");
    // No data yet is stale as well.
    let mut none = ups();
    none.snapshot = None;
    h.tx.send(vec![none]).unwrap();
    assert_eq!(c.one("GET VAR ups battery.charge").await, "ERR DATA-STALE");
    h.tx.send(vec![ups()]).unwrap();
    assert_eq!(
        c.one("GET VAR ups battery.charge").await,
        "VAR ups battery.charge \"100\""
    );
}

#[tokio::test]
async fn status_follows_the_device_flags() {
    let mut d = ups();
    d = DeviceView {
        snapshot: ups().snapshot.map(|s| {
            let mut s = (*s).clone();
            s.status.flags = StatusFlags::default();
            s.status.power = Power::OnBattery;
            for f in [Flag::OnBattery, Flag::Discharging, Flag::LowBattery] {
                s.status.flags.insert(f);
            }
            Arc::new(s)
        }),
        ..d
    };
    let h = start(config(Limits::default()), vec![d]).await;
    let mut c = Client::connect(&h).await;
    assert_eq!(
        c.one("GET VAR ups ups.status").await,
        "VAR ups ups.status \"OB DISCHRG LB\""
    );
}

#[tokio::test]
async fn two_devices_are_two_upses() {
    let a = ups();
    let b = view(
        "garage",
        LifecycleState::Online,
        &[
            ("ups.model", text("Back-UPS")),
            ("battery.charge", Scalar::Int(42)),
        ],
        &[Flag::OnBattery],
    );
    let h = start(config(Limits::default()), vec![a, b]).await;
    let mut c = Client::connect(&h).await;
    assert_eq!(
        c.cmd("LIST UPS").await,
        [
            "BEGIN LIST UPS",
            "UPS garage \"Back-UPS\"",
            "UPS ups \"Smart-UPS 1500\"",
            "END LIST UPS"
        ]
    );
    assert_eq!(
        c.one("GET VAR garage battery.charge").await,
        "VAR garage battery.charge \"42\""
    );
    assert_eq!(
        c.one("GET VAR ups battery.charge").await,
        "VAR ups battery.charge \"100\""
    );
    assert_eq!(
        c.one("GET VAR garage ups.status").await,
        "VAR garage ups.status \"OB\""
    );
    // A login belongs to one ups.
    c.one("USERNAME mon").await;
    c.one("PASSWORD s3cret").await;
    assert_eq!(c.one("LOGIN garage").await, "OK");
    assert_eq!(c.one("GET NUMLOGINS garage").await, "NUMLOGINS garage 1");
    assert_eq!(c.one("GET NUMLOGINS ups").await, "NUMLOGINS ups 0");
}

#[tokio::test]
async fn a_device_without_a_model_is_described_by_its_name() {
    let d = view("solo", LifecycleState::Online, &[], &[]);
    let h = start(config(Limits::default()), vec![d]).await;
    let mut c = Client::connect(&h).await;
    assert_eq!(c.cmd("LIST UPS").await[1], "UPS solo \"solo\"");
}

#[tokio::test]
async fn bind_failure_is_an_error_not_a_panic() {
    let h = start(config(Limits::default()), vec![]).await;
    let mut cfg = config(Limits::default());
    cfg.listen = h.addr;
    assert!(bind(&cfg).await.is_err());
}

#[tokio::test]
async fn a_chatty_peer_cannot_hold_a_reserved_slot() {
    let limits = Limits {
        connections: 2,
        per_address: 10,
        reserved: 1,
        pre_login_timeout: Duration::from_millis(400),
        ..Limits::default()
    };
    let h = start(config(limits), vec![ups()]).await;
    let mut a = Client::connect(&h).await;
    assert_eq!(a.one("NETVER").await, "1.3");
    let mut r = Client::connect(&h).await;
    let t = tokio::time::Instant::now();
    // Harmless commands, faster than the timeout: one deadline anyway.
    let mut closed = false;
    while t.elapsed() < Duration::from_secs(6) {
        let w = r.r.get_mut().write_all(b"VER\n").await;
        let mut s = String::new();
        let rd = tokio::time::timeout(Duration::from_millis(100), r.r.read_line(&mut s)).await;
        if w.is_err() || matches!(rd, Ok(Ok(0) | Err(_))) {
            closed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(closed, "the reserved slot was held by a chatty peer");
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
}

#[tokio::test]
async fn protver_and_the_description_commands() {
    let h = start(config(Limits::default()), vec![ups()]).await;
    let mut c = Client::connect(&h).await;
    assert_eq!(c.one("PROTVER").await, "1.3");
    assert_eq!(
        c.one("GET UPSDESC ups").await,
        "UPSDESC ups \"Smart-UPS 1500\""
    );
    assert_eq!(c.one("GET UPSDESC nope").await, "ERR UNKNOWN-UPS");
    assert_eq!(
        c.one("GET DESC ups battery.charge").await,
        "DESC ups battery.charge \"Description unavailable\""
    );
    assert_eq!(c.one("GET DESC ups nope").await, "ERR VAR-NOT-SUPPORTED");
    assert_eq!(
        c.one("GET TYPE ups battery.charge").await,
        "TYPE ups battery.charge NUMBER"
    );
    assert_eq!(
        c.one("GET TYPE ups battery.voltage").await,
        "TYPE ups battery.voltage NUMBER"
    );
    assert_eq!(
        c.one("GET TYPE ups ups.model").await,
        "TYPE ups ups.model STRING:255"
    );
    assert_eq!(c.one("GET TYPE ups nope").await, "ERR VAR-NOT-SUPPORTED");
    assert_eq!(c.one("GET TYPE nope x").await, "ERR UNKNOWN-UPS");
}

#[tokio::test]
async fn crlf_and_non_utf8_over_a_socket() {
    let h = start(config(Limits::default()), vec![ups()]).await;
    let mut c = Client::connect(&h).await;
    c.r.get_mut().write_all(b"NETVER\r\n").await.unwrap();
    assert_eq!(c.line().await, "1.3");
    c.r.get_mut()
        .write_all(b"GET VAR ups \xff\xfe\x80\n")
        .await
        .unwrap();
    assert_eq!(c.line().await, "ERR VAR-NOT-SUPPORTED");
    c.r.get_mut().write_all(b"\xff\xfe\n").await.unwrap();
    assert_eq!(c.line().await, "ERR UNKNOWN-COMMAND");
    assert_eq!(c.one("NETVER").await, "1.3");
}

#[tokio::test]
async fn an_ipv4_mapped_peer_matches_the_v4_allow_list() {
    let Ok(l) = tokio::net::TcpListener::bind("[::1]:0").await else {
        return; // no IPv6 loopback here
    };
    drop(l);
    let mut cfg = config(Limits::default());
    cfg.listen = "[::]:0".parse().unwrap();
    cfg.allow = vec!["127.0.0.0/8".parse::<Cidr>().unwrap()];
    let (tx, rx) = watch::channel(vec![ups()]);
    let listener = bind(&cfg).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let cancel = CancellationToken::new();
    tokio::spawn(NutServer::with_users(cfg, Users::default(), rx).run(listener, cancel.clone()));
    let _keep = tx;
    // Dual stack: a v4 client arrives as ::ffff:127.0.0.1 and is allowed.
    let mut v4 = BufReader::new(TcpStream::connect(("127.0.0.1", port)).await.unwrap());
    v4.get_mut().write_all(b"NETVER\n").await.unwrap();
    let mut s = String::new();
    let n = tokio::time::timeout(WAIT, v4.read_line(&mut s))
        .await
        .unwrap()
        .unwrap();
    // A v6-only host (no dual stack) refuses the v4 connection instead.
    assert!(n == 0 || s == "1.3\n", "{s:?}");
    // ::1 is not in the list.
    let mut v6 = BufReader::new(TcpStream::connect(("::1", port)).await.unwrap());
    let mut b = [0u8; 8];
    let n = tokio::time::timeout(WAIT, v6.read(&mut b))
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(n, 0);
    cancel.cancel();
}

#[tokio::test]
async fn a_taken_port_is_retried_until_it_is_free() {
    let taken = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = taken.local_addr().unwrap();
    let mut cfg = config(Limits::default());
    cfg.listen = addr;
    let (_tx, rx) = watch::channel(vec![ups()]);
    let (htx, mut hrx) = watch::channel(Health {
        state: HealthState::Ok,
        detail: String::new(),
    });
    let cancel = CancellationToken::new();
    let server = NutServer::with_users(cfg, Users::default(), rx);
    tokio::spawn(server.run_retrying(
        htx,
        Duration::from_millis(20),
        Duration::from_millis(100),
        cancel.clone(),
    ));
    tokio::time::timeout(WAIT, hrx.wait_for(|h| h.state == HealthState::Degraded))
        .await
        .expect("degraded in time")
        .unwrap();
    assert!(hrx.borrow().detail.contains("cannot listen"));
    drop(taken);
    tokio::time::timeout(WAIT, hrx.wait_for(|h| h.state == HealthState::Ok))
        .await
        .expect("healthy once the port is free")
        .unwrap();
    let mut c = BufReader::new(TcpStream::connect(addr).await.unwrap());
    c.get_mut().write_all(b"NETVER\n").await.unwrap();
    let mut s = String::new();
    tokio::time::timeout(WAIT, c.read_line(&mut s))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(s, "1.3\n");
    cancel.cancel();
}

#[tokio::test]
async fn lb_follows_the_policy_per_source() {
    let a = on_battery("a");
    let b = on_battery("b");
    let h = start_policy(
        config(Limits::default()),
        vec![a, b],
        policy_of(vec![source("a", true), source("b", false)], None),
    )
    .await;
    let mut c = Client::connect(&h).await;
    assert_eq!(
        status(&mut c, "a").await,
        "VAR a ups.status \"OB DISCHRG LB\""
    );
    assert_eq!(status(&mut c, "b").await, "VAR b ups.status \"OB DISCHRG\"");
    // The policy releases it: the word goes away again.
    h.policy
        .as_ref()
        .unwrap()
        .send(policy_of(
            vec![source("a", false), source("b", false)],
            None,
        ))
        .unwrap();
    settles(&mut c, "a", "VAR a ups.status \"OB DISCHRG\"").await;
}

#[tokio::test]
async fn before_the_first_policy_state_there_is_no_lb_and_no_fsd() {
    let h = start(config(Limits::default()), vec![on_battery("a")]).await;
    let mut c = Client::connect(&h).await;
    assert_eq!(status(&mut c, "a").await, "VAR a ups.status \"OB DISCHRG\"");
}

#[tokio::test]
async fn a_dry_run_commit_shows_nothing_on_the_wire() {
    let h = start_policy(
        config(Limits::default()),
        vec![on_battery("a")],
        policy_of(vec![source("a", false)], Some(dry())),
    )
    .await;
    let mut c = Client::connect(&h).await;
    assert_eq!(status(&mut c, "a").await, "VAR a ups.status \"OB DISCHRG\"");
    let mut lost = on_battery("a");
    lost.lifecycle = LifecycleState::Lost;
    h.tx.send(vec![lost]).unwrap();
    assert_eq!(status(&mut c, "a").await, "ERR DATA-STALE");
}

#[tokio::test]
async fn a_live_commit_is_fsd_on_every_ups_and_beats_stale() {
    let h = start_policy(
        config(Limits::default()),
        vec![on_battery("a"), on_battery("b")],
        policy_of(vec![source("a", true), source("b", false)], None),
    )
    .await;
    let mut c = Client::connect(&h).await;
    assert_eq!(status(&mut c, "b").await, "VAR b ups.status \"OB DISCHRG\"");
    h.policy
        .as_ref()
        .unwrap()
        .send(policy_of(
            vec![source("a", true), source("b", false)],
            Some(live()),
        ))
        .unwrap();
    // FSD first, LB only where the policy holds the source critical.
    settles(&mut c, "a", "VAR a ups.status \"FSD OB DISCHRG LB\"").await;
    assert_eq!(
        status(&mut c, "b").await,
        "VAR b ups.status \"FSD OB DISCHRG\""
    );
    // Lost comms: ups.status still answers, the other variables stay stale.
    let mut lost = on_battery("b");
    lost.lifecycle = LifecycleState::Lost;
    let mut gone = on_battery("a");
    gone.snapshot = None;
    gone.lifecycle = LifecycleState::Lost;
    h.tx.send(vec![gone, lost]).unwrap();
    settles(&mut c, "a", "VAR a ups.status \"FSD LB\"").await;
    assert_eq!(
        status(&mut c, "b").await,
        "VAR b ups.status \"FSD OB DISCHRG\""
    );
    assert_eq!(c.one("GET VAR b battery.charge").await, "ERR DATA-STALE");
    assert_eq!(
        c.cmd("LIST VAR b").await,
        [
            "BEGIN LIST VAR b",
            "VAR b ups.status \"FSD OB DISCHRG\"",
            "END LIST VAR b"
        ]
    );
}

#[tokio::test]
async fn comms_lost_without_a_commit_stays_stale() {
    let h = start_policy(
        config(Limits::default()),
        vec![on_battery("a")],
        policy_of(vec![source("a", false)], None),
    )
    .await;
    let mut lost = on_battery("a");
    lost.lifecycle = LifecycleState::Lost;
    h.tx.send(vec![lost]).unwrap();
    let mut c = Client::connect(&h).await;
    settles(&mut c, "a", "ERR DATA-STALE").await;
}

#[tokio::test]
async fn each_login_remembers_whether_it_read_fsd() {
    let h = start_policy(
        config(Limits::default()),
        vec![on_battery("a")],
        policy_of(vec![source("a", false)], None),
    )
    .await;
    let mut one = Client::connect(&h).await;
    let mut two = Client::connect(&h).await;
    for c in [&mut one, &mut two] {
        c.one("USERNAME mon").await;
        c.one("PASSWORD s3cret").await;
        assert_eq!(c.one("LOGIN a").await, "OK");
    }
    let counts = |l, r| FsdCounts {
        logged_in: l,
        read: r,
    };
    // No commit: reading marks nothing.
    status(&mut one, "a").await;
    assert_eq!(h.handle.fsd_counts(), counts(2, 0));
    h.policy
        .as_ref()
        .unwrap()
        .send(policy_of(vec![source("a", false)], Some(live())))
        .unwrap();
    // Reading something else under FSD is not reading FSD.
    settles(&mut two, "a", "VAR a ups.status \"FSD OB DISCHRG\"").await;
    assert_eq!(h.handle.fsd_counts(), counts(2, 1));
    one.one("GET VAR a battery.charge").await;
    assert_eq!(h.handle.fsd_counts(), counts(2, 1));
    // LIST VAR counts as reading it.
    one.cmd("LIST VAR a").await;
    assert_eq!(h.handle.fsd_counts(), counts(2, 2));
    // A client that leaves is no longer counted; an anonymous reader is
    // never counted.
    let mut anon = Client::connect(&h).await;
    status(&mut anon, "a").await;
    assert_eq!(h.handle.fsd_counts(), counts(2, 2));
    assert_eq!(one.one("LOGOUT").await, "OK Goodbye");
    for _ in 0..100 {
        if h.handle.fsd_counts().logged_in == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(h.handle.fsd_counts(), counts(1, 1));
}

#[tokio::test]
async fn a_rehearsal_sends_no_policy_lb_over_the_wire() {
    let mut p = policy_of(vec![source("a", true)], Some(dry()));
    p.armed = false;
    let h = start_policy(config(Limits::default()), vec![on_battery("a")], p).await;
    let mut c = Client::connect(&h).await;
    assert_eq!(status(&mut c, "a").await, "VAR a ups.status \"OB DISCHRG\"");
    // Armed again: LB.
    h.policy
        .as_ref()
        .unwrap()
        .send(policy_of(vec![source("a", true)], None))
        .unwrap();
    settles(&mut c, "a", "VAR a ups.status \"OB DISCHRG LB\"").await;
}

#[tokio::test]
async fn a_client_that_never_reads_is_not_counted_as_having_read_fsd() {
    let limits = Limits {
        per_address: 4,
        ..quick()
    };
    let h = start_policy(
        config(limits),
        vec![on_battery("a")],
        policy_of(vec![source("a", false)], Some(live())),
    )
    .await;
    let s = TcpStream::connect(h.addr).await.unwrap();
    let (_rd, mut wr) = s.into_split();
    wr.write_all(b"USERNAME mon\nPASSWORD s3cret\nLOGIN a\n")
        .await
        .unwrap();
    let flood = tokio::spawn(async move {
        let line = b"LIST VAR a\n".repeat(2000);
        // Until the server closes: a busy machine can stall one write
        // for seconds while the server is still reading.
        for _ in 0..200 {
            if !matches!(
                tokio::time::timeout(PATIENCE, wr.write_all(&line)).await,
                Ok(Ok(()))
            ) {
                break;
            }
        }
        wr
    });
    // The server gives up on the silent reader; whatever it was told
    // before, nothing is left that counts.
    let end = std::time::Instant::now() + PATIENCE;
    while h.handle.fsd_counts().logged_in != 0 && std::time::Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        h.handle.fsd_counts(),
        FsdCounts {
            logged_in: 0,
            read: 0
        }
    );
    flood.abort();
}

// ---- host sync ------------------------------------------------

/// Collects the host sync notices the output sends the daemon.
#[derive(Default)]
struct Notices(std::sync::Mutex<Vec<PeerSync>>);

impl RequestPort for Notices {
    fn submit(&self, req: OutputRequest) -> Result<(), SubmitError> {
        if let OutputRequest::ShutdownSeen { sync, origin } = req {
            assert_eq!(origin.output, "nut");
            self.0.lock().unwrap().push(sync);
        }
        Ok(())
    }
}

impl Notices {
    fn last(&self) -> Option<PeerSync> {
        self.0.lock().unwrap().last().copied()
    }

    fn count(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    /// Wait until the last notice is `want`.
    async fn settles(&self, want: PeerSync) {
        for _ in 0..200 {
            if self.last() == Some(want) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(self.last(), Some(want));
    }
}

fn peers(waiting: u32, seen: u32) -> PeerSync {
    PeerSync { waiting, seen }
}

/// A server under a policy without a commit, and host sync reporting
/// into the returned notices.
async fn synced() -> (Harness, Arc<Notices>) {
    let h = start_policy(
        config(Limits::default()),
        vec![on_battery("a")],
        policy_of(vec![source("a", false)], None),
    )
    .await;
    let notices = Arc::new(Notices::default());
    tokio::spawn(rupsd_output_nut::host_sync(
        h.handle.clone(),
        h.policy.as_ref().unwrap().subscribe(),
        notices.clone(),
        h.cancel.clone(),
    ));
    (h, notices)
}

async fn logged_in(h: &Harness) -> Client {
    let mut c = Client::connect(h).await;
    c.one("USERNAME mon").await;
    c.one("PASSWORD s3cret").await;
    assert_eq!(c.one("LOGIN a").await, "OK");
    c
}

fn commit(h: &Harness, record: CommitRecord) {
    h.policy
        .as_ref()
        .unwrap()
        .send(policy_of(vec![source("a", false)], Some(record)))
        .unwrap();
}

#[tokio::test]
async fn host_sync_says_nothing_before_a_live_commit() {
    let (h, notices) = synced().await;
    let mut c = logged_in(&h).await;
    status(&mut c, "a").await;
    // A dry-run commit sends no FSD, so there is nothing to wait for.
    commit(&h, dry());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(notices.count(), 0);
}

#[tokio::test]
async fn host_sync_with_no_clients_is_done_at_the_commit() {
    let (h, notices) = synced().await;
    commit(&h, live());
    notices.settles(peers(0, 0)).await;
}

#[tokio::test]
async fn host_sync_counts_reads_and_logouts_of_the_clients_at_the_commit() {
    let (h, notices) = synced().await;
    let mut one = logged_in(&h).await;
    let mut two = logged_in(&h).await;
    // Reading before the commit is not reading FSD.
    status(&mut one, "a").await;
    commit(&h, live());
    notices.settles(peers(2, 0)).await;
    settles(&mut one, "a", "VAR a ups.status \"FSD OB DISCHRG\"").await;
    notices.settles(peers(2, 1)).await;
    // The other logs out without reading: it is not waited for.
    assert_eq!(two.one("LOGOUT").await, "OK Goodbye");
    notices.settles(peers(2, 2)).await;
}

#[tokio::test]
async fn host_sync_counts_a_closed_connection_as_gone() {
    let (h, notices) = synced().await;
    let c = logged_in(&h).await;
    commit(&h, live());
    notices.settles(peers(1, 0)).await;
    drop(c);
    notices.settles(peers(1, 1)).await;
}

#[tokio::test]
async fn host_sync_ignores_a_client_that_logs_in_after_the_commit() {
    let (h, notices) = synced().await;
    let mut early = logged_in(&h).await;
    commit(&h, live());
    notices.settles(peers(1, 0)).await;
    let mut late = logged_in(&h).await;
    settles(&mut late, "a", "VAR a ups.status \"FSD OB DISCHRG\"").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        notices.last(),
        Some(peers(1, 0)),
        "the late one is not counted"
    );
    settles(&mut early, "a", "VAR a ups.status \"FSD OB DISCHRG\"").await;
    notices.settles(peers(1, 1)).await;
    drop(late);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(notices.last(), Some(peers(1, 1)));
}
