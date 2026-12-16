//! The bytecode compiler (td-js/DESIGN.md, "Compiler"): the parser's tree
//! in, one unit of bytecode per function out, for the validator to check
//! and the interpreter to install. It never recurses: scope analysis and
//! emission each run over an explicit stack.

pub(crate) mod analyze;
mod emit;

pub(crate) use emit::{compile, Const, NameSrc, Program, Unit};

pub(crate) const NONE: u32 = u32::MAX;

/// Why a script did not compile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompileError {
    /// The compiler's storage was refused by its budget.
    OutOfMemory,
    /// A function past `MAX_BYTECODE`, `MAX_REGISTERS`, `MAX_CONSTANTS`
    /// or a table's bound: a SyntaxError.
    TooLarge,
    /// Syntax the parser takes whose meaning comes with a later stage.
    Unsupported(&'static str),
    /// An invariant of the compiler found broken: an engine fault.
    Internal,
}

impl CompileError {
    pub fn message(self) -> &'static str {
        match self {
            CompileError::OutOfMemory => "out of memory",
            CompileError::TooLarge => "function too large",
            CompileError::Unsupported(what) => what,
            CompileError::Internal => "engine fault",
        }
    }
}
