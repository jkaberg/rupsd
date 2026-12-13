//! CLI side of the control socket (blocking; the CLI has no runtime).

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use serde_json::{Value, json};

/// Why a call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// Could not reach the socket or the daemon.
    Io(std::io::ErrorKind, String),
    /// The daemon answered `ok: false`.
    Remote { code: String, msg: String },
    /// The answer made no sense.
    Protocol(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(_, m) | Self::Protocol(m) => f.write_str(m),
            Self::Remote { code, msg } => write!(f, "{msg} ({code})"),
        }
    }
}

/// Exit code of a failure.
pub fn exit_code(e: &ClientError) -> u8 {
    use std::io::ErrorKind::{ConnectionRefused, NotFound, PermissionDenied};
    match e {
        ClientError::Io(NotFound | ConnectionRefused, _) => 4,
        ClientError::Io(PermissionDenied, _) => 6,
        ClientError::Remote { code, msg } => match code.as_str() {
            "no_such_device" => 5,
            // `command`: the device could not take it.
            "device_offline" | "not_sent" => 7,
            // The write may have been applied (or the answer is late).
            "outcome_unknown" | "timeout" => 9,
            "not_permitted" => 6,
            "config_invalid" => 3,
            // `dump` of a device the worker cannot read.
            "internal" if msg.starts_with("device error") => 7,
            _ => 1,
        },
        ClientError::Io(..) | ClientError::Protocol(_) => 1,
    }
}

/// How long the CLI waits for the reply to `op`.
pub fn read_timeout(op: &str) -> Duration {
    // The server waits up to DUMP_TIMEOUT for the device worker.
    if op == "device_command" || op == "device_commands" {
        super::server::COMMAND_TIMEOUT + Duration::from_secs(5)
    } else if op == "dump" {
        super::server::DUMP_TIMEOUT + Duration::from_secs(5)
    } else if op == "hook_test" {
        super::server::HOOK_TEST_TIMEOUT + Duration::from_secs(5)
    } else {
        Duration::from_secs(5)
    }
}

/// Send one request and return its `result`.
pub fn call(socket: &Path, op: &str, args: Value) -> Result<Value, ClientError> {
    call_with_timeout(socket, op, args, read_timeout(op))
}

/// [`call`] with its own reply timeout.
pub fn call_with_timeout(
    socket: &Path,
    op: &str,
    args: Value,
    timeout: Duration,
) -> Result<Value, ClientError> {
    let io = |what: &str, e: std::io::Error| {
        ClientError::Io(e.kind(), format!("{what} {}: {e}", socket.display()))
    };
    let mut stream = UnixStream::connect(socket).map_err(|e| io("cannot connect to", e))?;
    stream
        .set_read_timeout(Some(timeout))
        .and_then(|()| stream.set_write_timeout(Some(Duration::from_secs(5))))
        .map_err(|e| io("cannot configure", e))?;
    let req = json!({"v": super::VERSION, "id": "1", "op": op, "args": args});
    let mut line = req.to_string();
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .map_err(|e| io("cannot write to", e))?;
    let mut reply = String::new();
    BufReader::new(&stream)
        .read_line(&mut reply)
        .map_err(|e| io("cannot read from", e))?;
    let v: Value = serde_json::from_str(&reply)
        .map_err(|e| ClientError::Protocol(format!("unreadable reply: {e}")))?;
    if v["ok"] == json!(true) {
        return Ok(v["result"].clone());
    }
    match (v["error"]["code"].as_str(), v["error"]["msg"].as_str()) {
        (Some(code), msg) => Err(ClientError::Remote {
            code: code.to_owned(),
            msg: msg.unwrap_or_default().to_owned(),
        }),
        _ => Err(ClientError::Protocol(
            "reply is neither ok nor an error".into(),
        )),
    }
}

fn text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "-".to_owned(),
        other => other.to_string(),
    }
}

/// Human text for a `status` result.
pub fn render_status(result: &Value) -> String {
    let mut out = String::new();
    for d in result["devices"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "device {}: {}\n",
            text(&d["name"]),
            text(&d["lifecycle"])
        ));
    }
    let p = &result["policy"];
    out.push_str(&format!("min_supplies: {}\n", text(&p["min_supplies"])));
    for s in p["sources"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "source {}: power_value {}, critical {}, power {}\n",
            text(&s["name"]),
            text(&s["power_value"]),
            text(&s["critical"]),
            text(&s["last_power"]),
        ));
    }
    if !p["countdown"].is_null() {
        out.push_str(&format!(
            "countdown: {} (ends at {})\n",
            text(&p["countdown"]["reason"]),
            text(&p["countdown"]["ends_at"]),
        ));
    }
    // Host sync during a live commit.
    for a in p["actions"].as_array().into_iter().flatten() {
        if a["name"] == "hostsync" {
            out.push_str(&format!("host sync: {}\n", text(&a["check"]["detail"])));
        }
    }
    if let Some(h) = p["health"].as_object() {
        for (k, v) in h {
            out.push_str(&format!("health {k}: {}\n", text(v)));
        }
    }
    for h in p["hooks"].as_array().into_iter().flatten() {
        out.push_str(&render_hook(h));
    }
    out
}

/// One line per hook: what it is, its check, its last run.
fn render_hook(h: &Value) -> String {
    let off = if h["enabled"] == json!(false) {
        ", disabled"
    } else {
        ""
    };
    let mut line = format!(
        "hook {} ({}, {} {}{off}): check {}; ",
        text(&h["name"]),
        text(&h["trigger"]),
        text(&h["backend"]),
        text(&h["target"]),
        text(&h["check"]),
    );
    let r = &h["last_run"];
    if r.is_null() {
        line.push_str("not run yet");
    } else {
        line.push_str(&format!(
            "last run {} at {}, {} ms",
            text(&r["result"]),
            text(&r["at"]),
            text(&r["duration_ms"]),
        ));
        for (k, label) in [
            ("exit", "exit"),
            ("http_status", "HTTP status"),
            ("unit_result", "unit result"),
        ] {
            if !r[k].is_null() {
                line.push_str(&format!(", {label} {}", text(&r[k])));
            }
        }
    }
    line.push('\n');
    line
}

fn finish(what: &str, r: Result<Value, ClientError>, on_ok: impl FnOnce(&Value)) -> ExitCode {
    match r {
        Ok(v) => {
            on_ok(&v);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("rupsd {what}: {e}");
            ExitCode::from(exit_code(&e))
        }
    }
}

pub fn status(socket: &Path, device: Option<&str>, json: bool) -> ExitCode {
    let args = device.map_or_else(|| json!({}), |d| json!({"device": d}));
    finish("status", call(socket, "status", args), |v| {
        if json {
            println!("{v}");
        } else {
            print!("{}", render_status(v));
        }
    })
}

fn render_reload(r: &Value) -> String {
    let list = |k: &str| -> Vec<String> {
        r[k].as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    let (applied, restart) = (list("applied"), list("restart_needed"));
    let mut out = String::new();
    if !applied.is_empty() {
        out.push_str(&format!("applied: {}\n", applied.join(", ")));
    }
    if !restart.is_empty() {
        out.push_str(&format!("restart needed: {}\n", restart.join(", ")));
    }
    let keep: Vec<String> = r["profiles"]["joined_keep"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if r["profiles"]["changed"] == json!(true) {
        out.push_str("profiles reloaded: used for devices identified from now on");
        if !keep.is_empty() {
            out.push_str(&format!(
                "; {} keep theirs until they reconnect",
                keep.join(", ")
            ));
        }
        out.push('\n');
    }
    if out.is_empty() {
        out.push_str("reloaded, nothing changed\n");
    }
    out
}

pub fn reload(socket: &Path) -> ExitCode {
    finish("reload", call(socket, "reload", json!({})), |v| {
        print!("{}", render_reload(v));
    })
}

fn render_hook_test(r: &Value) -> String {
    let mut out = format!(
        "hook {} (trigger {}): {}",
        r["hook"].as_str().unwrap_or("?"),
        r["trigger"].as_str().unwrap_or("?"),
        r["result"].as_str().unwrap_or("?")
    );
    match (r["exit"].as_i64(), r["http_status"].as_u64()) {
        (Some(c), _) => out.push_str(&format!(", exit {c}")),
        (None, Some(s)) => out.push_str(&format!(", HTTP status {s}")),
        (None, None) => out.push_str(", no exit status"),
    }
    out.push_str(&format!(
        ", {} ms\n",
        r["duration_ms"].as_u64().unwrap_or(0)
    ));
    if let Some(n) = r["note"].as_str() {
        out.push_str(&format!("note: {n}\n"));
    }
    for k in ["stdout", "stderr"] {
        let t = r[k].as_str().unwrap_or("");
        if !t.is_empty() {
            out.push_str(&format!("--- {k} ---\n{t}"));
            if !t.ends_with('\n') {
                out.push('\n');
            }
        }
    }
    if r["truncated"] == json!(true) {
        out.push_str("(output cut at 16 KiB)\n");
    }
    out
}

/// Runs the hook for real (`RUPSD_TEST=1`); exit 1 when it did not end `ok`.
pub fn hook_test(socket: &Path, name: &str, yes: bool) -> ExitCode {
    let args = if yes {
        json!({"name": name, "yes": true})
    } else {
        json!({"name": name})
    };
    match call(socket, "hook_test", args) {
        Ok(v) => {
            print!("{}", render_hook_test(&v));
            if v["result"] == json!("ok") {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Err(e) => {
            eprintln!("rupsd hook test: {e}");
            ExitCode::from(exit_code(&e))
        }
    }
}

pub fn shutdown(socket: &Path, reason: Option<&str>) -> ExitCode {
    let args = reason.map_or_else(|| json!({}), |r| json!({"reason": r}));
    finish("shutdown", call(socket, "shutdown", args), |_| {
        println!("shutdown requested");
    })
}

pub fn source_forget(socket: &Path, name: &str) -> ExitCode {
    finish(
        "source forget",
        call(socket, "source_forget", json!({"name": name})),
        |_| println!("forgot {name}"),
    )
}

/// `rupsd command <device> <name>`: the line it prints.
fn run_command(call: Call<'_>, device: &str, name: &str) -> Result<String, ClientError> {
    call("device_command", json!({"device": device, "command": name}))?;
    Ok(format!("{device}: {name} done\n"))
}

/// Text for a `device_commands` result: each command with its state.
fn render_commands(r: &Value) -> String {
    let device = r["device"].as_str().unwrap_or("-");
    let rows: Vec<(&str, &str)> = r["commands"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| Some((c["name"].as_str()?, c["state"].as_str()?)))
        .collect();
    let width = rows.iter().map(|(n, _)| n.len()).max().unwrap_or(0);
    let mut out = format!("{device}:\n");
    for (name, state) in &rows {
        let what = match *state {
            "allowed" => "allowed",
            "not_offered" => "not offered",
            other => other,
        };
        out.push_str(&format!("  {name:<width$}  {what}\n"));
    }
    out
}

/// `rupsd command <device> --list`: the text it prints.
fn list_commands(call: Call<'_>, device: &str) -> Result<String, ClientError> {
    let r = call("device_commands", json!({"device": device}))?;
    Ok(render_commands(&r))
}

pub fn command(socket: &Path, device: &str, name: &str) -> ExitCode {
    let mut c = |op: &str, args: Value| call(socket, op, args);
    finish_text("command", run_command(&mut c, device, name))
}

pub fn command_list(socket: &Path, device: &str) -> ExitCode {
    let mut c = |op: &str, args: Value| call(socket, op, args);
    finish_text("command", list_commands(&mut c, device))
}

fn finish_text(what: &str, r: Result<String, ClientError>) -> ExitCode {
    match r {
        Ok(t) => {
            print!("{t}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("rupsd {what}: {e}");
            ExitCode::from(exit_code(&e))
        }
    }
}

/// The USB port a device key names (`hid:06da:ffff@1-5` is on `1-5`).
fn port_of(key: &str) -> Option<&str> {
    key.rsplit_once('@').map(|(_, p)| p)
}

fn remote(code: &str, msg: String) -> ClientError {
    ClientError::Remote {
        code: code.to_owned(),
        msg,
    }
}

type Call<'a> = &'a mut dyn FnMut(&str, Value) -> Result<Value, ClientError>;

/// The daemon's name for the device `rupsd dump` means: on `port`, or the
/// only one. `None` when no daemon runs.
fn daemon_device(call: Call<'_>, port: Option<&str>) -> Result<Option<String>, ClientError> {
    let status = match call("status", json!({})) {
        Ok(v) => v,
        Err(e) if exit_code(&e) == 4 => return Ok(None),
        Err(e) => return Err(e),
    };
    let devices: Vec<(&str, &str)> = status["devices"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| Some((d["name"].as_str()?, d["key"].as_str().unwrap_or(""))))
        .collect();
    let name = match (port, devices.as_slice()) {
        (Some(p), all) => {
            let on: Vec<_> = all.iter().filter(|(_, k)| port_of(k) == Some(p)).collect();
            match on.as_slice() {
                [(n, _)] => (*n).to_owned(),
                _ => return Err(remote("no_such_device", format!("no device on port {p}"))),
            }
        }
        (None, [(n, _)]) => (*n).to_owned(),
        (None, []) => return Err(remote("no_such_device", "the daemon has no device".into())),
        (None, many) => {
            let ports: Vec<_> = many.iter().filter_map(|(_, k)| port_of(k)).collect();
            return Err(remote(
                "bad_request",
                format!(
                    "several devices, pick one with --port: {}",
                    ports.join(", ")
                ),
            ));
        }
    };
    Ok(Some(name))
}

fn daemon_fixture(call: Call<'_>, name: &str) -> Result<String, ClientError> {
    let result = call("dump", json!({"device": name}))?;
    result["fixture"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| ClientError::Protocol("the dump has no fixture text".into()))
}

/// What `rupsd dump` gets from the daemon: `Some(fixture text)`, or `None`
/// when no daemon runs (the caller reads the device itself). Any other
/// failure is final: a daemon that holds the device makes a direct read
/// fail anyway.
#[cfg(test)]
fn dump_via_daemon(call: Call<'_>, port: Option<&str>) -> Result<Option<String>, ClientError> {
    match daemon_device(call, port)? {
        Some(name) => daemon_fixture(call, &name).map(Some),
        None => Ok(None),
    }
}

/// `rupsd dump`: through the daemon when its socket answers, else
/// `direct(port)` reads the device. The daemon's dump is always redacted,
/// so `--no-redact` needs the daemon stopped.
pub fn dump(
    call: Call<'_>,
    port: Option<String>,
    out: Option<&str>,
    redact: bool,
    direct: impl FnOnce(Option<String>) -> ExitCode,
) -> ExitCode {
    let fail = |e: ClientError| {
        eprintln!("rupsd dump: {e}");
        ExitCode::from(exit_code(&e))
    };
    let name = match daemon_device(call, port.as_deref()) {
        Ok(Some(n)) => n,
        Ok(None) => return direct(port),
        Err(e) => return fail(e),
    };
    if !redact {
        eprintln!(
            "rupsd dump: the daemon holds the device and its dump is always redacted; \
             stop the daemon to use --no-redact"
        );
        return ExitCode::from(2);
    }
    let text = match daemon_fixture(call, &name) {
        Ok(t) => t,
        Err(e) => return fail(e),
    };
    match out {
        Some(path) => {
            if let Err(e) = std::fs::write(path, &text) {
                eprintln!("rupsd dump: cannot write {path}: {e}");
                return ExitCode::from(1);
            }
        }
        None => print!("{text}"),
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::super::server::{ControlSocket, Shared};
    use super::super::testutil::Dir;
    use super::super::{ErrorCode, H8Request, Refusal};
    use super::*;
    use rupsd_policy::{Engine, PolicyConfig};
    use rupsd_types::device::{DeviceKey, LifecycleState};
    use rupsd_types::snapshot::DeviceView;
    use serde_json::json;
    use std::io::ErrorKind;
    use tokio::sync::{mpsc, watch};

    fn remote(code: &str) -> ClientError {
        ClientError::Remote {
            code: code.into(),
            msg: "m".into(),
        }
    }

    #[test]
    fn exit_codes_are_stable() {
        let io = |k| ClientError::Io(k, "m".into());
        assert_eq!(exit_code(&io(ErrorKind::NotFound)), 4);
        assert_eq!(exit_code(&io(ErrorKind::ConnectionRefused)), 4);
        assert_eq!(exit_code(&io(ErrorKind::PermissionDenied)), 6);
        assert_eq!(exit_code(&io(ErrorKind::TimedOut)), 1);
        assert_eq!(exit_code(&remote("no_such_device")), 5);
        assert_eq!(exit_code(&remote("not_permitted")), 6);
        assert_eq!(exit_code(&remote("config_invalid")), 3);
        assert_eq!(exit_code(&remote("busy")), 1);
        assert_eq!(exit_code(&remote("internal")), 1);
        assert_eq!(exit_code(&ClientError::Protocol("x".into())), 1);
    }

    #[test]
    fn a_refused_command_exits_with_its_own_code() {
        for code in ["device_offline", "not_sent"] {
            assert_eq!(exit_code(&remote(code)), 7, "{code}");
        }
        // It may have been applied: its own code, apart from "not sent".
        for code in ["outcome_unknown", "timeout"] {
            assert_eq!(exit_code(&remote(code)), 9, "{code}");
        }
        for code in ["unknown_command", "not_offered", "busy", "on_battery"] {
            assert_eq!(exit_code(&remote(code)), 1, "{code}");
        }
        assert_eq!(exit_code(&remote("no_such_device")), 5);
    }

    #[test]
    fn a_command_waits_as_long_as_the_server_does() {
        assert!(read_timeout("device_command") > super::super::server::COMMAND_TIMEOUT);
        assert!(read_timeout("device_commands") > super::super::server::COMMAND_TIMEOUT);
    }

    #[test]
    fn a_command_is_sent_with_its_device_and_name() {
        let mut log = Vec::new();
        let mut call = |op: &str, args: Value| {
            log.push((op.to_owned(), args));
            Ok(json!({"device": "ups", "command": "beeper.mute", "result": "ok"}))
        };
        let t = run_command(&mut call, "ups", "beeper.mute").unwrap();
        assert_eq!(t, "ups: beeper.mute done\n");
        assert_eq!(
            log,
            [(
                "device_command".to_owned(),
                json!({"device": "ups", "command": "beeper.mute"})
            )]
        );
    }

    #[test]
    fn a_refusal_is_the_error_with_its_reason() {
        let mut call = |_: &str, _: Value| {
            Err(ClientError::Remote {
                code: "not_offered".into(),
                msg: "this device does not offer beeper.mute".into(),
            })
        };
        let e = run_command(&mut call, "ups", "beeper.mute").unwrap_err();
        assert_eq!(
            e.to_string(),
            "this device does not offer beeper.mute (not_offered)"
        );
        assert_eq!(exit_code(&e), 1);
    }

    #[test]
    fn the_list_shows_each_command_with_its_state() {
        let r = json!({"device": "ups", "commands": [
            {"name": "beeper.enable", "state": "allowed"},
            {"name": "test.battery.stop", "state": "not_offered"}]});
        let mut call = |op: &str, args: Value| {
            assert_eq!((op, args), ("device_commands", json!({"device": "ups"})));
            Ok(r.clone())
        };
        let t = list_commands(&mut call, "ups").unwrap();
        let lines: Vec<_> = t.lines().collect();
        assert_eq!(lines[0], "ups:");
        let row = |n: &str| lines.iter().find(|l| l.contains(n)).copied().unwrap();
        assert!(row("beeper.enable").ends_with("allowed"), "{t}");
        assert!(row("test.battery.stop").ends_with("not offered"), "{t}");
        assert!(!t.contains("devices.ups.commands"), "{t}");
    }

    #[test]
    fn a_missing_socket_is_a_dead_daemon() {
        let dir = Dir::new("cli-missing");
        let e = call(&dir.sock(), "status", json!({})).unwrap_err();
        assert_eq!(exit_code(&e), 4, "{e:?}");
    }

    #[test]
    fn status_text_names_sources() {
        let r = json!({"devices": [{"name": "a", "lifecycle": "Online"}],
            "policy": {"min_supplies": 1, "sources": [{"name": "a", "power_value": 1,
            "critical": false, "last_power": "on_line"}], "health": {}}});
        let t = render_status(&r);
        assert!(t.contains('a') && t.contains("min_supplies"), "{t}");
        assert!(!t.contains("host sync"), "{t}");
    }

    #[test]
    fn status_text_shows_host_sync_during_a_live_commit() {
        let r = json!({"devices": [], "policy": {"min_supplies": 1, "sources": [],
            "actions": [{"name": "hostsync", "stage": "pre_shutdown", "enabled": true,
            "check": {"ok": false, "detail": "waiting for 2 NUT clients to read FSD; 1 has read it or left",
            "checked_at": "2026-12-10T10:00:00Z"}}], "health": {}}});
        let t = render_status(&r);
        assert!(
            t.contains("host sync: waiting for 2 NUT clients to read FSD; 1 has read it or left\n"),
            "{t}"
        );
    }

    #[test]
    fn status_text_lists_the_hooks_with_check_and_last_run() {
        let r = json!({"devices": [], "policy": {"min_supplies": 1, "sources": [], "health": {},
        "hooks": [
          {"name": "stop-vms", "trigger": "shutdown", "backend": "unit",
           "target": "rupsd-stop-vms.service", "enabled": true,
           "check": "polkit refused; until a run succeeds",
           "last_run": {"result": "failed", "at": "2026-12-10T10:00:00Z",
             "duration_ms": 1200, "unit_result": "failed"}},
          {"name": "tell-me", "trigger": "on_battery", "backend": "http",
           "target": "https://ntfy.example/...", "enabled": false,
           "check": "disabled", "last_run": null},
          {"name": "log-it", "trigger": "on_line", "backend": "command",
           "target": "/etc/rupsd/hooks/log", "enabled": true, "check": "ok",
           "last_run": {"result": "ok", "at": "2026-12-10T10:01:00Z",
             "duration_ms": 31, "exit": 0}},
          {"name": "ping", "trigger": "on_line", "backend": "http",
           "target": "https://hc.example/...", "enabled": true, "check": "ok",
           "last_run": {"result": "ok", "at": "2026-12-10T10:02:00Z",
             "duration_ms": 80, "http_status": 200}}
        ]}});
        let t = render_status(&r);
        for want in [
            "hook stop-vms (shutdown, unit rupsd-stop-vms.service): check polkit refused; until a run succeeds; last run failed at 2026-12-10T10:00:00Z, 1200 ms, unit result failed\n",
            "hook tell-me (on_battery, http https://ntfy.example/..., disabled): check disabled; not run yet\n",
            "hook log-it (on_line, command /etc/rupsd/hooks/log): check ok; last run ok at 2026-12-10T10:01:00Z, 31 ms, exit 0\n",
            "hook ping (on_line, http https://hc.example/...): check ok; last run ok at 2026-12-10T10:02:00Z, 80 ms, HTTP status 200\n",
        ] {
            assert!(t.contains(want), "{want} not in {t}");
        }
    }

    #[test]
    fn hook_test_text_has_result_exit_duration_and_output() {
        let t = render_hook_test(
            &json!({"hook": "h", "trigger": "on_line", "result": "failed",
            "exit": 2, "duration_ms": 31, "stdout": "out\n", "stderr": "err", "truncated": false}),
        );
        assert!(
            t.starts_with("hook h (trigger on_line): failed, exit 2, 31 ms\n"),
            "{t}"
        );
        assert!(
            t.contains("--- stdout ---\nout\n") && t.contains("--- stderr ---\nerr\n"),
            "{t}"
        );
        let t = render_hook_test(
            &json!({"hook": "h", "trigger": "on_line", "result": "timeout",
            "duration_ms": 1000, "stdout": "", "stderr": "", "truncated": true}),
        );
        assert!(
            t.contains("no exit status") && t.contains("16 KiB") && !t.contains("---"),
            "{t}"
        );
    }

    #[test]
    fn hook_test_text_shows_the_http_status_of_a_url_hook() {
        let t = render_hook_test(
            &json!({"hook": "h", "trigger": "on_line", "result": "failed",
            "http_status": 503, "duration_ms": 12, "stdout": "", "stderr": "", "truncated": false}),
        );
        assert!(
            t.starts_with("hook h (trigger on_line): failed, HTTP status 503, 12 ms\n"),
            "{t}"
        );
    }

    #[test]
    fn reload_text_lists_applied_and_restart_needed() {
        let r = json!({"applied": ["policy.charge_low"],
            "restart_needed": ["outputs.mqtt.host"],
            "profiles": {"changed": true, "joined_keep": ["ups"]}});
        let t = render_reload(&r);
        assert!(t.contains("applied: policy.charge_low"), "{t}");
        assert!(t.contains("restart needed: outputs.mqtt.host"), "{t}");
        assert!(t.contains("ups"), "{t}");
        let none = render_reload(&json!({"applied": [], "restart_needed": [],
            "profiles": {"changed": false, "joined_keep": []}}));
        assert!(none.contains("nothing changed"), "{none}");
    }

    #[tokio::test]
    async fn client_talks_to_a_server_in_a_temp_dir() {
        let dir = Dir::new("cli-e2e");
        let view = DeviceView {
            name: "a".into(),
            key: DeviceKey("k".into()),
            lifecycle: LifecycleState::Online,
            snapshot: None,
            last_ok: None,
            profile: None,
        };
        let (dtx, devices) = watch::channel(vec![view]);
        let (ptx, policy) = watch::channel(Engine::new(PolicyConfig::default()).policy_state());
        let (tx, mut rx) = mpsc::channel(4);
        let sock = ControlSocket::bind(&dir.sock(), Shared::new(devices, policy, tx)).unwrap();
        let server = tokio::spawn(sock.serve());
        tokio::spawn(async move {
            while let Some(r) = rx.recv().await {
                match r {
                    H8Request::SourceForget { reply, .. } => {
                        let _ = reply.send(Err(Refusal {
                            code: ErrorCode::NotPermitted,
                            msg: "configured".into(),
                        }));
                    }
                    H8Request::Shutdown { reply, .. } => {
                        let _ = reply.send(Ok(()));
                    }
                }
            }
        });
        let path = dir.sock();
        let (st, bad, forget, down) = tokio::task::spawn_blocking(move || {
            (
                call(&path, "status", json!({"device": "a"})),
                status(&path, Some("zz"), true),
                source_forget(&path, "srv"),
                shutdown(&path, Some("t")),
            )
        })
        .await
        .unwrap();
        assert_eq!(st.unwrap()["devices"][0]["name"], json!("a"));
        assert_eq!(bad, ExitCode::from(5));
        assert_eq!(forget, ExitCode::from(6));
        assert_eq!(down, ExitCode::SUCCESS);
        drop((dtx, ptx));
        server.abort();
    }
}

#[cfg(test)]
mod dump_tests {
    use super::*;
    use std::io::ErrorKind;

    fn gone() -> ClientError {
        ClientError::Io(ErrorKind::NotFound, "no socket".into())
    }

    fn status(devs: &[(&str, &str)]) -> Value {
        let list: Vec<_> = devs
            .iter()
            .map(|(n, k)| json!({"name": n, "key": k, "lifecycle": "online"}))
            .collect();
        json!({"devices": list, "policy": {}})
    }

    /// A daemon that answers `status` with `devs` and `dump` with a text
    /// naming the device it was asked for; every request is logged.
    fn daemon<'a>(
        devs: &'a [(&'a str, &'a str)],
        log: &'a mut Vec<(String, Value)>,
    ) -> impl FnMut(&str, Value) -> Result<Value, ClientError> + 'a {
        move |op, args| {
            log.push((op.to_owned(), args.clone()));
            match op {
                "status" => Ok(status(devs)),
                "dump" => Ok(json!({"fixture": format!("fixture of {}", args["device"])})),
                _ => panic!("unexpected op {op}"),
            }
        }
    }

    const A: (&str, &str) = ("ups_a", "hid:06da:ffff@1-4");
    const B: (&str, &str) = ("ups_b", "hid:06da:ffff@1-5");

    #[test]
    fn no_daemon_means_read_the_device_directly() {
        for kind in [ErrorKind::NotFound, ErrorKind::ConnectionRefused] {
            let mut call = |_: &str, _: Value| Err(ClientError::Io(kind, "x".into()));
            assert_eq!(dump_via_daemon(&mut call, None), Ok(None));
        }
    }

    #[test]
    fn the_only_device_is_dumped_without_a_port() {
        let mut log = Vec::new();
        let devs = [A];
        let got = dump_via_daemon(&mut daemon(&devs, &mut log), None);
        assert_eq!(got, Ok(Some("fixture of \"ups_a\"".into())));
        assert_eq!(log[1], ("dump".to_owned(), json!({"device": "ups_a"})));
    }

    #[test]
    fn a_port_picks_the_device_on_it() {
        let mut log = Vec::new();
        let devs = [A, B];
        let got = dump_via_daemon(&mut daemon(&devs, &mut log), Some("1-5"));
        assert_eq!(got, Ok(Some("fixture of \"ups_b\"".into())));
    }

    #[test]
    fn a_port_with_no_device_is_no_such_device() {
        let mut log = Vec::new();
        let devs = [A];
        let e = dump_via_daemon(&mut daemon(&devs, &mut log), Some("9-9")).unwrap_err();
        assert_eq!(exit_code(&e), 5, "{e:?}");
        assert_eq!(log.len(), 1, "no dump was asked for");
        let e = dump_via_daemon(&mut daemon(&[], &mut Vec::new()), None).unwrap_err();
        assert_eq!(exit_code(&e), 5, "{e:?}");
    }

    #[test]
    fn several_devices_without_a_port_ask_for_one() {
        let devs = [A, B];
        let e = dump_via_daemon(&mut daemon(&devs, &mut Vec::new()), None).unwrap_err();
        let msg = e.to_string();
        assert!(
            msg.contains("--port") && msg.contains("1-4") && msg.contains("1-5"),
            "{msg}"
        );
        assert_eq!(exit_code(&e), 1);
    }

    #[test]
    fn the_daemons_refusals_pass_through_and_do_not_fall_back() {
        let mut call = |op: &str, _: Value| match op {
            "status" => Ok(status(&[A])),
            _ => Err(ClientError::Remote {
                code: "busy".into(),
                msg: "a dump of ups_a is already running".into(),
            }),
        };
        let e = dump_via_daemon(&mut call, None).unwrap_err();
        assert!(matches!(e, ClientError::Remote { ref code, .. } if code == "busy"));
        let mut denied =
            |_: &str, _: Value| Err(ClientError::Io(ErrorKind::PermissionDenied, "x".into()));
        let e = dump_via_daemon(&mut denied, None).unwrap_err();
        assert_eq!(exit_code(&e), 6);
    }

    #[test]
    fn an_answer_without_a_fixture_is_a_protocol_error() {
        let mut call = |op: &str, _: Value| match op {
            "status" => Ok(status(&[A])),
            _ => Ok(json!({})),
        };
        let e = dump_via_daemon(&mut call, None).unwrap_err();
        assert!(matches!(e, ClientError::Protocol(_)), "{e:?}");
    }

    fn tmp(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("rupsd-dumpcmd-{}-{tag}", std::process::id()))
    }

    #[test]
    fn the_daemons_text_goes_to_the_out_file_and_the_device_is_left_alone() {
        let path = tmp("out");
        let mut log = Vec::new();
        let devs = [A];
        let code = dump(
            &mut daemon(&devs, &mut log),
            None,
            path.to_str(),
            true,
            |_| panic!("the device must not be read directly"),
        );
        assert_eq!(code, ExitCode::SUCCESS);
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(text, "fixture of \"ups_a\"");
    }

    #[test]
    fn no_daemon_runs_the_direct_read_with_the_port() {
        let mut call = |_: &str, _: Value| Err(gone());
        let mut got = None;
        let code = dump(&mut call, Some("1-5".into()), None, true, |p| {
            got = Some(p);
            ExitCode::from(7)
        });
        assert_eq!(code, ExitCode::from(7));
        assert_eq!(got, Some(Some("1-5".to_owned())));
    }

    #[test]
    fn no_redact_is_refused_while_the_daemon_runs() {
        let mut log = Vec::new();
        let devs = [A];
        let code = dump(&mut daemon(&devs, &mut log), None, None, false, |_| {
            panic!("the device is busy")
        });
        assert_eq!(code, ExitCode::from(2));
        assert!(log.iter().all(|(op, _)| op != "dump"), "{log:?}");
    }

    #[test]
    fn a_daemon_error_sets_the_exit_code() {
        let mut call = |op: &str, _: Value| match op {
            "status" => Ok(status(&[A])),
            _ => Err(ClientError::Remote {
                code: "internal".into(),
                msg: "device error: the device is recovering, not readable".into(),
            }),
        };
        let code = dump(&mut call, None, None, true, |_| panic!("no direct read"));
        assert_eq!(code, ExitCode::from(7));
    }
}

#[cfg(test)]
mod timeout_tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn dump_waits_longer_than_the_server_does() {
        assert!(read_timeout("dump") > super::super::server::DUMP_TIMEOUT);
        assert_eq!(read_timeout("status"), Duration::from_secs(5));
        assert_eq!(read_timeout("shutdown"), Duration::from_secs(5));
    }

    /// A server that answers `delay` after the request.
    fn slow_server(tag: &str, delay: Duration) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("rupsd-slow-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.sock");
        let l = UnixListener::bind(&path).unwrap();
        std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&c).read_line(&mut line).unwrap();
            std::thread::sleep(delay);
            let _ = c.write_all(b"{\"v\":1,\"id\":\"1\",\"ok\":true,\"result\":{\"x\":1}}\n");
        });
        path
    }

    #[test]
    fn a_slow_honest_reply_is_taken_within_the_timeout() {
        let p = slow_server("ok", Duration::from_millis(300));
        let r = call_with_timeout(&p, "dump", json!({}), Duration::from_secs(5)).unwrap();
        assert_eq!(r["x"], json!(1));
        std::fs::remove_dir_all(p.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_reply_past_the_timeout_is_an_error() {
        let p = slow_server("late", Duration::from_millis(600));
        let e = call_with_timeout(&p, "dump", json!({}), Duration::from_millis(100)).unwrap_err();
        assert!(matches!(e, ClientError::Io(..)), "{e:?}");
        std::fs::remove_dir_all(p.parent().unwrap()).unwrap();
    }
}
