//! td's own JavaScript engine for its browser (td-js/DESIGN.md). What is built
//! is its ECMAScript 2024 lexer ("Lexer" in the design), its parser for
//! the core subset ("Parser"): UTF-8 source in, a syntax tree out, held in
//! storage the caller makes from a td-alloc budget, the subset's early
//! errors found on the way, nothing recursing; and its values and heap
//! ("Values and the heap", "Collection", "Strings"): NaN-boxed values,
//! typed arenas with generations under the script budget, and a precise
//! mark-and-sweep collector with an explicit mark stack.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod ast;
mod chars;
mod heap;
mod lexer;
mod number;
mod parser;
mod scope;
mod syntax_error;
mod token;
mod value;

#[cfg(test)]
mod tests;

pub use ast::{
    AssignOp, Ast, Atom, BinaryOp, DeclKind, Function, FunctionKind, Kind, List, Node, NodeId,
    PropertyKind, Text, UnaryOp, UpdateOp,
};
pub use heap::{
    Attrs, Corrupt, Counts, Fault, Heap, HeapId, HeapOptions, Local, PropertyKey, Rooted, Scope,
    Stats, StrView, Termination, INLINE_SLOTS, MAX_SHAPE_PROPERTIES, MAX_STRING, MAX_TRANSITIONS,
    MIN_HEADROOM,
};
pub use lexer::{Checkpoint, Goal, Lexer, Options};
pub use parser::{parse_script, ParseOptions, Scratch, Work, MAX_NESTING};
pub use syntax_error::{Feature, ParseError, ParseErrorKind};
pub use token::{
    Cooked, Error, ErrorKind, Flags, Legacy, Part, Punct, Span, Token, TokenKind, Word, WordClass,
    MAX_SOURCE,
};
pub use value::{EnvRef, ObjRef, Ref, ShapeRef, StrRef, SymRef, Value, ValueKind};
