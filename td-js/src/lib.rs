//! td's own JavaScript engine for its browser (td-js/DESIGN.md). What is built
//! is its ECMAScript 2024 lexer ("Lexer" in the design), its parser for
//! the core subset ("Parser"): UTF-8 source in, a syntax tree out, held in
//! storage the caller makes from a td-alloc budget, the subset's early
//! errors found on the way, nothing recursing; and its values and heap
//! ("Values and the heap", "Collection", "Strings"): NaN-boxed values,
//! typed arenas with generations under the script budget, and a precise
//! mark-and-sweep collector with an explicit mark stack; and the core
//! subset's register bytecode compiler, its validator and the
//! interpreter that runs it in fuel slices over frames of its own
//! ("Compiler", "Interpreter", "Bounded work", "The host").
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod ast;
mod bytecode;
mod chars;
mod compile;
mod heap;
mod interp;
mod lexer;
mod number;
mod parser;
mod scope;
mod syntax_error;
mod token;
mod validate;
mod value;

#[cfg(test)]
mod tests;

pub use ast::{
    AssignOp, Ast, Atom, BinaryOp, DeclKind, Export, ExportBinding, Function, FunctionKind, Import,
    ImportPhase, Kind, List, Module, Node, NodeId, PropertyKind, Text, UnaryOp, UpdateOp,
};
pub use bytecode::{MAX_BYTECODE, MAX_CONSTANTS, MAX_ENV_SLOTS, MAX_REGISTERS};
pub use compile::CompileError;
pub use heap::{
    Attrs, Corrupt, Counts, Fault, Heap, HeapId, HeapOptions, Local, PropertyKey, Rooted, Scope,
    Stats, StrView, Termination, INLINE_SLOTS, MAX_SHAPE_PROPERTIES, MAX_STRING, MAX_TRANSITIONS,
    MIN_HEADROOM,
};
pub use interp::{
    serve_binding, Argument, Begun, Binding, BindingError, Callback, Engine, EngineOptions, Host,
    ModuleLoader, Outcome, Reply, BINDING_BYTES, CHECK_EVERY, FUEL_ALLOC, FUEL_BACK_EDGE,
    FUEL_CALL, FUEL_PLAIN, FUEL_PROPERTY, MAX_FRAMES, MAX_NATIVE_DEPTH, SLICE_FUEL,
};
pub use lexer::{Checkpoint, Goal, Lexer, Options};
pub use parser::{parse_module, parse_script, ParseOptions, Scratch, Work, MAX_NESTING};
pub use scope::keyed_hash;
pub use syntax_error::{Feature, ParseError, ParseErrorKind};
pub use token::{
    Cooked, Error, ErrorKind, Flags, Legacy, Part, Punct, Span, Token, TokenKind, Word, WordClass,
    MAX_SOURCE,
};
pub use validate::Invalid;
pub use value::{EnvRef, ObjRef, Ref, ShapeRef, StrRef, SymRef, Value, ValueKind};
