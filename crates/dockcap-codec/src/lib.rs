//! Pure DisplayLink codec algorithms and immutable decoder profiles.
//! This layer owns no capture, USB, display layout or session state.
#![forbid(unsafe_code)]

pub mod haar;
mod profile;
pub mod raw16;
pub mod raw_bytes;
pub use profile::{ParseProfileError, RidgeProfile};
