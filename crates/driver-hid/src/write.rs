//! Device writes: encode a value into a Feature
//! report, SET_REPORT it, read it back.

use rupsd_model::profile::{CommandMapping, ReadBack};
use rupsd_types::{DriverError, ErrorClass};

use crate::codec::{self, CodecError};
use crate::descriptor::{Field, ReportDescriptor, ReportKind};
use crate::path::PathIndex;
use crate::readout::request_len;
use crate::replay::TransportError;
use crate::transport::HidTransport;

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum WriteError {
    #[error("unknown command `{0}`")]
    UnknownCommand(String),
    #[error("the device has none of the usages {0:?}")]
    NoSuchUsage(Vec<String>),
    #[error("{0} is not writable: {1}")]
    NotWritable(String, &'static str),
    #[error("report {0:#04x} cannot be read back")]
    Unreadable(u8),
    #[error("report {0:#04x} also holds other writable fields")]
    SharedReport(u8),
    #[error("report {id:#04x} came back with {have} bytes, the descriptor says {want}")]
    ShortReport { id: u8, have: usize, want: usize },
    #[error("encoding failed: {0}")]
    Encode(CodecError),
    #[error("transport: {0}")]
    Transport(TransportError),
    #[error("the time budget ran out")]
    BudgetUsed,
    #[error("wrote {wrote} but the device reads back {read}")]
    Mismatch { wrote: i64, read: i64 },
}

impl From<WriteError> for DriverError {
    fn from(e: WriteError) -> Self {
        let class = match &e {
            WriteError::Transport(t) => return DriverError::from(*t),
            WriteError::Mismatch { .. } => ErrorClass::Protocol,
            WriteError::BudgetUsed => ErrorClass::Timeout,
            _ => ErrorClass::Config,
        };
        DriverError {
            class,
            detail: e.to_string(),
        }
    }
}

pub use rupsd_types::command::Offered;

/// The value to encode.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Value {
    /// The raw logical value.
    Raw(i64),
    /// An SI value, through the field's unit exponent and physical range.
    Si(f64),
}

/// Insert `value` into a copy of `current`, the report as GET_REPORT
/// returned it (report ID byte first when the field has one). Only the
/// target field's bits change, so fields sharing the report keep their
/// values. Refuses a value outside the logical range.
pub fn encode_field(field: &Field, current: &[u8], value: Value) -> Result<Vec<u8>, WriteError> {
    let raw = match value {
        Value::Raw(r) => r,
        Value::Si(si) => codec::encode_physical(field, si).map_err(WriteError::Encode)?,
    };
    let mut out = current.to_vec();
    codec::insert_raw(field, &mut out, raw).map_err(WriteError::Encode)?;
    Ok(out)
}

fn writable(field: &Field, path: &str) -> Result<(), WriteError> {
    if field.kind == ReportKind::Input {
        return Err(WriteError::NotWritable(path.to_owned(), "input only"));
    }
    if field.is_constant() {
        return Err(WriteError::NotWritable(path.to_owned(), "constant"));
    }
    if !field.is_variable() {
        return Err(WriteError::NotWritable(path.to_owned(), "not a variable"));
    }
    Ok(())
}

/// Refuse a report that holds another non-constant field: writing the
/// whole report back could rewrite a live value (a shutdown delay arms
/// an output-off). Constant padding is fine.
fn exclusive(desc: &ReportDescriptor, field: &Field) -> Result<(), WriteError> {
    let same = |kind: ReportKind, id: u8| kind == field.kind && id == field.report_id;
    let other_field = desc.fields.iter().any(|g| {
        same(g.kind, g.report_id)
            && !g.is_constant()
            && (g.bit_offset, g.bit_size) != (field.bit_offset, field.bit_size)
    });
    let other_array = desc
        .arrays
        .iter()
        .any(|a| same(a.kind, a.report_id) && a.flags & 0x01 == 0);
    if other_field || other_array {
        return Err(WriteError::SharedReport(field.report_id));
    }
    Ok(())
}

/// The first of `paths` the descriptor has, as a writable field. A Feature
/// field wins over an Output one at the same path. A path that exists but
/// is not writable is an error, not a reason to try the next path.
pub fn resolve<'a>(
    desc: &'a ReportDescriptor,
    paths: &[String],
) -> Result<(&'a Field, String), WriteError> {
    let index = PathIndex::new(desc);
    for p in paths {
        let fields = index.fields(p);
        let pick = fields
            .iter()
            .find(|f| f.kind == ReportKind::Feature && !f.is_constant())
            .or_else(|| fields.iter().find(|f| f.kind == ReportKind::Output))
            .or_else(|| fields.first());
        if let Some(f) = pick {
            writable(f, p)?;
            exclusive(desc, f)?;
            return Ok((f, p.clone()));
        }
    }
    Err(WriteError::NoSuchUsage(paths.to_vec()))
}

fn in_range(f: &Field, v: i64) -> bool {
    (f.logical_min..=f.logical_max).contains(&v)
}

/// The commands this descriptor can carry.
pub fn offered(desc: &ReportDescriptor, mappings: &[CommandMapping]) -> Vec<Offered> {
    mappings
        .iter()
        .filter(|m| {
            resolve(desc, &m.write)
                .is_ok_and(|(f, _)| f.kind == ReportKind::Feature && in_range(f, m.value))
        })
        .map(|m| Offered {
            name: m.name.clone(),
        })
        .collect()
}

/// A failed write and whether the SET may have gone out.
#[derive(Debug, Clone, PartialEq)]
pub struct WriteFailure {
    pub error: WriteError,
    pub sent: rupsd_types::command::Sent,
}

/// [`write_command`] within `budget`: nothing starts after it is used up.
/// Used up before the SET: nothing is sent (`Sent::No`). Used up after
/// it: the read-back is skipped and the outcome is `Sent::Maybe`.
pub async fn write_command_within<T: HidTransport>(
    desc: &ReportDescriptor,
    transport: &T,
    mappings: &[CommandMapping],
    name: &str,
    budget: Option<core::time::Duration>,
) -> Result<(), WriteFailure> {
    use rupsd_types::command::Sent;
    let deadline = budget.and_then(|b| tokio::time::Instant::now().checked_add(b));
    let over = || deadline.is_some_and(|d| tokio::time::Instant::now() >= d);
    let no = |error| WriteFailure {
        error,
        sent: Sent::No,
    };
    let maybe = |error| WriteFailure {
        error,
        sent: Sent::Maybe,
    };
    let m = mappings
        .iter()
        .find(|m| m.name == name)
        .ok_or_else(|| no(WriteError::UnknownCommand(name.to_owned())))?;
    let (field, _) = resolve(desc, &m.write).map_err(no)?;
    let id = field.report_id;
    if field.kind != ReportKind::Feature {
        return Err(no(WriteError::Unreadable(id)));
    }
    if over() {
        return Err(no(WriteError::BudgetUsed));
    }
    let len = request_len(desc, ReportKind::Feature, id);
    let current = match transport.get_report(ReportKind::Feature, id, len).await {
        Ok(r) => r,
        Err(TransportError::NoSuchReport { .. } | TransportError::Stall) => {
            return Err(no(WriteError::Unreadable(id)));
        }
        Err(e) => return Err(no(WriteError::Transport(e))),
    };
    if current.len() < len {
        return Err(no(WriteError::ShortReport {
            id,
            have: current.len(),
            want: len,
        }));
    }
    let next = encode_field(field, &current, Value::Raw(m.value)).map_err(no)?;
    if over() {
        return Err(no(WriteError::BudgetUsed));
    }
    if let Err(e) = transport.set_report(ReportKind::Feature, id, &next).await {
        // A timed out SET may have landed; the others were refused.
        let sent = if e == TransportError::Timeout {
            Sent::Maybe
        } else {
            Sent::No
        };
        return Err(WriteFailure {
            error: WriteError::Transport(e),
            sent,
        });
    }
    if m.readback == ReadBack::Off {
        return Ok(());
    }
    if over() {
        return Err(maybe(WriteError::BudgetUsed));
    }
    // A device may act on the write a moment after SET_REPORT (the
    // PowerWalker's beeper does): look again before calling it unknown.
    let mut tries: u32 = 0;
    loop {
        let after = transport
            .get_report(ReportKind::Feature, id, len)
            .await
            .map_err(|e| maybe(WriteError::Transport(e)))?;
        let read = codec::extract_raw(field, &after).map_err(|e| maybe(WriteError::Encode(e)))?;
        let fine = match &m.readback {
            ReadBack::Written => read == m.value,
            ReadBack::Accept(codes) => codes.contains(&read),
            ReadBack::Off => true,
        };
        if fine {
            return Ok(());
        }
        tries = tries.saturating_add(1);
        if tries > READ_BACK_RETRIES {
            return Err(maybe(WriteError::Mismatch {
                wrote: m.value,
                read,
            }));
        }
        // Never pause past the budget.
        let pause = deadline.map_or(READ_BACK_PAUSE, |d| {
            READ_BACK_PAUSE.min(d.saturating_duration_since(tokio::time::Instant::now()))
        });
        tokio::time::sleep(pause).await;
        if over() {
            return Err(maybe(WriteError::Mismatch {
                wrote: m.value,
                read,
            }));
        }
    }
}

/// Read-backs after the first that still show another value, and the
/// pause before each: a window of about 2.5 s. The PowerWalker took over
/// 750 ms to apply `beeper.enable`; a device that applies at
/// once still returns on the first read. The caller's budget still ends
/// the window early.
const READ_BACK_RETRIES: u32 = 10;
const READ_BACK_PAUSE: core::time::Duration = core::time::Duration::from_millis(250);

/// Run one command: resolve, read the report, change the field, write the
/// whole report back, read it again. The transport (normally `Paced`)
/// supplies the timeout and retries.
///
/// A [`WriteError::Mismatch`] comes after the write went out: the device
/// accepted it but reports another value (a test command may show its
/// state, not the written code).
pub async fn write_command<T: HidTransport>(
    desc: &ReportDescriptor,
    transport: &T,
    mappings: &[CommandMapping],
    name: &str,
) -> Result<(), WriteError> {
    write_command_within(desc, transport, mappings, name, None)
        .await
        .map_err(|f| f.error)
}
