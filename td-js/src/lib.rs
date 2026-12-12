//! td's own JavaScript engine for its browser (td-js/DESIGN.md). What is built
//! is its ECMAScript 2024 lexer ("Lexer" in the design): UTF-8 source in,
//! tokens with spans out, the goal symbol chosen by the caller, cooked
//! values written into caller storage, nothing allocated.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod chars;
mod lexer;
mod number;
mod token;

pub use lexer::{Checkpoint, Goal, Lexer, Options};
pub use token::{
    Cooked, Error, ErrorKind, Flags, Legacy, Part, Punct, Span, Token, TokenKind, Word, WordClass,
    MAX_SOURCE,
};
