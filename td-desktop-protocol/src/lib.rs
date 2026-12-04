//! One message per transport envelope. Images and text borrow the envelope.
//! Only ordinary application input is represented here.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod wire;
pub use wire::*;
