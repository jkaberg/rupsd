//! First driver: USB HID Power Device Class.
//!
//! Device descriptors and reports are hostile input, so this crate denies
//! the panicking and unchecked-arithmetic lints.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

pub mod codec;
pub mod descriptor;
pub mod discover;
pub mod driver;
pub mod dump;
#[doc(hidden)]
pub mod fake;
pub mod fixture;
#[doc(hidden)]
pub mod fuzz_bodies;
pub mod nusb_transport;
pub mod patch;
pub mod path;
pub mod profiles;
pub mod readout;
pub mod record;
pub mod replay;
pub mod reset;
pub mod sim;
pub mod skip;
pub mod tick;
pub mod transport;
pub mod write;
