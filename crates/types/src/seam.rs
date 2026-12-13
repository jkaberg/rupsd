//! Seam traits. Used through
//! enums and generics, not `dyn`.
use crate::device::*;
use crate::event::Event;
use crate::policy::{ActionError, CheckResult, PolicyState, Stage};
use crate::snapshot::DeviceView;
use crate::time::BootTime;
use core::future::Future;
use core::time::Duration;
use futures_core::Stream;

/// What one `diagnostic_step` achieved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DumpStep {
    /// Progress was made; call again.
    More,
    /// The finished text.
    Done(String),
}

/// Driver seam: discovery and opening.
pub trait Driver: Send + Sync + 'static {
    type Conn: Connection;
    fn discover(&self) -> impl Stream<Item = DiscoverEvent> + Send;
    fn open(&self, key: &DeviceKey)
    -> impl Future<Output = Result<Self::Conn, DriverError>> + Send;
}

/// One open device, owned by its worker.
pub trait Connection: Send + 'static {
    /// The worker's epoch, as its age now: every `read_at` stamp this
    /// connection makes counts from the instant that long ago. The
    /// worker calls it once, right after `open`, so a stamp never counts
    /// from the driver's own start. The default keeps the driver's.
    fn set_epoch_age(&mut self, age: Duration) {
        let _ = age;
    }
    /// The driver paths needed on every poll (thresholds and status, then
    /// the self-test inputs). A driver reads at least the reports that
    /// hold them on each status read, on every poll those of `first`
    /// before those of `then`; a rotation over a short budget stays
    /// within each tier. The worker calls it when the set is known or
    /// changes; the default ignores it.
    fn set_quick_paths(&mut self, paths: &QuickPaths) {
        let _ = paths;
    }
    fn identity(&self) -> &Identity;
    fn catalogue(&self) -> &FieldCatalogue;
    /// The quick read of one poll. The report with the power-status flags
    /// comes first and its failure is the read's. The other quick reports
    /// are read while `budget` lasts, `first` then `then`, in turn within
    /// each: a driver defers the rest to the next poll, and a failure of
    /// one of them does not fail the read.
    fn read_status(
        &mut self,
        budget: Duration,
    ) -> impl Future<Output = Result<RawSnapshot, DriverError>> + Send;
    fn read_all(
        &mut self,
        budget: Duration,
    ) -> impl Future<Output = Result<RawSnapshot, DriverError>> + Send;
    fn write(
        &mut self,
        path: &FieldPath,
        raw: RawValue,
    ) -> impl Future<Output = Result<(), DriverError>> + Send;
    fn recover(&mut self) -> impl Future<Output = Recovery> + Send;
    /// The recent-transfer ring as text, for the dump on `Lost`
    ///. `None` when the driver keeps none.
    fn ring_dump(&self) -> Option<String> {
        None
    }
    /// One step of a text snapshot of the device for bug reports (the
    /// fixture, for `hid`), read through this connection while the
    /// daemon runs. The worker calls it again until `Done`, and only
    /// starts a call when [`diagnostic_step_cost`](Self::diagnostic_step_cost)
    /// fits before its next status read; a started step is never
    /// cancelled for that read. `budget` counts from the first step of
    /// one dump; past it a step fails with `Timeout` and the progress
    /// is gone. The default says the driver has none.
    fn diagnostic_step(
        &mut self,
        budget: Duration,
    ) -> impl Future<Output = Result<DumpStep, DriverError>> + Send {
        let _ = budget;
        async {
            Err(DriverError {
                class: ErrorClass::Config,
                detail: "this driver has no diagnostic dump".into(),
            })
        }
    }
    /// The longest one `diagnostic_step` can take.
    fn diagnostic_step_cost(&self) -> Duration {
        Duration::ZERO
    }
    /// Drop the dump in progress (its request was abandoned or refused,
    /// or the device changed state), so the next dump starts fresh.
    fn diagnostic_abort(&mut self) {}
    /// Give the connection the matched profile's command mappings. The
    /// worker calls it once the daemon has picked the profile.
    fn set_commands(&mut self, commands: Vec<crate::command::CommandMapping>) {
        let _ = commands;
    }
    /// Give the connection the matched profile chain's own data for this
    /// driver (each profile's `<driver>:` block, opaque to the core),
    /// lowest layer first. The worker calls it once the daemon has picked
    /// the profile, before the command mappings. `true` when reads change
    /// from now on, so the next read should be a full one. The default
    /// ignores it.
    fn set_driver_data(&mut self, layers: &[serde_json::Value]) -> bool {
        let _ = layers;
        false
    }
    /// The commands this device offers: mapped and resolvable against
    /// the device. Empty when the driver has none.
    fn offered_commands(&self) -> Vec<crate::command::Offered> {
        Vec::new()
    }
    /// Run one named command. The worker calls it
    /// between status reads, one at a time, after its own gate. The
    /// default says the driver has none.
    ///
    /// Nothing starts once `budget` is used up: before the SET the
    /// command ends `Sent::No`; after it the read-back is skipped and it
    /// ends `Sent::Maybe`, so a command never holds the worker past the
    /// time its next status read needs.
    fn write_command(
        &mut self,
        name: &str,
        budget: Duration,
    ) -> impl Future<Output = Result<(), crate::command::CommandFailure>> + Send {
        let _ = (name, budget);
        async {
            Err(crate::command::CommandFailure {
                sent: crate::command::Sent::No,
                error: DriverError {
                    class: ErrorClass::Config,
                    detail: "this driver has no device commands".into(),
                },
            })
        }
    }
}

/// Action seam.
pub trait Action: Send + Sync + 'static {
    fn name(&self) -> &str;
    fn stage(&self) -> Stage;
    /// Read-only.
    fn check(&self) -> impl Future<Output = CheckResult> + Send;
    /// Idempotent.
    fn run(&self, deadline: BootTime) -> impl Future<Output = Result<(), ActionError>> + Send;
}

/// What an output receives.
#[derive(Debug, Clone, PartialEq)]
pub enum OutputInput {
    View(DeviceView),
    Policy(PolicyState),
    Event(Event),
    /// The input fell behind and skipped this many items.
    Lagged(u64),
}

/// Output seam: subscribes, never in the safety path.
pub trait Output: Send + 'static {
    fn run(
        self,
        input: impl Stream<Item = OutputInput> + Send,
        stop: impl Future<Output = ()> + Send,
    ) -> impl Future<Output = ()> + Send;
}
