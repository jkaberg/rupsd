//! Device commands: the compiled-in names and the
//! mapping a driver is given. The profile format lives in rupsd-model; the
//! worker and the drivers share these types.

/// The device commands a profile can map; the list is compiled in and a
/// profile can never extend it.
pub const COMMAND_NAMES: [&str; 5] = [
    "beeper.enable",
    "beeper.disable",
    "beeper.mute",
    "test.battery.start.quick",
    "test.battery.stop",
];

/// What the read-back after a command write may show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadBack {
    /// The written value (beeper commands).
    Written,
    /// Any of these (a test command reads a result code, not the value).
    Accept(Vec<i64>),
    /// Do not read back.
    Off,
}

/// One `commands.<name>` entry: a write of `value` to the first of the
/// `write` usage paths the device's descriptor has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandMapping {
    pub name: String,
    pub write: Vec<String>,
    /// The raw logical value written to the field.
    pub value: i64,
    pub readback: ReadBack,
}

/// Whether a failed command write may have reached the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sent {
    /// Refused or failed before the SET went out: safe to retry.
    No,
    /// The SET went out and may have been applied (it timed out, or the
    /// read-back did not match or did not happen).
    Maybe,
}

/// A command write that did not finish cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandFailure {
    pub sent: Sent,
    pub error: crate::DriverError,
}

/// A command the device offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offered {
    pub name: String,
}
