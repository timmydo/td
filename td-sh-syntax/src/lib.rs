//! Shell parsing, arithmetic, pattern matching and line editing.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use td_alloc as allocation;

pub mod arithmetic;
pub mod ast;
pub mod completion;
pub mod fields;
pub mod lexer;
pub mod line_draw;
pub mod line_edit;
#[path = "../../td-util-model/src/model_printf.rs"]
mod model_printf;
pub mod parser;
pub mod pathname;
pub mod pattern;
pub mod random;
pub mod regex;
pub mod slices;
