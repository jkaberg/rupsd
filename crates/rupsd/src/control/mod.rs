//! Control socket: NDJSON server, the request handler
//! and the CLI client.

pub mod client;
pub mod requests;
pub mod server;

use serde_json::{Value, json};
use tokio::sync::oneshot;

/// Protocol version carried in every request and response.
pub const VERSION: u64 = 1;
/// Default socket path.
pub const DEFAULT_SOCKET: &str = "/run/rupsd/rupsd.sock";

/// Error codes of the control socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    BadRequest,
    UnsupportedVersion,
    NoSuchDevice,
    NotPermitted,
    Busy,
    /// `reload` found `rupsd.yaml` unusable; nothing changed.
    ConfigInvalid,
    Internal,
    /// A device command the gate refused: the reason code itself
    /// (`unknown_command`, `not_offered`, `device_offline`,
    /// `busy`, `write_failed`).
    Refused(&'static str),
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BadRequest => "bad_request",
            Self::UnsupportedVersion => "unsupported_version",
            Self::NoSuchDevice => "no_such_device",
            Self::NotPermitted => "not_permitted",
            Self::Busy => "busy",
            Self::ConfigInvalid => "config_invalid",
            Self::Internal => "internal",
            Self::Refused(reason) => reason,
        }
    }
}

/// `{"v":1,"id":..,"ok":true,"result":..}`
pub fn ok_response(id: &Value, result: Value) -> Value {
    json!({"v": VERSION, "id": id, "ok": true, "result": result})
}

/// `{"v":1,"id":..,"ok":false,"error":{"code":..,"msg":..}}`
pub fn err_response(id: &Value, code: ErrorCode, msg: &str) -> Value {
    json!({"v": VERSION, "id": id, "ok": false,
           "error": {"code": code.as_str(), "msg": msg}})
}

/// Why the handler said no.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: ErrorCode,
    pub msg: String,
}

/// Reply channel of a daemon request.
pub type Reply = oneshot::Sender<Result<(), Refusal>>;

/// The only ops that change the daemon.
#[derive(Debug)]
pub enum H8Request {
    Shutdown {
        reason: Option<String>,
        uid: Option<u32>,
        reply: Reply,
    },
    SourceForget {
        name: String,
        uid: Option<u32>,
        reply: Reply,
    },
}

#[cfg(test)]
pub(crate) mod testutil {
    use std::path::{Path, PathBuf};

    /// A per-test temp dir under `std::env::temp_dir()`, removed on drop.
    pub struct Dir(PathBuf);
    impl Dir {
        pub fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("rupsd-ctl-{}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        pub fn path(&self) -> &Path {
            &self.0
        }
        pub fn sock(&self) -> PathBuf {
            self.0.join("rupsd.sock")
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}
