//! First action: host power-off.
//!
//! zbus and process spawning live only here. The real logind code path
//! is reached only through the [`Logind`] trait; tests use fakes.
mod bus;
mod hook;
mod keys;
mod logind;
mod poweroff;
mod scheduler;
mod systemd;
mod wake;

pub use hook::{
    HOOK_PATH, KILL_GRACE, OUTPUT_CAP, check_command, check_command_as, hook_env, run_command,
};
pub use keys::key_specs;
pub use logind::{Logind, LogindAnswer, ZbusLogind};
pub use poweroff::{AttemptHook, Backend, FailureHook, PowerOffAction, PowerOffConfig, RunOutcome};
pub use scheduler::CheckScheduler;
pub use systemd::{
    BusFuture, JobRemoved, NoSystemd, StartError, Systemd, USEC_INFINITY, UnitProps, UnitRun,
    ZbusSystemd, check_unit, is_denial, run_unit, valid_unit_name,
};
pub use wake::WakeAlarm;
