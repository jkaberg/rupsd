//! Turn a NUT `usbhid-ups` debug log into a `rupsd-dump v1` fixture.
//! A development tool, not part of `rupsd`.
//!
//! ```text
//! cargo run -p rupsd-driver-hid --example import-nut -- <log> <out-dir> \
//!     [--name <file>] [--force] [--keep-serial]
//! ```
//!
//! Writes `<out-dir>/<file>` (default `replay.dump`, creating `<out-dir>`
//! if needed) and prints VID:PID, the descriptor size,
//! the report and path counts and the importer's warnings. It refuses a log
//! without a report descriptor and never overwrites a file without
//! `--force`. `--keep-serial` keeps the serial string (garbage serials
//! only). The log is read as UTF-8 with invalid bytes replaced.
use std::path::PathBuf;
use std::process::ExitCode;

use rupsd_driver_hid::fixture::{MAX_TEXT_BYTES, NutImportOptions, import_nut_log};

const USAGE: &str = "usage: import-nut <log> <out-dir> [--name <file>] [--force] [--keep-serial]";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("import-nut: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut force = false;
    let mut opts = NutImportOptions::default();
    let mut name = String::from("replay.dump");
    let mut paths = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--name" => {
                name = args
                    .next()
                    .ok_or_else(|| format!("--name needs a file name\n{USAGE}"))?;
                if name.is_empty() || name.contains(['/', '\\']) {
                    return Err(format!("--name takes a plain file name, not {name:?}"));
                }
            }
            "--force" => force = true,
            "--keep-serial" => opts.keep_serial = true,
            "-h" | "--help" => return Err(USAGE.into()),
            s if s.starts_with("--") => return Err(format!("unknown option {s}\n{USAGE}")),
            _ => paths.push(PathBuf::from(a)),
        }
    }
    let [log, out_dir] = paths.as_slice() else {
        return Err(USAGE.into());
    };
    let bytes = std::fs::read(log).map_err(|e| format!("{}: {e}", log.display()))?;
    if bytes.len() > MAX_TEXT_BYTES {
        return Err(format!(
            "{}: larger than {MAX_TEXT_BYTES} bytes; cut the log to the part with the \
             report descriptor and one poll",
            log.display()
        ));
    }
    let text = String::from_utf8_lossy(&bytes);
    let import = import_nut_log(&text, opts).map_err(|e| format!("{}: {e}", log.display()))?;
    let f = &import.fixture;
    match f.usb {
        Some((v, p)) => println!("usb {v:04x}:{p:04x}"),
        None => println!("usb unknown"),
    }
    println!("descriptor {} bytes", f.descriptor.len());
    println!(
        "reports {} feature, {} input; paths {}",
        f.feature.len(),
        f.input.len(),
        f.nut.len()
    );
    for w in &import.warnings {
        println!("warning: {w}");
    }
    if f.descriptor.is_empty() {
        return Err("the log holds no report descriptor: no fixture written".into());
    }
    let text = f
        .write()
        .map_err(|e| format!("cannot write the fixture: {e}"))?;
    std::fs::create_dir_all(out_dir).map_err(|e| format!("{}: {e}", out_dir.display()))?;
    let out = out_dir.join(&name);
    let mut open = std::fs::OpenOptions::new();
    open.write(true);
    if force {
        open.create(true).truncate(true);
    } else {
        open.create_new(true);
    }
    let mut file = open.open(&out).map_err(|e| match e.kind() {
        std::io::ErrorKind::AlreadyExists => format!("{} exists (use --force)", out.display()),
        _ => format!("{}: {e}", out.display()),
    })?;
    std::io::Write::write_all(&mut file, text.as_bytes())
        .map_err(|e| format!("{}: {e}", out.display()))?;
    println!("wrote {}", out.display());
    Ok(())
}
