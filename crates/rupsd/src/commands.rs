//! Device commands in the daemon: the one gate every
//! caller goes through, its reason codes, and the per-device listing.

use rupsd_types::ErrorClass;
use rupsd_types::command::{COMMAND_NAMES, Offered};

/// Why a command was not carried out. Each has its own reason code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandRefusal {
    UnknownCommand,
    NotOffered,
    DeviceOffline,
    Busy,
    /// Refused or failed before the SET went out; safe to retry.
    NotSent {
        class: ErrorClass,
        detail: String,
    },
    /// The SET went out and may have been applied (it timed out, the
    /// read-back disagreed, or the time ran out first).
    OutcomeUnknown {
        class: ErrorClass,
        detail: String,
    },
    /// A self-test never starts while the device is on battery.
    OnBattery,
    /// A self-test never starts on a device that reports no runtime: the
    /// runtime floor that applies during the test needs one.
    NoRuntime,
    /// The device already reports a self-test.
    InProgress,
    /// A self-test was already started on this device in the last 24 h.
    DailyLimit,
    /// A shutdown countdown or commit (live or dry-run) is in progress.
    ShutdownInProgress,
}

impl CommandRefusal {
    /// The reason code on the wire.
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnknownCommand => "unknown_command",
            Self::NotOffered => "not_offered",
            Self::DeviceOffline => "device_offline",
            Self::Busy => "busy",
            Self::NotSent { .. } => "not_sent",
            Self::OutcomeUnknown { .. } => "outcome_unknown",
            Self::OnBattery => "on_battery",
            Self::NoRuntime => "no_runtime",
            Self::InProgress => "in_progress",
            Self::DailyLimit => "daily_limit",
            Self::ShutdownInProgress => "shutdown_in_progress",
        }
    }

    /// One line for a person.
    pub fn text(&self, command: &str) -> String {
        match self {
            Self::UnknownCommand => format!("{command} is not a command rupsd knows"),
            Self::NotOffered => format!("this device does not offer {command}"),
            Self::DeviceOffline => format!("the device is not readable now, {command} not sent"),
            Self::Busy => format!("the device is busy with other commands, {command} not sent"),
            Self::NotSent { class, detail } => {
                format!("{command} was not sent ({class:?}): {detail}; it is safe to retry")
            }
            Self::OutcomeUnknown { class, detail } => format!(
                "{command} may have been applied ({class:?}): {detail}; check the device \
                 before retrying, do not retry blindly"
            ),
            Self::OnBattery => format!("{command} is refused while the device is on battery"),
            Self::NoRuntime => format!(
                "{command} is refused: the device reports no runtime, which the safety \
                 floor during a test needs"
            ),
            Self::InProgress => format!("{command} is refused: a self-test is already running"),
            Self::DailyLimit => format!(
                "{command} is refused: a self-test was already started on this device in \
                 the last 24 h"
            ),
            Self::ShutdownInProgress => {
                format!("{command} is refused while a shutdown countdown or commit is in progress")
            }
        }
    }
}

/// What the self-test rules need to know of the device and the daemon at
/// the moment a command reaches the gate. All `false` lets a test start.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SelfTestCtx {
    pub on_battery: bool,
    /// The device reports no measured `battery.runtime`.
    pub no_runtime: bool,
    /// The device reports a self-test running.
    pub in_progress: bool,
    /// A start was accepted for this device in the last 24 h (or one is
    /// being sent now).
    pub daily_limit: bool,
    /// A countdown or a commit, live or dry-run.
    pub shutdown_in_progress: bool,
}

/// The command that starts a self-test.
pub const SELF_TEST_START: &str = "test.battery.start.quick";

/// `unknown_command` unless `name` is one of the compiled-in names.
pub fn known(name: &str) -> Result<(), CommandRefusal> {
    if COMMAND_NAMES.contains(&name) {
        Ok(())
    } else {
        Err(CommandRefusal::UnknownCommand)
    }
}

/// The gate: the name is compiled in, the device is online and its
/// profile offers the command (resolved against this device's descriptor).
pub fn gate(
    name: &str,
    online: bool,
    on_battery: bool,
    offered: &[Offered],
) -> Result<(), CommandRefusal> {
    let ctx = SelfTestCtx {
        on_battery,
        ..SelfTestCtx::default()
    };
    gate_with(name, online, &ctx, offered)
}

/// [`gate`] with everything the self-test rules look at.
pub fn gate_with(
    name: &str,
    online: bool,
    ctx: &SelfTestCtx,
    offered: &[Offered],
) -> Result<(), CommandRefusal> {
    known(name)?;
    if !online {
        return Err(CommandRefusal::DeviceOffline);
    }
    if !offered.iter().any(|o| o.name == name) {
        return Err(CommandRefusal::NotOffered);
    }
    self_test_refusals(name, ctx)
}

/// The self-test rules, in a fixed order, one code
/// each. Only the start of a test is refused; stopping one never is.
fn self_test_refusals(name: &str, ctx: &SelfTestCtx) -> Result<(), CommandRefusal> {
    if name != SELF_TEST_START {
        return Ok(());
    }
    // A test discharges the battery: never start one while the device
    // already runs on it.
    if ctx.on_battery {
        return Err(CommandRefusal::OnBattery);
    }
    if ctx.no_runtime {
        return Err(CommandRefusal::NoRuntime);
    }
    if ctx.in_progress {
        return Err(CommandRefusal::InProgress);
    }
    if ctx.daily_limit {
        return Err(CommandRefusal::DailyLimit);
    }
    if ctx.shutdown_in_progress {
        return Err(CommandRefusal::ShutdownInProgress);
    }
    Ok(())
}

/// What `device_commands` says about one command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandState {
    /// Offered for this device's descriptor: it may run.
    Allowed,
    NotOffered,
}

impl CommandState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allowed => "allowed",
            Self::NotOffered => "not_offered",
        }
    }
}

/// Every compiled-in command with its state on this device.
pub fn listing(offered: &[Offered]) -> Vec<(String, CommandState)> {
    COMMAND_NAMES
        .iter()
        .map(|n| {
            let state = if offered.iter().any(|o| o.name == *n) {
                CommandState::Allowed
            } else {
                CommandState::NotOffered
            };
            ((*n).to_owned(), state)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(name: &str) -> Offered {
        Offered { name: name.into() }
    }

    #[test]
    fn a_name_outside_the_compiled_in_list_is_unknown() {
        for n in ["shutdown.now", "", "beeper", "load.off.delay"] {
            assert_eq!(known(n), Err(CommandRefusal::UnknownCommand), "{n}");
        }
        for n in COMMAND_NAMES {
            assert_eq!(known(n), Ok(()), "{n}");
        }
    }

    #[test]
    fn the_gate_checks_in_a_fixed_order_with_one_code_each() {
        let offered = [offer("beeper.mute")];
        // The name first, even for an offline device.
        assert_eq!(
            gate("nope", false, false, &offered),
            Err(CommandRefusal::UnknownCommand)
        );
        assert_eq!(
            gate("beeper.mute", false, false, &offered),
            Err(CommandRefusal::DeviceOffline)
        );
        assert_eq!(
            gate("beeper.enable", true, false, &offered),
            Err(CommandRefusal::NotOffered)
        );
        assert_eq!(gate("beeper.mute", true, false, &offered), Ok(()));
    }

    #[test]
    fn every_offered_command_passes_the_gate() {
        let o: Vec<Offered> = COMMAND_NAMES.iter().map(|n| offer(n)).collect();
        for n in COMMAND_NAMES {
            assert_eq!(gate(n, true, false, &o,), Ok(()), "{n}");
        }
        assert_eq!(
            gate("beeper.mute", true, false, &[]),
            Err(CommandRefusal::NotOffered)
        );
    }

    #[test]
    fn a_self_test_never_starts_on_battery_but_the_rest_may() {
        let o = [
            offer("test.battery.start.quick"),
            offer("test.battery.stop"),
            offer("beeper.mute"),
        ];
        assert_eq!(
            gate("test.battery.start.quick", true, true, &o),
            Err(CommandRefusal::OnBattery)
        );
        assert_eq!(gate("test.battery.start.quick", true, false, &o), Ok(()));
        // Stopping a test and silencing the beeper matter most on battery.
        assert_eq!(gate("test.battery.stop", true, true, &o), Ok(()));
        assert_eq!(gate("beeper.mute", true, true, &o), Ok(()));
    }

    fn st() -> [Offered; 2] {
        [
            offer("test.battery.start.quick"),
            offer("test.battery.stop"),
        ]
    }

    #[test]
    fn each_self_test_rule_refuses_a_start_with_its_own_code() {
        let o = st();
        let cases = [
            (
                SelfTestCtx {
                    no_runtime: true,
                    ..SelfTestCtx::default()
                },
                CommandRefusal::NoRuntime,
            ),
            (
                SelfTestCtx {
                    in_progress: true,
                    ..SelfTestCtx::default()
                },
                CommandRefusal::InProgress,
            ),
            (
                SelfTestCtx {
                    daily_limit: true,
                    ..SelfTestCtx::default()
                },
                CommandRefusal::DailyLimit,
            ),
            (
                SelfTestCtx {
                    shutdown_in_progress: true,
                    ..SelfTestCtx::default()
                },
                CommandRefusal::ShutdownInProgress,
            ),
        ];
        for (ctx, want) in cases {
            assert_eq!(
                gate_with("test.battery.start.quick", true, &ctx, &o),
                Err(want.clone()),
                "{ctx:?}"
            );
            // Stopping a test is never refused by them.
            assert_eq!(gate_with("test.battery.stop", true, &ctx, &o), Ok(()));
        }
        assert_eq!(
            gate_with(
                "test.battery.start.quick",
                true,
                &SelfTestCtx::default(),
                &o
            ),
            Ok(())
        );
    }

    #[test]
    fn the_self_test_rules_come_in_a_fixed_order_after_the_gate() {
        let o = st();
        let all = SelfTestCtx {
            on_battery: true,
            no_runtime: true,
            in_progress: true,
            daily_limit: true,
            shutdown_in_progress: true,
        };
        let mut ctx = all;
        let mut seen = Vec::new();
        for _ in 0..5 {
            let r = gate_with("test.battery.start.quick", true, &ctx, &o).unwrap_err();
            seen.push(r.code());
            match r {
                CommandRefusal::OnBattery => ctx.on_battery = false,
                CommandRefusal::NoRuntime => ctx.no_runtime = false,
                CommandRefusal::InProgress => ctx.in_progress = false,
                CommandRefusal::DailyLimit => ctx.daily_limit = false,
                CommandRefusal::ShutdownInProgress => ctx.shutdown_in_progress = false,
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(
            seen,
            [
                "on_battery",
                "no_runtime",
                "in_progress",
                "daily_limit",
                "shutdown_in_progress"
            ]
        );
        // The gate's own refusals come first.
        assert_eq!(
            gate_with("test.battery.start.quick", true, &all, &[]),
            Err(CommandRefusal::NotOffered)
        );
        assert_eq!(
            gate_with("test.battery.start.quick", false, &all, &o),
            Err(CommandRefusal::DeviceOffline)
        );
    }

    #[test]
    fn every_reason_has_its_own_code_and_a_text() {
        let w = CommandRefusal::NotSent {
            class: ErrorClass::Timeout,
            detail: "no answer".into(),
        };
        let u = CommandRefusal::OutcomeUnknown {
            class: ErrorClass::Protocol,
            detail: "read back 1".into(),
        };
        let all = [
            CommandRefusal::UnknownCommand,
            CommandRefusal::NotOffered,
            CommandRefusal::DeviceOffline,
            CommandRefusal::Busy,
            w.clone(),
            u.clone(),
            CommandRefusal::OnBattery,
            CommandRefusal::NoRuntime,
            CommandRefusal::InProgress,
            CommandRefusal::DailyLimit,
            CommandRefusal::ShutdownInProgress,
        ];
        let codes: Vec<_> = all.iter().map(CommandRefusal::code).collect();
        assert_eq!(
            codes,
            [
                "unknown_command",
                "not_offered",
                "device_offline",
                "busy",
                "not_sent",
                "outcome_unknown",
                "on_battery",
                "no_runtime",
                "in_progress",
                "daily_limit",
                "shutdown_in_progress"
            ]
        );
        for r in &all {
            assert!(r.text("beeper.mute").len() > 8, "{r:?}");
        }
        let t = w.text("beeper.mute");
        assert!(t.to_lowercase().contains("timeout"), "{t}");
        assert!(
            t.contains("no answer") && t.contains("safe to retry"),
            "{t}"
        );
        let t = u.text("beeper.mute");
        assert!(t.contains("may have been applied"), "{t}");
        assert!(t.contains("retry blindly"), "{t}");
    }

    #[test]
    fn the_listing_names_all_five_with_their_state() {
        let o = [
            offer("beeper.mute"),
            offer("beeper.disable"),
            offer("beeper.enable"),
        ];
        let l = listing(&o);
        let got: Vec<_> = l.iter().map(|(n, s)| (n.as_str(), s.as_str())).collect();
        assert_eq!(
            got,
            [
                ("beeper.enable", "allowed"),
                ("beeper.disable", "allowed"),
                ("beeper.mute", "allowed"),
                ("test.battery.start.quick", "not_offered"),
                ("test.battery.stop", "not_offered"),
            ]
        );
    }
}
