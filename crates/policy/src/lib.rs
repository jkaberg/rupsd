//! Pure policy engine: no I/O, no tokio types, time
//! injected.
#![forbid(unsafe_code)]

mod engine;

pub use engine::{
    CommitInfo, CommitMode, ConfigError, DEFAULT_CHARGE_LOW, DEFAULT_DEADTIME, DEFAULT_HOLD_FLOOR,
    DEFAULT_LB_DEBOUNCE, DEFAULT_OB_CONFIRM, DEFAULT_RUNTIME_LOW, DEFAULT_SETTLE,
    DEFAULT_STALE_AFTER, DEFAULT_THRESHOLD_HOLD, Decision, Engine, Input, MAX_DEADTIME,
    PolicyConfig, Restored, Rule, Warning,
};

#[cfg(test)]
mod tests;
