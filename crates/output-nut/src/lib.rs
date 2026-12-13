//! Output: a read-only NUT-protocol server. The
//! output only receives device snapshots, so nothing here can hold up the
//! policy loop.
#![forbid(unsafe_code)]

pub mod config;
mod keys;
pub mod logins;
pub mod proto;
pub mod server;
pub mod status;
mod sync;
mod wire;

pub use config::{Cidr, Limits, NutConfig, Users, parse_users};
pub use keys::{MAX_HOSTSYNC, key_specs};
pub use logins::FsdCounts;
pub use server::{NutHandle, NutServer, bind};
pub use status::Overlay;
pub use sync::host_sync;
