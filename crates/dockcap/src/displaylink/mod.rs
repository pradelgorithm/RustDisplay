//! Partial DisplayLink protocol recovered from Manager 17.0.24, implemented in Rust.
//!
//! Rust parsing/encoding, USB startup and authenticated control, without a vendor library.
//! Ridge strip/frame encoding and decoder-arm assembly work offline. Video
//! submission has user-confirmed Dell output; firmware flashing is not implemented.
//! See `docs/displaylink-protocol.md` for source addresses and unresolved layers.
#![forbid(unsafe_code)]

mod auth;
// Keep the established driver API; codec implementations have a single owner.
pub use dockcap_codec as codec;
pub mod control;
pub mod edid;
pub mod firmware;
#[cfg(target_os = "macos")]
pub mod link;
pub mod mode;
pub mod packet;
pub mod preset;
pub mod routing;
pub mod scaling;
#[cfg(target_os = "macos")]
pub mod session;
#[cfg(target_os = "macos")]
pub mod sink;
#[cfg(target_os = "macos")]
pub mod usb;
pub mod video;
pub mod wire;

/// Exact universal executable from which the recovered layouts were derived.
pub const SOURCE_SHA256: &str = "f678cbfae1b60b2b50c4fe0c6c2019c7fe170a70db0b727d7c6f67d6ddcb970a";
