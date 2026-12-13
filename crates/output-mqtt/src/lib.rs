//! First output: MQTT with Home Assistant discovery.
#![forbid(unsafe_code)]

pub mod adapter;
pub(crate) mod cleanup;
pub mod client;
pub mod commands;
pub mod discovery;
mod keys;
pub mod payload;
pub mod publisher;
pub mod tls;
pub mod topics;

pub use keys::key_specs;
