//! The `hid` fixture format: reader, writer and the
//! legacy importer.
//!
//! Dump files are untrusted input, so every size is bounded and nothing
//! here panics.
//!
//! Decisions on points the format leaves open:
//! - `ERR id: kind` without a report kind means a Feature report; an Input
//!   error is written `ERR INPUT id: kind`.
//! - The legacy header's product string is kept verbatim as
//!   `strings.product`, trailing spaces included (they are part of what the
//!   device reported). `usage_page=` and `usage=` are ignored: the
//!   descriptor holds them.
//! - Comments and unknown lines are kept in order but lose their position
//!   relative to other lines; [`HidFixture::write`] emits them after the
//!   two generic header lines (comments) and at the end (unknown lines).
//! - A new form of a known keyword (an unknown `ERR` class or report kind, a
//!   `TIME` with an unknown kind) is kept in `unknown_lines`, not an error.
//!   In `strings`, non-string and `null` values and unknown keys are ignored.
//! - A legacy `Some("..")` product is unescaped like Rust's `Debug`; `None`
//!   means no product. A `strings` line must agree with it.
//! - [`HidFixture::write`] refuses values it cannot write faithfully.
//! - A repeated header, `DESC`, report or `ERR` line is an error.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use thiserror::Error;

use crate::descriptor::ReportKind;

/// Largest accepted dump text.
pub const MAX_TEXT_BYTES: usize = 4 << 20;
/// Largest accepted descriptor or report (a HID `wLength` is 16 bits).
pub const MAX_BLOB_BYTES: usize = 65_535;
/// Most `TIME` lines kept.
pub const MAX_TIMED: usize = 65_536;

/// How a recorded `ERR` line fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ErrKind {
    Stall,
    Timeout,
}

/// A parsed `hid` dump.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HidFixture {
    pub usb: Option<(u16, u16)>,
    pub bcd_device: Option<u16>,
    pub strings: BTreeMap<String, String>,
    pub port: Option<String>,
    /// Empty when the dump has no `DESC` line.
    pub descriptor: Vec<u8>,
    /// Feature reports by id, bytes include the report id first.
    pub feature: BTreeMap<u8, Vec<u8>>,
    /// Input reports by id, bytes include the report id first.
    pub input: BTreeMap<u8, Vec<u8>>,
    pub errors: BTreeMap<(ReportKind, u8), ErrKind>,
    /// `(offset ms, kind, id)` in file order.
    pub timed: Vec<(u64, ReportKind, u8)>,
    /// Comment lines, `#` included.
    pub comments: Vec<String>,
    /// Lines of an unknown type, kept for forward compatibility.
    pub unknown_lines: Vec<String>,
    /// Values NUT decoded from these reports (`NUT` lines), in file order.
    pub nut: Vec<NutValue>,
}

/// Most `NUT` lines kept.
pub const MAX_NUT: usize = 65_536;

/// One value NUT's `usbhid-ups` logged for a field (`Path:` line), kept as a
/// `NUT` line so a test can check a profile against what the device said.
///
/// `value` is NUT's physical value, not the logical one: the logical value
/// mapped through the physical range and scaled by the unit exponent to SI
/// units (V, A, Hz, W, s), which is the codec's `Decoded::si`. Checked on
/// every `NUT` line of the committed imports (tests/nut_import.rs): a
/// battery voltage of raw 2720 is logged as `27.2`, a configured voltage of
/// raw 240 as `24`. NUT computes it from its
/// own copy of the descriptor, which its subdrivers may patch, and older
/// releases log the logical maximum for a raw value above or below the
/// logical range, so a value can differ from what the device's descriptor
/// gives; the cross-check allows such a field by name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct NutValue {
    /// `Feature` or `Input`, the `Type:` NUT logged.
    pub kind: ReportKind,
    pub report_id: u8,
    /// Bit offset after the report id byte.
    pub offset: u32,
    /// Bit size.
    pub size: u32,
    /// The value as NUT printed it (`%g`, so at most 6 significant digits).
    pub value: String,
    /// NUT's path name, which may differ from the driver's.
    pub path: String,
}

impl NutValue {
    /// The value as a number; always `Some` for a parsed line.
    pub fn value_f64(&self) -> Option<f64> {
        nut_number(&self.value)
    }
}

fn nut_number(s: &str) -> Option<f64> {
    s.parse::<f64>().ok().filter(|v| v.is_finite())
}

fn nut_kind_token(tok: &str) -> Option<ReportKind> {
    match tok {
        "Feature" => Some(ReportKind::Feature),
        "Input" => Some(ReportKind::Input),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FixtureErrorKind {
    #[error("dump is larger than {MAX_TEXT_BYTES} bytes")]
    TooLarge,
    #[error("missing or unsupported header")]
    BadHeader,
    #[error("unsupported driver {0:?}")]
    UnsupportedDriver(String),
    #[error("malformed {0} line")]
    Malformed(&'static str),
    #[error("DESC says {declared} bytes, found {found}")]
    DescriptorLength { declared: usize, found: usize },
    #[error("DESC has no hex line")]
    MissingDescriptor,
    #[error("report {id:#04x} starts with byte {first:#04x}")]
    ReportIdMismatch { id: u8, first: u8 },
    #[error("repeated {0}")]
    Duplicate(&'static str),
    #[error("{0} exceeds its size limit")]
    Limit(&'static str),
    #[error("strings.product differs from the legacy header product")]
    ProductConflict,
    #[error("report descriptor declares {declared} bytes, the log holds {read}")]
    ShortDescriptor { declared: usize, read: usize },
    #[error("report line declares {declared} bytes, holds {found}")]
    ReportLength { declared: usize, found: usize },
    #[error("a later report descriptor differs from the first")]
    DescriptorConflict,
}

/// A value [`HidFixture::write`] cannot write so that it parses back equal.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WriteError {
    #[error("{0} contains a line break")]
    LineBreak(&'static str),
    #[error("comment {0:?} does not start with '#'")]
    NotAComment(String),
    #[error("{0} does not survive a round trip")]
    Unfaithful(&'static str),
}

/// A parse failure with its 1-based line number (0 when not tied to a line).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("line {line}: {kind}")]
pub struct FixtureError {
    pub line: usize,
    pub kind: FixtureErrorKind,
}

fn err(line: usize, kind: FixtureErrorKind) -> FixtureError {
    FixtureError { line, kind }
}

fn hex_byte(tok: &str) -> Option<u8> {
    if tok.is_empty() || tok.len() > 2 || !tok.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u8::from_str_radix(tok, 16).ok()
}

fn hex_bytes(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for tok in s.split_whitespace() {
        if out.len() >= MAX_BLOB_BYTES {
            return None;
        }
        out.push(hex_byte(tok)?);
    }
    Some(out)
}

fn hex_u16(tok: &str) -> Option<u16> {
    let t = tok.strip_prefix("0x").unwrap_or(tok);
    if t.is_empty() || t.len() > 4 || !t.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u16::from_str_radix(t, 16).ok()
}

fn kind_token(tok: &str) -> Option<ReportKind> {
    match tok {
        "FEAT" => Some(ReportKind::Feature),
        "INPUT" => Some(ReportKind::Input),
        _ => None,
    }
}

/// Undo Rust's `Debug` escaping of a string up to its closing quote.
/// Returns the string and the text after the quote.
fn unescape_debug(s: &str) -> Option<(String, &str)> {
    let mut out = String::new();
    let mut it = s.char_indices();
    while let Some((i, c)) = it.next() {
        match c {
            '"' => return Some((out, s.get(i.checked_add(1)?..)?)),
            '\\' => match it.next()?.1 {
                '"' => out.push('"'),
                '\'' => out.push('\''),
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '0' => out.push('\0'),
                'u' => {
                    if it.next()?.1 != '{' {
                        return None;
                    }
                    let mut v: u32 = 0;
                    let mut digits = 0usize;
                    loop {
                        let d = it.next()?.1;
                        if d == '}' {
                            break;
                        }
                        digits = digits.checked_add(1).filter(|n| *n <= 6)?;
                        v = v.checked_mul(16)?.checked_add(d.to_digit(16)?)?;
                    }
                    if digits == 0 {
                        return None;
                    }
                    out.push(char::from_u32(v)?);
                }
                _ => return None,
            },
            c => out.push(c),
        }
    }
    None
}

/// legacy header: `051d:0002 Some("product") usage_page=...`,
/// or `None` in place of the product.
fn legacy_header(line: &str) -> Option<((u16, u16), Option<String>)> {
    let (ids, rest) = line.split_once(' ')?;
    let (vid, pid) = ids.split_once(':')?;
    if vid.len() != 4 || pid.len() != 4 {
        return None;
    }
    let usb = (hex_u16(vid)?, hex_u16(pid)?);
    let rest = rest.trim_start();
    if let Some(after) = rest.strip_prefix("None") {
        if after.is_empty() || after.starts_with(' ') {
            return Some((usb, None));
        }
        return None;
    }
    let inner = rest.strip_prefix("Some(\"")?;
    let (product, after) = unescape_debug(inner)?;
    let after = after.strip_prefix(')')?;
    if !after.is_empty() && !after.starts_with(' ') {
        return None;
    }
    Some((usb, Some(product)))
}

fn set_once<T>(
    slot: &mut Option<T>,
    v: T,
    n: usize,
    what: &'static str,
) -> Result<(), FixtureError> {
    if slot.replace(v).is_some() {
        return Err(err(n, FixtureErrorKind::Duplicate(what)));
    }
    Ok(())
}

impl HidFixture {
    /// Parse a `rupsd-dump v1` `hid` dump or a legacy dump.
    pub fn parse(text: &str) -> Result<Self, FixtureError> {
        if text.len() > MAX_TEXT_BYTES {
            return Err(err(0, FixtureErrorKind::TooLarge));
        }
        let mut fx = Self::default();
        let mut lines = text
            .lines()
            .map(|l| l.trim_end_matches('\r'))
            .enumerate()
            .map(|(i, l)| (i.saturating_add(1), l));

        // Generic header: first non-blank, non-comment lines.
        let mut body = Vec::new();
        let mut header: Vec<(usize, &str)> = Vec::new();
        for (n, l) in lines.by_ref() {
            let t = l.trim();
            if t.is_empty() {
                continue;
            }
            if t.starts_with('#') {
                fx.comments.push(t.to_owned());
                continue;
            }
            header.push((n, t));
            let legacy = !t.starts_with("rupsd-dump");
            if legacy || header.len() == 2 {
                break;
            }
        }
        match header.as_slice() {
            [(_, "rupsd-dump v1"), (_, drv)] => {
                let name = drv.strip_prefix("driver ").map(str::trim);
                if name != Some("hid") {
                    let (n, _) = header.get(1).copied().unwrap_or((0, ""));
                    return Err(err(
                        n,
                        FixtureErrorKind::UnsupportedDriver(name.unwrap_or(drv).to_owned()),
                    ));
                }
            }
            [(n, l)] if !l.starts_with("rupsd-dump") => {
                let (usb, product) =
                    legacy_header(l).ok_or_else(|| err(*n, FixtureErrorKind::BadHeader))?;
                fx.usb = Some(usb);
                if let Some(p) = product {
                    fx.strings.insert("product".into(), p);
                }
            }
            _ => {
                return Err(err(
                    header.first().map_or(0, |h| h.0),
                    FixtureErrorKind::BadHeader,
                ));
            }
        }
        body.extend(lines);
        fx.parse_body(&body)?;
        Ok(fx)
    }

    fn parse_body(&mut self, body: &[(usize, &str)]) -> Result<(), FixtureError> {
        let mut bcd = None;
        let mut port = None;
        let mut usb = self.usb;
        let mut strings_seen = false;
        let mut desc_seen = false;
        let mut it = body.iter().copied();
        while let Some((n, raw)) = it.next() {
            let t = raw.trim();
            if t.is_empty() {
                continue;
            }
            if t.starts_with('#') {
                self.comments.push(t.to_owned());
                continue;
            }
            let (word, rest) = t.split_once(char::is_whitespace).unwrap_or((t, ""));
            let rest = rest.trim();
            match word {
                "usb" => {
                    let parsed = rest
                        .split_once(':')
                        .and_then(|(a, b)| Some((hex_u16(a)?, hex_u16(b)?)))
                        .ok_or_else(|| err(n, FixtureErrorKind::Malformed("usb")))?;
                    if usb.is_some() {
                        return Err(err(n, FixtureErrorKind::Duplicate("usb")));
                    }
                    usb = Some(parsed);
                }
                "bcdDevice" => {
                    let v = hex_u16(rest)
                        .ok_or_else(|| err(n, FixtureErrorKind::Malformed("bcdDevice")))?;
                    set_once(&mut bcd, v, n, "bcdDevice")?;
                }
                "strings" => {
                    if strings_seen {
                        return Err(err(n, FixtureErrorKind::Duplicate("strings")));
                    }
                    strings_seen = true;
                    let bad = || err(n, FixtureErrorKind::Malformed("strings"));
                    let serde_json::Value::Object(obj) =
                        serde_json::from_str(rest).map_err(|_| bad())?
                    else {
                        return Err(bad());
                    };
                    let mut map: BTreeMap<String, String> = obj
                        .into_iter()
                        .filter_map(|(k, v)| match v {
                            serde_json::Value::String(v) => Some((k, v)),
                            _ => None,
                        })
                        .collect();
                    if let Some(old) = self.strings.get("product") {
                        match map.get("product") {
                            Some(new) if new != old => {
                                return Err(err(n, FixtureErrorKind::ProductConflict));
                            }
                            Some(_) => {}
                            None => {
                                map.insert("product".into(), old.clone());
                            }
                        }
                    }
                    self.strings = map;
                }
                "port" => {
                    if rest.is_empty() {
                        return Err(err(n, FixtureErrorKind::Malformed("port")));
                    }
                    set_once(&mut port, rest.to_owned(), n, "port")?;
                }
                "DESC" => {
                    if desc_seen {
                        return Err(err(n, FixtureErrorKind::Duplicate("DESC")));
                    }
                    desc_seen = true;
                    let declared: usize = rest
                        .strip_suffix("bytes")
                        .map(str::trim)
                        .and_then(|d| d.parse().ok())
                        .filter(|d| *d <= MAX_BLOB_BYTES)
                        .ok_or_else(|| err(n, FixtureErrorKind::Malformed("DESC")))?;
                    let (hn, hl) = it
                        .next()
                        .ok_or_else(|| err(n, FixtureErrorKind::MissingDescriptor))?;
                    let bytes = hex_bytes(hl)
                        .ok_or_else(|| err(hn, FixtureErrorKind::Malformed("DESC bytes")))?;
                    if bytes.len() != declared {
                        return Err(err(
                            hn,
                            FixtureErrorKind::DescriptorLength {
                                declared,
                                found: bytes.len(),
                            },
                        ));
                    }
                    self.descriptor = bytes;
                }
                "FEAT" | "INPUT" => {
                    let kind = kind_token(word).unwrap_or(ReportKind::Feature);
                    let (id, bytes) = report_line(rest, word, n)?;
                    let map = if kind == ReportKind::Feature {
                        &mut self.feature
                    } else {
                        &mut self.input
                    };
                    if map.insert(id, bytes).is_some() {
                        return Err(err(n, FixtureErrorKind::Duplicate("report")));
                    }
                }
                "ERR" => {
                    let bad = || err(n, FixtureErrorKind::Malformed("ERR"));
                    let (head, what) = rest.split_once(':').ok_or_else(bad)?;
                    let mut toks = head.split_whitespace();
                    let first = toks.next().ok_or_else(bad)?;
                    let (kind, id_tok) = match kind_token(first) {
                        Some(k) => (Some(k), toks.next().ok_or_else(bad)?),
                        None if hex_byte(first).is_some() => (Some(ReportKind::Feature), first),
                        // An unknown report kind word before the id.
                        None => (None, toks.next().ok_or_else(bad)?),
                    };
                    let id = hex_byte(id_tok).ok_or_else(bad)?;
                    if toks.next().is_some() {
                        return Err(bad());
                    }
                    let class = match what.trim() {
                        "stall" => Some(ErrKind::Stall),
                        "timeout" => Some(ErrKind::Timeout),
                        _ => None,
                    };
                    let (Some(kind), Some(class)) = (kind, class) else {
                        self.unknown_lines.push(t.to_owned());
                        continue;
                    };
                    if self.errors.insert((kind, id), class).is_some() {
                        return Err(err(n, FixtureErrorKind::Duplicate("ERR")));
                    }
                }
                "TIME" => {
                    let bad = || err(n, FixtureErrorKind::Malformed("TIME"));
                    let mut toks = rest.split_whitespace();
                    let ms: u64 = toks.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
                    let kind_tok = toks.next().ok_or_else(bad)?;
                    let id = toks.next().and_then(hex_byte).ok_or_else(bad)?;
                    if toks.next().is_some() {
                        return Err(bad());
                    }
                    let Some(kind) = kind_token(kind_tok) else {
                        self.unknown_lines.push(t.to_owned());
                        continue;
                    };
                    if self.timed.len() >= MAX_TIMED {
                        return Err(err(n, FixtureErrorKind::Limit("TIME lines")));
                    }
                    self.timed.push((ms, kind, id));
                }
                "NUT" => {
                    let bad = || err(n, FixtureErrorKind::Malformed("NUT"));
                    let mut toks = rest.split_whitespace();
                    let kind_tok = toks.next().ok_or_else(bad)?;
                    // A kind word of a later format: keep the line as is.
                    let Some(kind) = nut_kind_token(kind_tok) else {
                        self.unknown_lines.push(t.to_owned());
                        continue;
                    };
                    let report_id = toks.next().and_then(hex_byte).ok_or_else(bad)?;
                    let offset: u32 = toks.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
                    let size: u32 = toks.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
                    let value = toks
                        .next()
                        .filter(|v| nut_number(v).is_some())
                        .ok_or_else(bad)?;
                    let path = toks.next().ok_or_else(bad)?;
                    if toks.next().is_some() {
                        return Err(bad());
                    }
                    if self.nut.len() >= MAX_NUT {
                        return Err(err(n, FixtureErrorKind::Limit("NUT lines")));
                    }
                    self.nut.push(NutValue {
                        kind,
                        report_id,
                        offset,
                        size,
                        value: value.to_owned(),
                        path: path.to_owned(),
                    });
                }
                _ => self.unknown_lines.push(t.to_owned()),
            }
        }
        self.usb = usb;
        self.bcd_device = bcd;
        self.port = port;
        Ok(())
    }

    /// Write the dump in the `rupsd-dump v1` `hid` format.
    /// `parse(write(x)) == x` for every value this accepts; values that
    /// cannot be written faithfully are an error.
    pub fn write(&self) -> Result<String, WriteError> {
        let broken = |t: &str| t.contains(['\n', '\r']);
        if self.port.as_deref().is_some_and(broken) {
            return Err(WriteError::LineBreak("port"));
        }
        if self.comments.iter().any(|c| broken(c)) {
            return Err(WriteError::LineBreak("comment"));
        }
        if self.unknown_lines.iter().any(|u| broken(u)) {
            return Err(WriteError::LineBreak("unknown line"));
        }
        if let Some(c) = self.comments.iter().find(|c| !c.starts_with('#')) {
            return Err(WriteError::NotAComment(c.clone()));
        }
        let text = self.render();
        match Self::parse(&text) {
            Ok(back) if back == *self => Ok(text),
            _ => Err(WriteError::Unfaithful("fixture")),
        }
    }

    fn render(&self) -> String {
        let mut s = String::from("rupsd-dump v1\ndriver hid\n");
        for c in &self.comments {
            let _ = writeln!(s, "{c}");
        }
        if let Some((v, p)) = self.usb {
            let _ = writeln!(s, "usb {v:04x}:{p:04x}");
        }
        if let Some(b) = self.bcd_device {
            let _ = writeln!(s, "bcdDevice {b:#06x}");
        }
        if !self.strings.is_empty() {
            let json = serde_json::to_string(&self.strings).unwrap_or_default();
            let _ = writeln!(s, "strings {json}");
        }
        if let Some(p) = &self.port {
            let _ = writeln!(s, "port {p}");
        }
        if !self.descriptor.is_empty() {
            let _ = writeln!(s, "DESC {} bytes", self.descriptor.len());
            let _ = writeln!(s, "{}", hex_line(&self.descriptor));
        }
        for (id, b) in &self.feature {
            let _ = writeln!(s, "FEAT {id:02x}: {}", hex_line(b));
        }
        for (id, b) in &self.input {
            let _ = writeln!(s, "INPUT {id:02x}: {}", hex_line(b));
        }
        for ((kind, id), e) in &self.errors {
            let k = if *kind == ReportKind::Input {
                "INPUT "
            } else {
                ""
            };
            let e = if *e == ErrKind::Stall {
                "stall"
            } else {
                "timeout"
            };
            let _ = writeln!(s, "ERR {k}{id:02x}: {e}");
        }
        for (ms, kind, id) in &self.timed {
            let k = if *kind == ReportKind::Input {
                "INPUT"
            } else {
                "FEAT"
            };
            let _ = writeln!(s, "TIME {ms} {k} {id:02x}");
        }
        for v in &self.nut {
            let k = match v.kind {
                ReportKind::Input => "Input",
                ReportKind::Feature => "Feature",
                ReportKind::Output => "Output",
            };
            let _ = writeln!(
                s,
                "NUT {k} {:02x} {} {} {} {}",
                v.report_id, v.offset, v.size, v.value, v.path
            );
        }
        for u in &self.unknown_lines {
            let _ = writeln!(s, "{u}");
        }
        s
    }
}

fn report_line(rest: &str, word: &str, n: usize) -> Result<(u8, Vec<u8>), FixtureError> {
    let bad = || {
        err(
            n,
            FixtureErrorKind::Malformed(if word == "FEAT" { "FEAT" } else { "INPUT" }),
        )
    };
    let (id_tok, bytes) = rest.split_once(':').ok_or_else(bad)?;
    let id = hex_byte(id_tok.trim()).ok_or_else(bad)?;
    let bytes = hex_bytes(bytes).filter(|b| !b.is_empty()).ok_or_else(bad)?;
    let first = bytes.first().copied().unwrap_or(0);
    if first != id {
        return Err(err(n, FixtureErrorKind::ReportIdMismatch { id, first }));
    }
    Ok((id, bytes))
}

fn hex_line(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len().saturating_mul(3));
    for (i, x) in b.iter().enumerate() {
        if i > 0 {
            s.push(' ');
        }
        let _ = write!(s, "{x:02x}");
    }
    s
}

// ---------------------------------------------------------------------------
// NUT `usbhid-ups` debug-log importer.
// ---------------------------------------------------------------------------

/// Header comment of an imported fixture.
pub const NUT_IMPORT_COMMENT: &str = "# imported from a NUT usbhid-ups debug log, see SOURCE.md";

/// Options of [`import_nut_log`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NutImportOptions {
    /// Keep the serial number string (for garbage serials only: fixtures
    /// carry no real serials).
    pub keep_serial: bool,
}

/// A fixture made from a NUT debug log, with what the importer left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NutImport {
    pub fixture: HidFixture,
    pub warnings: Vec<String>,
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// First whitespace-separated token and the text after it.
fn token(s: &str) -> (&str, &str) {
    let s = s.trim_start();
    s.split_once(char::is_whitespace).unwrap_or((s, ""))
}

/// `0.035269`: digits, a dot, digits.
fn is_timestamp(t: &str) -> bool {
    t.split_once('.').is_some_and(|(a, b)| {
        !a.is_empty()
            && !b.is_empty()
            && a.bytes().all(|c| c.is_ascii_digit())
            && b.bytes().all(|c| c.is_ascii_digit())
    })
}

/// `usbhid-ups[123]:` or `nut-driver@ups1[609]:`.
fn is_program(t: &str) -> bool {
    t.strip_suffix("]:")
        .and_then(|p| p.rsplit_once('['))
        .is_some_and(|(name, pid)| {
            !name.is_empty() && !pid.is_empty() && pid.bytes().all(|c| c.is_ascii_digit())
        })
}

/// `[D3]`, `[D1:ups]`, `[D3:ups1]` removed from the start of `s`.
fn strip_tag(s: &str) -> Option<&str> {
    let rest = s.strip_prefix("[D")?;
    let end = rest.find(']')?;
    let inner = rest.get(..end)?;
    let (level, name) = inner.split_once(':').unwrap_or((inner, ""));
    if level.is_empty() || !level.bytes().all(|c| c.is_ascii_digit()) || name.contains(' ') {
        return None;
    }
    rest.get(end.checked_add(1)?..)
}

/// One known prefix removed from the start of `s`, if there is one.
fn strip_one_prefix(s: &str) -> Option<&str> {
    let (first, rest) = token(s);
    if MONTHS.contains(&first) {
        // `Sep 05 18:56:44 host prog[pid]:`
        let (day, rest) = token(rest);
        let (time, rest) = token(rest);
        let (_host, rest) = token(rest);
        let (prog, rest) = token(rest);
        let ok = !day.is_empty()
            && day.bytes().all(|c| c.is_ascii_digit())
            && time.contains(':')
            && prog.ends_with(':');
        return ok.then_some(rest);
    }
    if is_program(first) || is_timestamp(first) {
        return Some(rest);
    }
    // rsyslog escapes the tab after the timestamp as `#011` (octal), so the
    // timestamp and the tag form one token: `0.024139#011[D3:181672]`.
    if let Some((ts, after)) = s.trim_start().split_once("#011")
        && is_timestamp(ts)
    {
        return Some(after);
    }
    strip_tag(s.trim_start())
}

/// The payload of a log line: journald or syslog prefix, timestamp and
/// debug tag removed, surrounding whitespace and Markdown bold markers
/// (`**`, seen in a log pasted into an issue comment) trimmed.
fn payload(line: &str) -> &str {
    let mut s = line.trim().trim_matches('*').trim();
    for _ in 0..4 {
        match strip_one_prefix(s) {
            Some(rest) => s = rest.trim().trim_matches('*').trim(),
            None => break,
        }
    }
    s.trim_matches('*').trim()
}

/// `(N bytes) => hex...` after a keyword: N and the hex text.
fn sized_hex(s: &str) -> Option<(usize, &str)> {
    let rest = s.trim_start().strip_prefix('(')?;
    let (n, rest) = rest.split_once(" bytes)")?;
    let n: usize = n.trim().parse().ok()?;
    let hex = rest.trim_start().strip_prefix("=>")?;
    Some((n, hex))
}

/// Append the hex bytes of `s` to `out`, stopping one byte past `declared`
/// (enough to tell a line holds more than declared). `None` on a token that
/// is not a hex byte.
fn log_hex(s: &str, out: &mut Vec<u8>, declared: usize) -> Option<()> {
    for tok in s.split_whitespace() {
        if out.len() > declared {
            break;
        }
        out.push(hex_byte(tok)?);
    }
    Some(())
}

/// A continuation line: only hex bytes after the prefix.
fn is_hex_line(p: &str) -> bool {
    !p.is_empty()
        && p.split_whitespace()
            .all(|t| t.len() == 2 && hex_byte(t).is_some())
}

/// Skipped everywhere: blank lines and Markdown code fences.
fn is_filler(p: &str) -> bool {
    p.is_empty() || p.starts_with("```")
}

/// A `(N bytes) => ...` block, wrapped over continuation lines starting
/// after line index `start`. Returns the bytes and the index of the last
/// line used; `None` when the first line holds a token that is not hex.
fn read_block(
    lines: &[(usize, &str)],
    start: usize,
    declared: usize,
    first: &str,
) -> Option<(Vec<u8>, usize)> {
    let mut out = Vec::new();
    log_hex(first, &mut out, declared)?;
    let mut last = start;
    let mut i = start;
    while out.len() < declared {
        i = i.saturating_add(1);
        let Some((_, raw)) = lines.get(i) else { break };
        let p = payload(raw);
        if is_filler(p) {
            continue;
        }
        if !is_hex_line(p) {
            break;
        }
        last = i;
        log_hex(p, &mut out, declared)?;
    }
    Some((out, last))
}

/// A `Path:` line, after the keyword.
enum PathLine {
    Value(NutValue),
    Output,
    /// Well formed up to `Size` and nothing after it: NUT could not read
    /// the report (a vendor report too long for its buffer).
    NoValue,
    Bad,
}

/// `X, Type: T, ReportID: 0xNN, Offset: n, Size: n, Value: v`.
fn path_line(s: &str) -> PathLine {
    let Some((path, rest)) = s.split_once(", Type: ") else {
        return PathLine::Bad;
    };
    let mut fields = rest.split(", ");
    let kind = fields.next().unwrap_or("");
    let mut get = |key: &str| {
        fields
            .next()
            .and_then(|f| f.strip_prefix(key))
            .map(str::trim)
    };
    let id = get("ReportID: ")
        .and_then(|v| v.strip_prefix("0x"))
        .and_then(hex_byte);
    let offset = get("Offset: ").and_then(|v| v.parse::<u32>().ok());
    let size = get("Size: ").and_then(|v| v.parse::<u32>().ok());
    let path = path.trim();
    let value = fields.next();
    let well_formed = !path.is_empty() && !path.contains(char::is_whitespace);
    if value.is_none() && well_formed && id.is_some() && offset.is_some() && size.is_some() {
        return if kind == "Output" {
            PathLine::Output
        } else {
            PathLine::NoValue
        };
    }
    let value = value
        .and_then(|f| f.strip_prefix("Value: "))
        .map(str::trim)
        .filter(|v| nut_number(v).is_some());
    let (Some(report_id), Some(offset), Some(size), Some(value)) = (id, offset, size, value) else {
        return PathLine::Bad;
    };
    if path.is_empty() || path.contains(char::is_whitespace) || fields.next().is_some() {
        return PathLine::Bad;
    }
    let kind = match kind {
        "Output" => return PathLine::Output,
        k => match nut_kind_token(k) {
            Some(k) => k,
            None => return PathLine::Bad,
        },
    };
    PathLine::Value(NutValue {
        kind,
        report_id,
        offset,
        size,
        value: value.to_owned(),
        path: path.to_owned(),
    })
}

/// The device lines NUT prints for each USB device it looks at.
#[derive(Debug, Default, Clone)]
struct Device {
    vid: Option<u16>,
    pid: Option<u16>,
    bcd: Option<u16>,
    strings: BTreeMap<String, String>,
}

impl Device {
    /// One `- Key: value` line; false when `p` is not one we read. NUT
    /// prints `unknown` for a string the device lacks.
    fn line(&mut self, p: &str) -> bool {
        let Some((key, value)) = p.strip_prefix("- ").and_then(|r| r.split_once(": ")) else {
            return false;
        };
        let value = value.trim();
        let name = match key {
            "VendorID" => {
                self.vid = hex_u16(value);
                return true;
            }
            "ProductID" => {
                self.pid = hex_u16(value);
                return true;
            }
            "Device release number" => {
                self.bcd = hex_u16(value);
                return true;
            }
            "Manufacturer" => "manufacturer",
            "Product" => "product",
            "Serial Number" => "serial",
            _ => return false,
        };
        if value != "unknown" && !value.is_empty() {
            self.strings.insert(name.to_owned(), value.to_owned());
        }
        true
    }
}

/// `... accepted HID device '...' (051d/0002)` from NUT's WinHID backend.
fn winhid_usb(p: &str) -> Option<(u16, u16)> {
    let inner = p.trim_end().strip_suffix(')')?;
    let (_, ids) = inner.rsplit_once('(')?;
    let (v, d) = ids.split_once('/')?;
    Some((hex_u16(v)?, hex_u16(d)?))
}

fn count_warning(warnings: &mut Vec<String>, n: usize, what: &str) {
    if n > 0 {
        warnings.push(format!("{n} {what}"));
    }
}

/// What the line loop of [`import_nut_log`] collects.
#[derive(Default)]
struct LogScan {
    descriptor: Option<Vec<u8>>,
    size_hint: Option<String>,
    current: Device,
    matched: Option<Device>,
    winhid: Option<(u16, u16)>,
    /// Every report snapshot, in order: `(id, bytes)`.
    reports: Vec<(u8, Vec<u8>)>,
    /// Last polled snapshot per id (a `get`, a short read of one, or a
    /// `buf` after one), index into `reports`.
    polled: BTreeMap<u8, usize>,
    /// Last interrupt snapshot per id (an `int`, a short read of one, or a
    /// `buf` after one), index into `reports`.
    interrupt: BTreeMap<u8, usize>,
    /// How NUT last refilled its buffer of each id.
    refill: BTreeMap<u8, Refill>,
    /// Ids whose NUT buffer holds padding after a short or unexplained
    /// read: `buf` lines are ignored until the next `get` or `int`. The
    /// value is the snapshot of what the device sent, when known.
    padded: BTreeMap<u8, Option<usize>>,
    /// `expected X bytes, but got Y` of the line before a `Report[err]`.
    read_note: Option<(Refill, usize, usize)>,
    /// The report line right before the next line: `(id, index, real
    /// length)`; the length is set when NUT's buffer is padded past it.
    last_report: Option<(u8, usize, Option<usize>)>,
    /// Path values with the index of the report they were decoded from.
    paths: Vec<(NutValue, usize)>,
    /// `Report[err]` lines not used (long or unexplained reads), by id.
    err_ids: BTreeMap<u8, usize>,
    /// Short reads kept as the device sent them, by id.
    short_ids: BTreeMap<u8, usize>,
    padded_bufs: usize,
    padding_paths: usize,
    unpaired: usize,
    outputs: usize,
    no_value: usize,
    unparsed: usize,
    empty: usize,
    other_kinds: usize,
    /// `Report Descriptor:` lines not in NUT's shape and without hex.
    foreign_descriptors: usize,
}

/// How NUT refilled its report buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refill {
    /// A GET_REPORT (`Report[get]`, `refresh_report_buffer`).
    Get,
    /// An interrupt read (`Report[int]`, `file_report_buffer`).
    Int,
}

/// `refresh_report_buffer: expected 5 bytes, but got 3 instead`.
fn read_note(p: &str) -> Option<(Refill, usize, usize)> {
    let (refill, rest) = if let Some(at) = p.find("refresh_report_buffer: expected ") {
        (Refill::Get, p.get(at.saturating_add(32)..)?)
    } else if let Some(at) = p.find("file_report_buffer: expected ") {
        (Refill::Int, p.get(at.saturating_add(29)..)?)
    } else {
        return None;
    };
    let (exp, rest) = rest.split_once(" bytes, but got ")?;
    let (got, _) = token(rest);
    Some((refill, exp.trim().parse().ok()?, got.parse().ok()?))
}

fn bump(n: &mut usize) {
    *n = n.saturating_add(1);
}

impl LogScan {
    /// Handle the line at index `i` (payload `p`, number `n`). Returns the
    /// index of the last line it used.
    fn line(
        &mut self,
        lines: &[(usize, &str)],
        i: usize,
        n: usize,
        p: &str,
    ) -> Result<usize, FixtureError> {
        if let Some(at) = p.find("Report Descriptor: (") {
            let rest = p.get(at.saturating_add(19)..).unwrap_or("");
            let bad = || err(n, FixtureErrorKind::Malformed("Report Descriptor"));
            let Some((declared, hex)) = sized_hex(rest) else {
                // Not NUT's `(N bytes) =>` shape (pasted `lsusb -v`
                // output, say): with no hex on the line it is not a
                // descriptor at all.
                let nut_shaped = rest
                    .trim_start()
                    .strip_prefix('(')
                    .and_then(|r| r.split_once(" bytes)"))
                    .is_some_and(|(n, _)| n.trim().parse::<usize>().is_ok());
                if nut_shaped || rest.split_whitespace().any(|t| hex_byte(t).is_some()) {
                    return Err(bad());
                }
                bump(&mut self.foreign_descriptors);
                return Ok(i);
            };
            if declared > MAX_BLOB_BYTES {
                return Err(err(n, FixtureErrorKind::Limit("report descriptor")));
            }
            let (bytes, last) = read_block(lines, i, declared, hex).ok_or_else(bad)?;
            if bytes.len() != declared {
                let read = bytes.len();
                return Err(err(n, FixtureErrorKind::ShortDescriptor { declared, read }));
            }
            match &self.descriptor {
                None => self.descriptor = Some(bytes),
                Some(first) if *first == bytes => {}
                Some(_) => return Err(err(n, FixtureErrorKind::DescriptorConflict)),
            }
            return Ok(last);
        }
        if let Some(at) = p.find("Report[") {
            return self.report(lines, i, n, p.get(at.saturating_add(7)..).unwrap_or(""));
        }
        if let Some(at) = p.find("Path: ") {
            match path_line(p.get(at.saturating_add(6)..).unwrap_or("")) {
                PathLine::Value(v) => match self.last_report {
                    Some((id, idx, real)) if id == v.report_id => {
                        // Bits after the id byte the device really sent.
                        let have = real.map(|r| r.saturating_sub(1).saturating_mul(8));
                        let end =
                            usize::try_from(v.offset.saturating_add(v.size)).unwrap_or(usize::MAX);
                        if have.is_some_and(|h| end > h) {
                            bump(&mut self.padding_paths);
                        } else {
                            self.paths.push((v, idx));
                        }
                    }
                    _ => bump(&mut self.unpaired),
                },
                PathLine::Output => bump(&mut self.outputs),
                PathLine::NoValue => bump(&mut self.no_value),
                PathLine::Bad => bump(&mut self.unparsed),
            }
            return Ok(i);
        }
        if let Some(note) = read_note(p) {
            self.read_note = Some(note);
            return Ok(i);
        }
        if self.matched.is_none() {
            if p.starts_with("- VendorID:") {
                self.current = Device::default();
            }
            if self.current.line(p) {
                return Ok(i);
            }
            if p.starts_with("Device matches") {
                self.matched = Some(self.current.clone());
                return Ok(i);
            }
        }
        if let Some(at) = p.find("Report Descriptor size = ") {
            if self.size_hint.is_none() {
                self.size_hint = p.get(at..).map(str::to_owned);
            }
        } else if self.winhid.is_none() && p.contains("accepted HID device") {
            self.winhid = winhid_usb(p);
        }
        Ok(i)
    }

    /// `get]: (N bytes) => ...` (after `Report[`).
    fn report(
        &mut self,
        lines: &[(usize, &str)],
        i: usize,
        n: usize,
        rest: &str,
    ) -> Result<usize, FixtureError> {
        let bad = || err(n, FixtureErrorKind::Malformed("Report"));
        let (kind, rest) = rest.split_once("]:").ok_or_else(bad)?;
        let (declared, hex) = sized_hex(rest).ok_or_else(bad)?;
        if declared > MAX_BLOB_BYTES {
            return Err(err(n, FixtureErrorKind::Limit("report")));
        }
        let (bytes, last) = read_block(lines, i, declared, hex).ok_or_else(bad)?;
        if bytes.len() != declared {
            let found = bytes.len();
            return Err(err(n, FixtureErrorKind::ReportLength { declared, found }));
        }
        self.last_report = None;
        let note = self.read_note.take();
        let Some(&id) = bytes.first() else {
            bump(&mut self.empty);
            return Ok(last);
        };
        let mut real = None;
        let refill = match kind {
            "get" => Refill::Get,
            "int" => Refill::Int,
            "buf" => match self.padded.get(&id) {
                // NUT's copy is a short read padded with zeros: pair the
                // paths with what the device sent instead.
                Some(snap) => {
                    bump(&mut self.padded_bufs);
                    if let Some(idx) = *snap {
                        let len = self.reports.get(idx).map_or(0, |(_, b)| b.len());
                        self.last_report = Some((id, idx, Some(len)));
                    }
                    return Ok(last);
                }
                None => self.refill.get(&id).copied().unwrap_or(Refill::Get),
            },
            "err" => match note {
                Some((refill, expected, got)) if got < expected && got == bytes.len() => {
                    bump(self.short_ids.entry(id).or_insert(0));
                    real = Some(got);
                    refill
                }
                Some((refill, _, _)) => {
                    // A long read: NUT keeps the expected prefix, and the
                    // `buf` lines after it are that prefix.
                    self.refill.insert(id, refill);
                    self.padded.remove(&id);
                    bump(self.err_ids.entry(id).or_insert(0));
                    return Ok(last);
                }
                None => {
                    self.padded.insert(id, None);
                    bump(self.err_ids.entry(id).or_insert(0));
                    return Ok(last);
                }
            },
            "set" => return Ok(last),
            _ => {
                bump(&mut self.other_kinds);
                return Ok(last);
            }
        };
        let idx = self.reports.len();
        // A `buf` is a copy of NUT's buffer and changes neither.
        if kind != "buf" {
            self.refill.insert(id, refill);
            if real.is_some() {
                self.padded.insert(id, Some(idx));
            } else {
                self.padded.remove(&id);
            }
        }
        let slot = match refill {
            Refill::Get => &mut self.polled,
            Refill::Int => &mut self.interrupt,
        };
        slot.insert(id, idx);
        self.reports.push((id, bytes));
        self.last_report = Some((id, idx, real));
        Ok(last)
    }
}

/// Turn a NUT `usbhid-ups` debug log (`-DDD`) into a `hid` fixture plus
/// the values NUT decoded (`NUT` lines), and warnings on what was left out.
///
/// - Prefixes (journald or syslog, timestamp, `[Dn]` or `[Dn:name]` tag,
///   rsyslog's `#011` for the tab after the timestamp) are removed before
///   matching, on continuation lines too; blank lines and code fences are skipped.
/// - The first `Report Descriptor: (N bytes) =>` block is the descriptor; a
///   later one that differs is an error, as is one with fewer than N bytes.
///   A report line whose byte count is not N is an error. A
///   `Report Descriptor: (` line not in that form and without hex on it
///   (pasted `lsusb -v` output) is skipped with a warning.
/// - At most one snapshot per report id and kind: the last polled one and
///   the last interrupt one. `Report[get]` is polled, `Report[int]`
///   interrupt, and a `Report[buf]` (a copy of NUT's buffer) counts as
///   whichever refilled that buffer last. A polled report is `FEAT` when
///   the descriptor declares that id as a Feature report (or there is no
///   descriptor to ask), else `INPUT`; an interrupt one is `INPUT`. When
///   both land on `INPUT`, the polled one wins; so one id carries a `FEAT`
///   and an `INPUT` line only when it was read both ways.
/// - A short read (`Report[err]` after NUT's `expected X bytes, but got Y`
///   with Y < X) is kept as the bytes the device sent, so replay serves a
///   short report. NUT pads its buffer with zeros; the `buf` lines after it
///   are ignored until the next `get` or `int` of that id, and a path
///   decoded from the padding is dropped. A long read, an `err` with no
///   such line and `Report[set]` are not kept. The log never says stall or
///   timeout, so there is no `ERR` line.
/// - A `Path:` line pairs with the report line right before it when the ids
///   agree, else it is dropped. It is kept when the bytes it was decoded
///   from equal the kept snapshot of its own `Type:` (the other kind's
///   when that id has none of its own); the last one per field and path
///   wins.
/// - Identity comes from the device block NUT matched (`- VendorID:` up to
///   `Device matches`), else the WinHID open line. The serial is dropped
///   unless `opts.keep_serial`. Nothing else of the log is copied.
pub fn import_nut_log(text: &str, opts: NutImportOptions) -> Result<NutImport, FixtureError> {
    if text.len() > MAX_TEXT_BYTES {
        return Err(err(0, FixtureErrorKind::TooLarge));
    }
    let lines: Vec<(usize, &str)> = text
        .lines()
        .enumerate()
        .map(|(i, l)| (i.saturating_add(1), l))
        .collect();
    let mut scan = LogScan::default();
    let mut i = 0usize;
    while let Some(&(n, raw)) = lines.get(i) {
        let p = payload(raw);
        if !is_filler(p) {
            i = scan.line(&lines, i, n, p)?;
        }
        i = i.saturating_add(1);
    }
    scan.finish(opts)
}

impl LogScan {
    fn finish(self, opts: NutImportOptions) -> Result<NutImport, FixtureError> {
        let mut warnings = Vec::new();
        let dev = self.matched.unwrap_or(self.current);
        let mut fx = HidFixture {
            comments: vec![NUT_IMPORT_COMMENT.to_owned()],
            usb: dev.vid.zip(dev.pid).or(self.winhid),
            bcd_device: dev.bcd,
            strings: dev.strings,
            ..HidFixture::default()
        };
        if !opts.keep_serial && fx.strings.remove("serial").is_some() {
            warnings.push("serial number dropped".to_owned());
        }
        let parsed = match &self.descriptor {
            Some(d) => match crate::descriptor::parse(d) {
                Ok(p) => Some(p),
                Err(e) => {
                    warnings.push(format!(
                        "descriptor does not parse ({e}): reports kept as FEAT"
                    ));
                    None
                }
            },
            None => {
                let hint = self
                    .size_hint
                    .map_or_else(String::new, |h| format!(" (the log says {h})"));
                warnings.push(format!("no report descriptor hex in the log{hint}"));
                None
            }
        };
        fx.descriptor = self.descriptor.unwrap_or_default();

        // Index into `reports` of the kept snapshot per id, by section.
        let mut kept_feature: BTreeMap<u8, usize> = BTreeMap::new();
        let mut kept_input: BTreeMap<u8, usize> = BTreeMap::new();
        for (&id, &idx) in &self.polled {
            let feature = parsed
                .as_ref()
                .is_none_or(|d| d.report_len_bytes(ReportKind::Feature, id).is_some());
            if let Some((_, b)) = self.reports.get(idx) {
                let (map, kept) = if feature {
                    (&mut fx.feature, &mut kept_feature)
                } else {
                    (&mut fx.input, &mut kept_input)
                };
                map.insert(id, b.clone());
                kept.insert(id, idx);
            }
        }
        for (&id, &idx) in &self.interrupt {
            if kept_input.contains_key(&id) {
                continue;
            }
            if let Some((_, b)) = self.reports.get(idx) {
                fx.input.insert(id, b.clone());
                kept_input.insert(id, idx);
            }
        }

        let mut values: BTreeMap<(u8, ReportKind, u32, u32, String), NutValue> = BTreeMap::new();
        let mut stale = 0usize;
        for (v, idx) in self.paths {
            let (own, other) = if v.kind == ReportKind::Input {
                (&kept_input, &kept_feature)
            } else {
                (&kept_feature, &kept_input)
            };
            let same = own
                .get(&v.report_id)
                .or_else(|| other.get(&v.report_id))
                .and_then(|k| self.reports.get(*k))
                .zip(self.reports.get(idx))
                .is_some_and(|((_, a), (_, b))| a == b);
            if !same {
                bump(&mut stale);
                continue;
            }
            values.insert((v.report_id, v.kind, v.offset, v.size, v.path.clone()), v);
        }
        if values.len() > MAX_NUT {
            return Err(err(0, FixtureErrorKind::Limit("NUT lines")));
        }
        fx.nut = values.into_values().collect();

        let by_id = |m: &BTreeMap<u8, usize>| {
            let total = m.values().fold(0usize, |a, b| a.saturating_add(*b));
            let ids: Vec<String> = m.keys().map(|id| format!("{id:02x}")).collect();
            (total, ids.join(" "))
        };
        if !self.short_ids.is_empty() {
            let (total, ids) = by_id(&self.short_ids);
            warnings.push(format!(
                "{total} short reads (Report[err], reports {ids}) kept as the device sent them"
            ));
        }
        if !self.err_ids.is_empty() {
            let (total, ids) = by_id(&self.err_ids);
            warnings.push(format!(
                "{total} Report[err] lines ignored (reports {ids}): long or unexplained reads"
            ));
        }
        let w = &mut warnings;
        count_warning(
            w,
            self.padded_bufs,
            "Report[buf] lines of zero-padded buffers ignored",
        );
        count_warning(
            w,
            self.padding_paths,
            "Path lines decoded from NUT's zero padding dropped",
        );
        count_warning(
            w,
            self.unpaired,
            "Path lines without a report of their id right before them dropped",
        );
        count_warning(
            w,
            stale,
            "Path lines decoded from bytes other than the kept snapshot dropped",
        );
        count_warning(w, self.outputs, "Path lines of type Output dropped");
        count_warning(
            w,
            self.no_value,
            "Path lines without a value (NUT could not read the report) skipped",
        );
        count_warning(w, self.unparsed, "Path lines not understood, skipped");
        count_warning(w, self.empty, "empty Report lines skipped");
        count_warning(
            w,
            self.other_kinds,
            "Report lines of an unknown kind skipped",
        );
        count_warning(
            w,
            self.foreign_descriptors,
            "Report Descriptor lines not in NUT's form and without hex skipped",
        );
        Ok(NutImport {
            fixture: fx,
            warnings,
        })
    }
}
