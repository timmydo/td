//! Compile a self-contained XKB map and translate explicit key and modifier
//! events. [repeat::Input] tracks held keys and schedules repeats using
//! caller-supplied timestamps. The caller owns the map source and devices.
//!
//! Use [keyboard::Keymap::parse] for a complete map. [xkb::TypeCatalog]
//! validates type tables alone. The toolkit exercises these reexports
//! against its independent key and type fixtures in td-ui/tests.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod help;
pub mod keyboard;
pub mod repeat;
pub mod shortcuts;
pub mod xkb;
mod xkb_compat;
mod xkb_keys;
mod xkb_symbols;
mod xkb_syntax;
