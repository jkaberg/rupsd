//! The OS touchpoints of the runtimes behind one small trait, so every
//! test runs against a fake.

use std::io;
use std::path::{Path, PathBuf};

/// Env vars, files, a directory write test and datagram sending.
pub trait Sys: Send + Sync + std::fmt::Debug {
    fn env(&self, key: &str) -> Option<String>;
    fn read_to_string(&self, path: &Path) -> io::Result<String>;
    fn exists(&self, path: &Path) -> bool;
    fn is_dir(&self, path: &Path) -> bool;
    /// Symlinks resolved.
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf>;
    fn pid(&self) -> u32;
    /// Creates and removes a probe file in `dir`.
    fn write_test(&self, dir: &Path) -> io::Result<()>;
    /// One datagram to a socket path, or `@name` for an abstract socket.
    fn send_datagram(&self, addr: &str, data: &[u8]) -> io::Result<()>;
}

/// The real thing.
#[derive(Debug, Clone, Copy, Default)]
pub struct RealSys;

impl Sys for RealSys {
    fn env(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }

    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        std::fs::read_to_string(path)
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        std::fs::canonicalize(path)
    }

    fn pid(&self) -> u32 {
        std::process::id()
    }

    fn write_test(&self, dir: &Path) -> io::Result<()> {
        let probe = dir.join(format!(".rupsd-write-test-{}", std::process::id()));
        std::fs::write(&probe, b"ok")?;
        std::fs::remove_file(&probe)
    }

    fn send_datagram(&self, addr: &str, data: &[u8]) -> io::Result<()> {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{SocketAddr, UnixDatagram};
        let sock = UnixDatagram::unbound()?;
        // A full or stuck receiver must not block the policy loop.
        sock.set_nonblocking(true)?;
        let target = match addr.strip_prefix('@') {
            Some(name) => SocketAddr::from_abstract_name(name.as_bytes())?,
            None => SocketAddr::from_pathname(addr)?,
        };
        sock.send_to_addr(data, &target)?;
        Ok(())
    }
}
