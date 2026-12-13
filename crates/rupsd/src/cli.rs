//! Minimal hand-rolled subcommand parser (no CLI library).

/// What the command line asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Help,
    Version,
    Dump {
        port: Option<String>,
        out: Option<String>,
        redact: bool,
        socket: Option<String>,
    },
    /// Offline: explain the effective settings of a config + fixture.
    Explain {
        config: String,
        fixture: String,
        device: Option<String>,
        key: Option<String>,
        json: bool,
    },
    /// Ask the daemon for its state.
    Status {
        device: Option<String>,
        json: bool,
        socket: Option<String>,
    },
    /// Forced shutdown through the daemon (`--yes` was given).
    Shutdown {
        reason: Option<String>,
        socket: Option<String>,
    },
    /// Reread the config through the daemon.
    Reload {
        socket: Option<String>,
    },
    /// Run one hook through the daemon.
    HookTest {
        name: String,
        socket: Option<String>,
        /// A staged hook really runs; this is the operator's word on it.
        yes: bool,
    },
    /// Print the unit file, polkit rule and config of a `unit` hook.
    HookScaffold(crate::hook_scaffold::Args),
    /// Forget an unconfigured source.
    SourceForget {
        name: String,
        socket: Option<String>,
    },
    /// Run one device command through the daemon, or list them.
    ToDevice {
        device: String,
        /// `None` lists the commands.
        command: Option<String>,
        socket: Option<String>,
    },
    /// Run the daemon (rupsd).
    Daemon {
        config: Option<String>,
    },
}

pub const USAGE: &str = "usage: rupsd <command>\n\
\n\
commands:\n  \
dump [--port <1-5>] [--out <file>] [--no-redact]   write a device fixture (through the daemon when it runs)\n  \
explain --config <rupsd.yaml> --fixture <dump> [--device <name>] [--key <k>] [--json]\n  \
                                                    explain effective settings offline\n  \
status [--device <name>] [--json]                  show devices and policy state\n  \
shutdown --yes [--reason <text>]                    force a host shutdown (powers off when actions are on)\n  \
reload                                              reread rupsd.yaml and profiles (also SIGHUP)\n  \
hook test <name>                                    run a hook once with a synthetic event\n  \
hook scaffold <name> [--config <dir>] [--unit <u>] [--timeout <d>] [--user <u>]\n  \
                                                    print the unit file, polkit rule and config of a unit hook\n  \
source forget <name>                                forget an unconfigured UPS\n  \
command <device> <name> | --list                    run a device command (beeper, battery self-test)\n  \
daemon [--config <dir>]                            run the daemon (default config /etc/rupsd)\n\
\n\
status, dump, shutdown, reload, command, hook test and source forget take --socket <path> (default /run/rupsd/rupsd.sock).\n\
\n\
options:\n  \
--help      show this text\n  \
--version   show the version\n";

/// Parse `args` (without the program name). `Err` is a usage error.
pub fn parse<I, S>(args: I) -> Result<Command, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let args: Vec<String> = args.into_iter().map(|s| s.as_ref().to_owned()).collect();
    let mut it = args.iter().map(String::as_str);
    let no_more = |it: &mut dyn Iterator<Item = &str>, c: Command| match it.next() {
        None => Ok(c),
        Some(x) => Err(format!("unexpected argument {x}")),
    };
    match it.next() {
        None => Err("missing command".to_owned()),
        Some("--help" | "-h" | "help") => no_more(&mut it, Command::Help),
        Some("--version" | "-V") => no_more(&mut it, Command::Version),
        Some("daemon") => {
            let mut config = None;
            while let Some(a) = it.next() {
                match a {
                    "--config" => {
                        config = Some(it.next().ok_or("--config needs a value")?.to_owned());
                    }
                    other => return Err(format!("unknown argument {other}")),
                }
            }
            Ok(Command::Daemon { config })
        }
        Some("status") => {
            let (mut device, mut json, mut socket) = (None, false, None);
            while let Some(a) = it.next() {
                match a {
                    "--device" => {
                        device = Some(it.next().ok_or("--device needs a value")?.to_owned())
                    }
                    "--socket" => {
                        socket = Some(it.next().ok_or("--socket needs a value")?.to_owned())
                    }
                    "--json" => json = true,
                    other => return Err(format!("unknown argument {other}")),
                }
            }
            Ok(Command::Status {
                device,
                json,
                socket,
            })
        }
        Some("shutdown") => {
            let (mut reason, mut yes, mut socket) = (None, false, None);
            while let Some(a) = it.next() {
                match a {
                    "--reason" => {
                        reason = Some(it.next().ok_or("--reason needs a value")?.to_owned())
                    }
                    "--socket" => {
                        socket = Some(it.next().ok_or("--socket needs a value")?.to_owned())
                    }
                    "--yes" => yes = true,
                    other => return Err(format!("unknown argument {other}")),
                }
            }
            if !yes {
                return Err(
                    "shutdown powers the host off when actions are enabled; pass --yes to confirm"
                        .to_owned(),
                );
            }
            Ok(Command::Shutdown { reason, socket })
        }
        Some("explain") => {
            let (mut config, mut fixture, mut device, mut key, mut json) =
                (None, None, None, None, false);
            while let Some(a) = it.next() {
                let mut val = |name: &str| {
                    it.next()
                        .map(str::to_owned)
                        .ok_or_else(|| format!("{name} needs a value"))
                };
                match a {
                    "--config" => config = Some(val("--config")?),
                    "--fixture" => fixture = Some(val("--fixture")?),
                    "--device" => device = Some(val("--device")?),
                    "--key" => key = Some(val("--key")?),
                    "--json" => json = true,
                    other => return Err(format!("unknown argument {other}")),
                }
            }
            Ok(Command::Explain {
                config: config.ok_or("explain needs --config")?,
                fixture: fixture.ok_or("explain needs --fixture")?,
                device,
                key,
                json,
            })
        }
        Some("reload") => {
            let mut socket = None;
            while let Some(a) = it.next() {
                match a {
                    "--socket" => {
                        socket = Some(it.next().ok_or("--socket needs a value")?.to_owned());
                    }
                    other => return Err(format!("unknown argument {other}")),
                }
            }
            Ok(Command::Reload { socket })
        }
        Some("hook") => match it.next() {
            Some("test") => {
                let (mut name, mut socket, mut yes) = (None, None, false);
                while let Some(a) = it.next() {
                    match a {
                        "--socket" => {
                            socket = Some(it.next().ok_or("--socket needs a value")?.to_owned());
                        }
                        "--yes" => yes = true,
                        o if o.starts_with("--") => return Err(format!("unknown argument {o}")),
                        n if name.is_none() => name = Some(n.to_owned()),
                        x => return Err(format!("unexpected argument {x}")),
                    }
                }
                Ok(Command::HookTest {
                    name: name.ok_or("hook test needs a hook name")?,
                    socket,
                    yes,
                })
            }
            Some("scaffold") => {
                let mut a = crate::hook_scaffold::Args::default();
                let mut name = None;
                while let Some(x) = it.next() {
                    let mut val = |n: &str| {
                        it.next()
                            .map(str::to_owned)
                            .ok_or_else(|| format!("{n} needs a value"))
                    };
                    match x {
                        "--config" => a.config = Some(val("--config")?),
                        "--unit" => a.unit = Some(val("--unit")?),
                        "--timeout" => a.timeout = Some(val("--timeout")?),
                        "--user" => a.user = Some(val("--user")?),
                        o if o.starts_with("--") => return Err(format!("unknown argument {o}")),
                        n if name.is_none() => name = Some(n.to_owned()),
                        x => return Err(format!("unexpected argument {x}")),
                    }
                }
                a.name = name.ok_or("hook scaffold needs a hook name")?;
                Ok(Command::HookScaffold(a))
            }
            other => Err(format!("unknown hook command {other:?}")),
        },
        Some("source") => match it.next() {
            Some("forget") => {
                let (mut name, mut socket) = (None, None);
                while let Some(a) = it.next() {
                    match a {
                        "--socket" => {
                            socket = Some(it.next().ok_or("--socket needs a value")?.to_owned());
                        }
                        o if o.starts_with("--") => return Err(format!("unknown argument {o}")),
                        n if name.is_none() => name = Some(n.to_owned()),
                        x => return Err(format!("unexpected argument {x}")),
                    }
                }
                Ok(Command::SourceForget {
                    name: name.ok_or("source forget needs a name")?,
                    socket,
                })
            }
            other => Err(format!("unknown source command {other:?}")),
        },
        Some("command") => {
            let (mut device, mut name, mut list, mut socket) = (None, None, false, None);
            while let Some(a) = it.next() {
                match a {
                    "--socket" => {
                        socket = Some(it.next().ok_or("--socket needs a value")?.to_owned());
                    }
                    "--list" => list = true,
                    o if o.starts_with("--") => return Err(format!("unknown argument {o}")),
                    d if device.is_none() => device = Some(d.to_owned()),
                    n if name.is_none() => name = Some(n.to_owned()),
                    x => return Err(format!("unexpected argument {x}")),
                }
            }
            let device = device.ok_or("command needs a device name")?;
            match (name, list) {
                (Some(_), true) => Err("--list takes no command name".to_owned()),
                (None, false) => Err("command needs a command name or --list".to_owned()),
                (name, _) => Ok(Command::ToDevice {
                    device,
                    command: name,
                    socket,
                }),
            }
        }
        Some("dump") => {
            let (mut port, mut out, mut redact, mut socket) = (None, None, true, None);
            while let Some(a) = it.next() {
                match a {
                    "--port" => {
                        let v = it.next().ok_or("--port needs a value")?;
                        port = Some(v.to_owned());
                    }
                    "--out" => {
                        let v = it.next().ok_or("--out needs a value")?;
                        out = Some(v.to_owned());
                    }
                    "--no-redact" => redact = false,
                    "--socket" => {
                        socket = Some(it.next().ok_or("--socket needs a value")?.to_owned());
                    }
                    other => return Err(format!("unknown argument {other}")),
                }
            }
            Ok(Command::Dump {
                port,
                out,
                redact,
                socket,
            })
        }
        Some(other) => Err(format!("unknown command {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_and_version() {
        assert_eq!(parse(["--help"]), Ok(Command::Help));
        assert_eq!(parse(["--version"]), Ok(Command::Version));
    }

    #[test]
    fn dump_args() {
        assert_eq!(
            parse(["dump"]),
            Ok(Command::Dump {
                port: None,
                out: None,
                redact: true,
                socket: None
            })
        );
        assert_eq!(
            parse(["dump", "--port", "1-5", "--out", "f.txt", "--no-redact"]),
            Ok(Command::Dump {
                port: Some("1-5".into()),
                out: Some("f.txt".into()),
                redact: false,
                socket: None
            })
        );
        assert_eq!(
            parse(["dump", "--socket", "/tmp/s"]),
            Ok(Command::Dump {
                port: None,
                out: None,
                redact: true,
                socket: Some("/tmp/s".into())
            })
        );
    }

    #[test]
    fn command_runs_one_or_lists() {
        assert_eq!(
            parse(["command", "ups", "beeper.mute"]),
            Ok(Command::ToDevice {
                device: "ups".into(),
                command: Some("beeper.mute".into()),
                socket: None
            })
        );
        assert_eq!(
            parse(["command", "ups", "--list", "--socket", "/tmp/s"]),
            Ok(Command::ToDevice {
                device: "ups".into(),
                command: None,
                socket: Some("/tmp/s".into())
            })
        );
        for bad in [
            vec!["command"],
            vec!["command", "ups"],
            vec!["command", "--list"],
            vec!["command", "ups", "beeper.mute", "--list"],
            vec!["command", "ups", "a", "b"],
            vec!["command", "ups", "--bogus"],
            vec!["command", "ups", "a", "--socket"],
        ] {
            assert!(parse(bad.clone()).is_err(), "{bad:?}");
        }
        assert!(USAGE.contains("command <device>"));
    }

    #[test]
    fn unknown_and_incomplete_are_errors() {
        assert!(parse(["dump", "--bogus"]).is_err());
        assert!(parse(["dump", "--port"]).is_err());
        assert!(parse(["frobnicate"]).is_err());
        assert!(parse(Vec::<&str>::new()).is_err());
        assert!(parse(["source", "nope"]).is_err());
    }

    #[test]
    fn trailing_args_are_errors() {
        assert!(parse(["--help", "x"]).is_err());
        assert!(parse(["--version", "x"]).is_err());
        assert!(parse(["daemon", "--foo"]).is_err());
        assert!(parse(["source", "forget", "x", "y"]).is_err());
        assert!(parse(["status", "extra"]).is_err());
    }

    #[test]
    fn status_args() {
        assert_eq!(
            parse(["status"]),
            Ok(Command::Status {
                device: None,
                json: false,
                socket: None
            })
        );
        assert_eq!(
            parse(["status", "--device", "a", "--json", "--socket", "/tmp/s"]),
            Ok(Command::Status {
                device: Some("a".into()),
                json: true,
                socket: Some("/tmp/s".into())
            })
        );
        assert!(parse(["status", "--device"]).is_err());
        assert!(parse(["status", "--socket"]).is_err());
        assert!(parse(["status", "--bogus"]).is_err());
    }

    #[test]
    fn shutdown_needs_yes() {
        assert!(parse(["shutdown"]).is_err());
        assert!(parse(["shutdown", "--reason", "r"]).is_err());
        assert_eq!(
            parse(["shutdown", "--yes"]),
            Ok(Command::Shutdown {
                reason: None,
                socket: None
            })
        );
        assert_eq!(
            parse(["shutdown", "--reason", "r", "--yes", "--socket", "/tmp/s"]),
            Ok(Command::Shutdown {
                reason: Some("r".into()),
                socket: Some("/tmp/s".into())
            })
        );
        assert!(parse(["shutdown", "--yes", "--reason"]).is_err());
        assert!(parse(["shutdown", "--yes", "now"]).is_err());
    }

    #[test]
    fn hook_test_args() {
        assert_eq!(
            parse(["hook", "test", "tell-me"]),
            Ok(Command::HookTest {
                name: "tell-me".into(),
                socket: None,
                yes: false
            })
        );
        assert_eq!(
            parse(["hook", "test", "--socket", "/tmp/s", "x"]),
            Ok(Command::HookTest {
                name: "x".into(),
                socket: Some("/tmp/s".into()),
                yes: false
            })
        );
        assert_eq!(
            parse(["hook", "test", "stop-vms", "--yes"]),
            Ok(Command::HookTest {
                name: "stop-vms".into(),
                socket: None,
                yes: true
            })
        );
        assert!(parse(["hook", "test"]).is_err());
        assert!(parse(["hook"]).is_err());
        assert!(parse(["hook", "run", "x"]).is_err());
        assert_eq!(
            parse([
                "hook",
                "scaffold",
                "stop-vms",
                "--unit",
                "vms.service",
                "--timeout",
                "30s",
                "--user",
                "ups",
                "--config",
                "/c",
            ]),
            Ok(Command::HookScaffold(crate::hook_scaffold::Args {
                name: "stop-vms".into(),
                config: Some("/c".into()),
                unit: Some("vms.service".into()),
                timeout: Some("30s".into()),
                user: Some("ups".into()),
            }))
        );
        assert!(parse(["hook", "scaffold"]).is_err());
        assert!(parse(["hook", "scaffold", "x", "--unit"]).is_err());
        assert!(parse(["hook", "scaffold", "x", "--write"]).is_err());
        assert!(parse(["hook", "test", "a", "b"]).is_err());
    }

    #[test]
    fn reload_args() {
        assert_eq!(parse(["reload"]), Ok(Command::Reload { socket: None }));
        assert_eq!(
            parse(["reload", "--socket", "/tmp/s"]),
            Ok(Command::Reload {
                socket: Some("/tmp/s".into())
            })
        );
        assert!(parse(["reload", "now"]).is_err());
        assert!(parse(["reload", "--socket"]).is_err());
    }

    #[test]
    fn source_forget_args() {
        assert_eq!(
            parse(["source", "forget", "old"]),
            Ok(Command::SourceForget {
                name: "old".into(),
                socket: None
            })
        );
        assert_eq!(
            parse(["source", "forget", "--socket", "/tmp/s", "old"]),
            Ok(Command::SourceForget {
                name: "old".into(),
                socket: Some("/tmp/s".into())
            })
        );
        assert!(parse(["source", "forget"]).is_err());
        assert!(parse(["source", "forget", "--socket", "/tmp/s"]).is_err());
    }

    #[test]
    fn explain_args() {
        assert_eq!(
            parse(["explain", "--config", "c.yaml", "--fixture", "f.dump"]),
            Ok(Command::Explain {
                config: "c.yaml".into(),
                fixture: "f.dump".into(),
                device: None,
                key: None,
                json: false
            })
        );
        assert_eq!(
            parse([
                "explain",
                "--config",
                "c",
                "--fixture",
                "f",
                "--device",
                "d",
                "--key",
                "k",
                "--json"
            ]),
            Ok(Command::Explain {
                config: "c".into(),
                fixture: "f".into(),
                device: Some("d".into()),
                key: Some("k".into()),
                json: true
            })
        );
        assert!(parse(["explain"]).is_err());
        assert!(parse(["explain", "--config", "c"]).is_err());
        assert!(parse(["explain", "--config", "c", "--fixture"]).is_err());
        assert!(parse(["explain", "--config", "c", "--fixture", "f", "--bogus"]).is_err());
    }

    #[test]
    fn daemon_args() {
        assert_eq!(parse(["daemon"]), Ok(Command::Daemon { config: None }));
        assert_eq!(
            parse(["daemon", "--config", "/etc/x"]),
            Ok(Command::Daemon {
                config: Some("/etc/x".into())
            })
        );
        assert!(parse(["daemon", "--config"]).is_err());
    }
}
