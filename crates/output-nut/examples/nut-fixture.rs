//! A NUT server on loopback with a scripted state, for the interop script
//! (`scripts/interop/nut-interop.sh`) to point real `upsc` and `upsmon`
//! at. It is the real `NutServer` and nothing else: no device, no daemon.
//!
//! ```text
//! nut-fixture <password-file> [PORT] [--two] [--hostsync SECS]
//! ```
//!
//! With `--hostsync`, the fixture holds a pretend power-off until every
//! client logged in at a live commit (`fsd`) has read `FSD` or left, at
//! most SECS, and says on stderr how long that took: one
//! `hostsync waiting=N seen=M after=<ms>ms` line per change, then
//! `hostsync done after <ms> ms` or `hostsync timeout after <SECS> s`.
//!
//! One ups `ups` (and `ups2`, always on line, with `--two`) and one user
//! `monuser`. Commands arrive on stdin, one word per line: `online`,
//! `onbatt`, `lowbatt`, `critical`, `critical-dryrun`, `fsd`, `stale`,
//! `quit`. Each accepted one is answered with `ok <word>` on stdout; an
//! unknown one with `unknown <word>` on stderr. The first stdout line is
//! `listening <addr>`. End of input exits.
use rupsd_output_nut::{Limits, NutConfig, NutServer, bind, host_sync};
use rupsd_types::request::{OutputRequest, PeerSync, RequestPort, SubmitError};
use rupsd_types::{
    BootTime, CanonicalSnapshot, CommitRecord, Comms, DeviceKey, DeviceView, Flag, LifecycleState,
    PolicyState, Power, Provenance, Rfc3339, Scalar, SourceState, Status, StatusFlags, Value,
};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

const DEFAULT_PORT: u16 = 13493;

/// What the script can ask the fixture to look like.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scene {
    Online,
    OnBatt,
    LowBatt,
    Critical,
    CriticalDryRun,
    Fsd,
    Stale,
}

impl Scene {
    fn parse(word: &str) -> Option<Scene> {
        Some(match word {
            "online" => Scene::Online,
            "onbatt" => Scene::OnBatt,
            "lowbatt" => Scene::LowBatt,
            "critical" => Scene::Critical,
            "critical-dryrun" => Scene::CriticalDryRun,
            "fsd" => Scene::Fsd,
            "stale" => Scene::Stale,
            _ => return None,
        })
    }

    fn on_battery(self) -> bool {
        matches!(
            self,
            Scene::OnBatt | Scene::LowBatt | Scene::Critical | Scene::CriticalDryRun
        )
    }

    fn lifecycle(self) -> LifecycleState {
        if self == Scene::Stale {
            LifecycleState::Lost
        } else {
            LifecycleState::Online
        }
    }
}

fn text(s: &str) -> Scalar {
    Scalar::Text(s.to_owned())
}

/// The fixed variable set of a realistic UPS; the charge and the runtime
/// fall while on battery.
fn values(on_battery: bool) -> BTreeMap<Arc<str>, Value> {
    let (charge, runtime, volts) = if on_battery {
        (42, 600, 0.0)
    } else {
        (100, 3600, 230.4)
    };
    let vars: [(&str, Scalar); 11] = [
        ("battery.charge", Scalar::Int(charge)),
        ("battery.runtime", Scalar::Int(runtime)),
        ("input.voltage", Scalar::Float(volts)),
        ("ups.load", Scalar::Int(35)),
        ("ups.mfr", text("Fixture Power")),
        ("ups.model", text("Fixture 1500")),
        ("ups.serial", text("FX0000001")),
        ("device.mfr", text("Fixture Power")),
        ("device.model", text("Fixture 1500")),
        ("device.serial", text("FX0000001")),
        ("device.type", text("ups")),
    ];
    vars.into_iter()
        .map(|(k, v)| {
            (
                Arc::from(k),
                Value {
                    v,
                    unit: None,
                    provenance: Provenance::Measured,
                    source: "fixture".into(),
                    inputs: BTreeMap::new(),
                    ts: BootTime(Duration::from_millis(1)),
                },
            )
        })
        .collect()
}

fn view(name: &str, scene: Scene) -> DeviceView {
    let on_battery = scene.on_battery();
    let mut flags = StatusFlags::default();
    if on_battery {
        flags.insert(Flag::OnBattery);
        flags.insert(Flag::Discharging);
    } else {
        flags.insert(Flag::OnLine);
    }
    if scene == Scene::LowBatt {
        flags.insert(Flag::LowBattery);
    }
    DeviceView {
        name: name.into(),
        key: DeviceKey(format!("fixture:{name}")),
        lifecycle: scene.lifecycle(),
        snapshot: Some(Arc::new(CanonicalSnapshot {
            values: values(on_battery),
            status: Status {
                power: if on_battery {
                    Power::OnBattery
                } else {
                    Power::OnLine
                },
                flags,
                unknown: StatusFlags::default(),
            },
            read_at: BootTime(Duration::from_millis(1)),
        })),
        last_ok: Some(BootTime(Duration::from_millis(1))),
        profile: None,
    }
}

fn views(scene: Scene, two: bool) -> Vec<DeviceView> {
    let mut v = vec![view("ups", scene)];
    if two {
        v.push(view("ups2", Scene::Online));
    }
    v
}

/// What the policy says in a scene: `critical` holds `ups` critical and
/// armed (an outage would power the host off), `critical-dryrun` holds it
/// critical but not armed, `fsd` is a live commit.
fn policy(scene: Scene) -> PolicyState {
    let critical = matches!(scene, Scene::Critical | Scene::CriticalDryRun);
    let commit = (scene == Scene::Fsd).then(|| CommitRecord::Live {
        boot_id: "fixture".into(),
        reason: "fixture".into(),
        committed_at: Rfc3339("2026-12-10T10:00:00Z".into()),
        committed_boottime: None,
        hook_budget_ms: None,
        early_starts: 0,
        actions: BTreeMap::new(),
    });
    PolicyState {
        sources: vec![SourceState {
            name: "ups".into(),
            power_value: 1,
            critical,
            last_power: if scene.on_battery() {
                Power::OnBattery
            } else {
                Power::OnLine
            },
            on_battery_since: None,
            comms: if scene == Scene::Stale {
                Comms::Lost
            } else {
                Comms::Ok
            },
            inactive_thresholds: vec![],
            hold: None,
        }],
        min_supplies: 1,
        countdown: None,
        commit,
        actions: vec![],
        health: BTreeMap::new(),
        hooks: Vec::new(),
        armed: matches!(scene, Scene::Critical | Scene::Fsd),
    }
}

struct Args {
    password_file: String,
    port: u16,
    two: bool,
    hostsync: Option<u64>,
}

/// Prints each host sync notice with the time since the first one of a
/// commit, and the pretend power-off when all are done or time is up.
struct Printer {
    secs: u64,
    start: std::sync::Mutex<Option<std::time::Instant>>,
    timer: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl RequestPort for Printer {
    fn submit(&self, req: OutputRequest) -> Result<(), SubmitError> {
        let OutputRequest::ShutdownSeen {
            sync: PeerSync { waiting, seen },
            ..
        } = req
        else {
            return Ok(());
        };
        let mut start = self.start.lock().unwrap();
        let t0 = *start.get_or_insert_with(std::time::Instant::now);
        let ms = t0.elapsed().as_millis();
        eprintln!("hostsync waiting={waiting} seen={seen} after={ms}ms");
        let mut timer = self.timer.lock().unwrap();
        if seen >= waiting {
            if let Some(t) = timer.take() {
                t.abort();
            }
            eprintln!("hostsync done after {ms} ms");
            *start = None;
        } else if timer.is_none() {
            let secs = self.secs;
            *timer = Some(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(secs)).await;
                eprintln!("hostsync timeout after {secs} s");
            }));
        }
        Ok(())
    }
}

fn parse_args() -> Result<Args, String> {
    let mut password_file = None;
    let mut port = DEFAULT_PORT;
    let mut two = false;
    let mut hostsync = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--two" {
            two = true;
        } else if a == "--hostsync" {
            let v = args.next().unwrap_or_default();
            hostsync = Some(
                v.parse()
                    .map_err(|_| format!("--hostsync {v:?}: not a number of seconds"))?,
            );
        } else if password_file.is_none() {
            password_file = Some(a);
        } else {
            port = a.parse().map_err(|_| format!("{a:?} is not a port"))?;
        }
    }
    let password_file = password_file
        .ok_or("usage: nut-fixture <password-file> [PORT] [--two] [--hostsync SECS]".to_owned())?;
    if port == 3493 {
        return Err("refusing port 3493: that is the real NUT port".into());
    }
    Ok(Args {
        password_file,
        port,
        two,
        hostsync,
    })
}

fn die(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(2);
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args = parse_args().unwrap_or_else(|e| die(&e));
    let cfg = NutConfig {
        listen: std::net::SocketAddr::from(([127, 0, 0, 1], args.port)),
        allow: vec![],
        users: BTreeMap::from([("monuser".to_owned(), args.password_file)]),
        limits: Limits::default(),
        hostsync: Duration::from_secs(args.hostsync.unwrap_or(0)),
    };
    let (views_tx, views_rx) = watch::channel(views(Scene::Online, args.two));
    let (policy_tx, policy_rx) = watch::channel(policy(Scene::Online));
    let server = NutServer::new(cfg.clone(), views_rx)
        .unwrap_or_else(|e| die(&e))
        .with_policy(policy_rx.clone());
    let cancel = CancellationToken::new();
    if let Some(secs) = args.hostsync {
        tokio::spawn(host_sync(
            server.handle(),
            policy_rx,
            Arc::new(Printer {
                secs,
                start: std::sync::Mutex::default(),
                timer: std::sync::Mutex::default(),
            }),
            cancel.clone(),
        ));
    }
    let listener = bind(&cfg).await.unwrap_or_else(|e| die(&e));
    println!("listening {}", cfg.listen);
    let _ = std::io::stdout().flush();

    let stop = cancel.clone();
    let two = args.two;
    // Stdin is read on a plain thread: it blocks, and a send on a watch
    // channel never does.
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            let word = line.trim();
            if word == "quit" {
                println!("ok quit");
                break;
            }
            match Scene::parse(word) {
                Some(scene) => {
                    views_tx.send_replace(views(scene, two));
                    policy_tx.send_replace(policy(scene));
                    println!("ok {word}");
                    let _ = std::io::stdout().flush();
                }
                None if word.is_empty() => {}
                None => eprintln!("unknown {word}"),
            }
        }
        let _ = std::io::stdout().flush();
        stop.cancel();
    });
    server.run(listener, cancel).await;
}
