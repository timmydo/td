//! Compile a self-contained XKB map and translate explicit key and modifier
//! events. The caller owns the keymap source and any device or display.
//!
//! Use [keyboard::Keymap::parse] for a complete map. [xkb::TypeCatalog]
//! validates type tables alone. The toolkit exercises both reexports
//! against its independent key and type fixtures in td-ui/tests.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod keyboard;
pub mod xkb;
mod xkb_compat;
mod xkb_keys;
mod xkb_symbols;
mod xkb_syntax;
