//! rupsd: one binary with subcommands (`daemon` runs the daemon).

mod cli;
mod commands;
mod control;
mod daemon;
mod events;
mod explain_cmd;
mod hook_scaffold;
mod hostenv;
mod manager;
mod worker;

use std::process::ExitCode;
use std::time::Duration;

use cli::Command;
use rupsd_driver_hid::discover::{NusbBus, UsbBus};
use rupsd_driver_hid::dump::{DumpOptions, DumpProfiles, HostSummary, dump, known_ups};

/// What `rupsd dump` writes as the node id: the fixture never carries the
/// hostname (it is shared in bug reports), the `node` setting is the
/// daemon's, and `dump` runs without a config.
const NODE_ID: &str = "node";

fn read_trim(path: &str) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
}

/// Generic host facts only: no hostname, paths, addresses or ids.
fn host_summary() -> HostSummary {
    let distro = std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|t| {
            t.lines().find_map(|l| {
                l.strip_prefix("ID=")
                    .map(|v| v.trim_matches('"').to_owned())
            })
        })
        .unwrap_or_else(|| "unknown".to_owned());
    HostSummary {
        kernel: read_trim("/proc/sys/kernel/osrelease").unwrap_or_else(|| "unknown".to_owned()),
        distro,
        rupsd_version: env!("CARGO_PKG_VERSION").to_owned(),
        node_id: NODE_ID.to_owned(),
    }
}

/// The daemon's profile db and pins for a standalone dump; a config that
/// does not load leaves the embedded profiles, said on stderr.
fn dump_profiles() -> Option<DumpProfiles> {
    match daemon::config::dump_profiles(&daemon::Paths::standard(None)) {
        Ok(p) => Some(p),
        Err(e) => {
            eprintln!("rupsd dump: {e}; picking from the embedded profiles");
            None
        }
    }
}

/// Run `rupsd dump` on `bus`; the fixture goes to `out` or stdout.
async fn run_dump<B: UsbBus>(
    bus: &B,
    port: Option<String>,
    out: Option<&str>,
    redact: bool,
    profiles: Option<DumpProfiles>,
) -> ExitCode {
    let opts = DumpOptions {
        port,
        redact,
        host: host_summary(),
        timeout: Duration::from_secs(3),
        pacing: Duration::from_millis(50),
        profiles,
    };
    let res = match dump(bus, &opts, known_ups).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("rupsd dump: {e}");
            return ExitCode::from(1);
        }
    };
    if let Some(w) = &res.warning {
        eprintln!("{w}");
    }
    match out {
        Some(path) => {
            if let Err(e) = std::fs::write(path, &res.text) {
                eprintln!("rupsd dump: cannot write {path}: {e}");
                return ExitCode::from(1);
            }
        }
        None => print!("{}", res.text),
    }
    ExitCode::SUCCESS
}

fn socket_path(arg: Option<String>) -> std::path::PathBuf {
    arg.unwrap_or_else(|| control::DEFAULT_SOCKET.to_owned())
        .into()
}

fn main() -> ExitCode {
    let cmd = match cli::parse(std::env::args().skip(1)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("rupsd: {e}\n\n{}", cli::USAGE);
            return ExitCode::from(2);
        }
    };
    match cmd {
        Command::Help => {
            print!("{}", cli::USAGE);
            ExitCode::SUCCESS
        }
        Command::Version => {
            println!("rupsd {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Command::Status {
            device,
            json,
            socket,
        } => control::client::status(&socket_path(socket), device.as_deref(), json),
        Command::Shutdown { reason, socket } => {
            control::client::shutdown(&socket_path(socket), reason.as_deref())
        }
        Command::Reload { socket } => control::client::reload(&socket_path(socket)),
        Command::HookTest { name, socket, yes } => {
            control::client::hook_test(&socket_path(socket), &name, yes)
        }
        Command::HookScaffold(a) => match hook_scaffold::run(&a) {
            Ok(text) => {
                print!("{text}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("rupsd hook scaffold: {e}");
                ExitCode::from(1)
            }
        },
        Command::ToDevice {
            device,
            command,
            socket,
        } => match command {
            Some(name) => control::client::command(&socket_path(socket), &device, &name),
            None => control::client::command_list(&socket_path(socket), &device),
        },
        Command::SourceForget { name, socket } => {
            control::client::source_forget(&socket_path(socket), &name)
        }
        Command::Daemon { config } => daemon::real::main(config.map(Into::into)),
        Command::Explain {
            config,
            fixture,
            device,
            key,
            json,
        } => {
            let read =
                |p: &str| std::fs::read_to_string(p).map_err(|e| format!("cannot read {p}: {e}"));
            let res = read(&config).and_then(|c| {
                let f = read(&fixture)?;
                explain_cmd::run(&c, &config, &f, device.as_deref(), key.as_deref(), json)
            });
            match res {
                Ok(text) => {
                    println!("{}", text.trim_end());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("rupsd explain: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Command::Dump {
            port,
            out,
            redact,
            socket,
        } => {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    eprintln!("rupsd: cannot start runtime: {e}");
                    return ExitCode::from(1);
                }
            };
            let sock = socket_path(socket);
            let direct = |port: Option<String>| {
                rt.block_on(run_dump(
                    &NusbBus,
                    port,
                    out.as_deref(),
                    redact,
                    dump_profiles(),
                ))
            };
            control::client::dump(
                &mut |op, args| control::client::call(&sock, op, args),
                port,
                out.as_deref(),
                redact,
                direct,
            )
        }
    }
}

mod state;

#[cfg(test)]
mod dump_tests {
    use super::*;
    use rupsd_driver_hid::fixture::HidFixture;
    use rupsd_driver_hid::sim::{Script, SimBus, SimDevice};

    #[tokio::test]
    async fn dump_writes_the_out_file_from_a_sim_bus() {
        let t = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/powerwalker/06da-ffff-vi-1200-shl/replay.dump"
        ))
        .unwrap();
        let bus = SimBus::new();
        bus.add(
            "1-5",
            SimDevice::new(HidFixture::parse(&t).unwrap(), Script::new()),
        );
        let path = std::env::temp_dir().join(format!("rupsd-dump-test-{}.txt", std::process::id()));
        let code = run_dump(&bus, None, path.to_str(), true, None).await;
        assert_eq!(code, ExitCode::SUCCESS);
        let out = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(HidFixture::parse(&out).is_ok());
        // Several or no devices: exit 1.
        let empty = SimBus::new();
        assert_eq!(
            run_dump(&empty, None, None, true, None).await,
            ExitCode::from(1)
        );
    }
}
