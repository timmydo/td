//! Shell syntax trees, parsing, arithmetic and pattern matching.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use td_alloc as allocation;

pub mod arithmetic;
pub mod ast;
pub mod lexer;
pub mod parser;
pub mod pattern;
pub mod regex;
