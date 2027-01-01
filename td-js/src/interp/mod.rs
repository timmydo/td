//! The interpreter (td-js/DESIGN.md, "Interpreter", "Bounded work",
//! "Suspension", "The host"): an engine holding one heap and its realm,
//! which compiles a script, validates and installs its code, and runs it
//! in slices of fuel over frames on its own stack, never a Rust frame per
//! JavaScript call.
//!
//! Every instruction is charged fuel. An exhausted slice can end
//! before the next instruction, keeping the frame's place for `resume`.
//! Slices check the deadline and cancel flag on entry and at least
//! every `CHECK_EVERY` instructions. Either ends the task. A built-in
//! that calls back into script (an accessor, a `valueOf`) runs a nested
//! loop over the same stack, at most `MAX_NATIVE_DEPTH` deep; a slice
//! only ends with no such loop below it.

mod async_generators;
mod bigint;
mod bindings;
pub use bindings::{
    serve_binding, Argument, Binding, BindingError, Callback, Reply, BINDING_BYTES,
};
mod builtins;
mod classes;
mod generators;
mod imports;
pub(crate) use generators::Continuation;
mod modules;
pub use modules::ModuleLoader;
mod natives;
mod numconv;
mod ops;
mod props;
mod proxy;
mod realm;
mod typed;

use crate::ast::Ast;
use crate::bytecode::{
    operand, Code, CodeKind, Op, NO_REG, REG_NEW_TARGET, REG_PARAMS, REG_THIS, ROOT,
};
use crate::compile::{compile, CompileError, Const, NameSrc, Program};
use crate::heap::object::Class;
use crate::heap::promise::Record;
use crate::heap::{Attrs, Fault, Heap, HeapOptions, PropertyKey, Rooted, StrView, Termination};
use crate::parser::{ParseOptions, Scratch};
use crate::syntax_error::ParseErrorKind;
use crate::validate::{validate_program, Invalid};
use crate::value::{EnvRef, ObjRef, StrRef, Value};
use props::Key;
pub(crate) use props::KeySet;
use td_alloc::{Budget, BudgetShared, BudgetVec};

pub(crate) use natives::Native;

/// The deepest the frame stack goes; a call past it throws RangeError.
pub const MAX_FRAMES: usize = 10_000;
/// How deeply built-ins calling back into script may nest.
pub const MAX_NATIVE_DEPTH: u32 = 64;
/// The most arguments one call passes; past it the call throws RangeError.
pub const MAX_ARGUMENTS: usize = 1 << 16;
/// The most arguments a built-in passes to a callback it calls.
pub(crate) const MAX_CALL_ARGS: usize = 4;
/// How many instructions run between reads of the deadline and the
/// cancel flag.
pub const CHECK_EVERY: u32 = 4_096;
/// The fuel a task's slice gets: about 10 ms of plain instructions on the
/// development host (td-js/DESIGN.md, "Suspension").
pub const SLICE_FUEL: u64 = 1_400_000;

/// Fuel by instruction class.
pub const FUEL_PLAIN: i64 = 1;
pub const FUEL_PROPERTY: i64 = 2;
pub const FUEL_ALLOC: i64 = 4;
pub const FUEL_CALL: i64 = 16;
pub const FUEL_BACK_EDGE: i64 = 4;

/// What td-js asks of its host (td-js/DESIGN.md, "The host"). The host task
/// queues and module loading join with the stages that need them.
pub trait Host {
    /// Opt in to servicing queued import requests at task boundaries.
    fn allow_dynamic_import(&self) -> bool {
        false
    }
    /// Only reachable through Argument::Binding.
    fn binding(&mut self, _call: &mut Binding<'_>) -> Result<Reply<'_>, BindingError> {
        Err(BindingError::Type("Host binding unavailable"))
    }
    /// Host policy for eval and the Function constructor.
    fn allow_compile_strings(&self) -> bool;
    /// Uniform bits for Math.random, independent of the hash key.
    fn random_u64(&mut self) -> u64;
    /// The test runner's `print` and the console: one line.
    fn print(&mut self, text: StrView<'_>);
    /// Unix milliseconds at the host's wall clock resolution (1 ms).
    fn wall_time_ms(&mut self) -> i64;
    /// Seconds east of UTC for the session's zone at this Unix second.
    fn utc_offset_seconds(&self, _unix_seconds: i64) -> i32 {
        0
    }
    /// All possible offsets for a variable zone, at most 256 TZif
    /// types and two footer offsets. A fixed offset needs no list.
    fn time_zone_offsets(&self) -> &[i32] {
        &[]
    }
    /// The monotonic clock, in the host's own unit.
    fn now(&mut self) -> u64;
    /// When, on that clock, the task must end, if ever.
    fn deadline(&self) -> Option<u64>;
    /// Whether the host stopped the task.
    fn cancelled(&self) -> bool;
}

/// How an engine is made. No default: the hash key comes from the host's
/// random bits (td-js/DESIGN.md, "Determinism"); no `Debug`, so it is
/// never printed.
#[derive(Clone, Copy)]
pub struct EngineOptions {
    pub hash_key: [u64; 2],
    /// Collect at every safepoint, the interpreter's included.
    pub stress: bool,
    /// Verify the heap after every collection.
    pub verify: bool,
    /// Give the global object `print`, for the test runner.
    pub print: bool,
}

/// How a slice of a task ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The script completed; `Engine::result` is its completion value.
    Normal,
    /// An exception escaped; `Engine::result` is the value thrown.
    Threw,
    /// The slice's fuel ran out; `Engine::resume` continues the task.
    Suspended,
}

/// How far the last script or module came towards its first statement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Begun {
    /// Its text, or that of a module it needs, does not compile or link.
    No,
    /// It, or a module it needs, imports what the loader does not have.
    Unresolved,
    /// It ran, to its end or not.
    Yes,
}

/// A frame of the interpreter's stack.
pub(crate) struct Frame {
    pub(crate) continuation: Option<ObjRef>,
    pub(crate) eval: Option<EnvRef>,
    pub(crate) code_obj: ObjRef,
    pub(crate) code: BudgetShared<Code>,
    pub(crate) env: Option<EnvRef>,
    /// Environments pushed in this frame and not popped.
    pub(crate) env_depth: u32,
    strict_class: bool,
    pub(crate) base: u32,
    /// The next instruction.
    pub(crate) pc: u32,
    /// Where the caller takes the result, an absolute register, or NO_REG.
    pub(crate) ret: u32,
    pub(crate) construct: bool,
}

/// An abrupt end of what the interpreter was doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Abrupt {
    /// An exception, its value in `Heap::thrown`.
    Throw,
    /// Out of fuel at a resumable point.
    Suspend,
    Term(Termination),
}

impl From<Termination> for Abrupt {
    fn from(t: Termination) -> Self {
        Abrupt::Term(t)
    }
}

impl From<Fault> for Abrupt {
    fn from(f: Fault) -> Self {
        Abrupt::Term(Termination::Fault(f))
    }
}

pub(crate) type X<T> = Result<T, Abrupt>;

pub(crate) fn fault() -> Abrupt {
    Abrupt::Term(Termination::Fault(Fault::Bytecode))
}

/// The register `n` past `base`; a wrap is a fault, never a wrapped index.
pub(crate) fn off(base: u32, n: u32) -> X<u32> {
    base.checked_add(n).ok_or_else(fault)
}

/// The realm's values, kept in one hidden array the engine roots: its
/// objects, the well-known symbols and the atoms the engine names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(crate) enum I {
    Global,
    GlobalLex,
    /// The global record's [[VarNames]] (§9.1.1.4), a hidden object
    /// keyed by each name a script's `var` or function bound.
    GlobalVarNames,
    ObjectProto,
    FunctionProto,
    TypedArrayProto,
    TypedArrayCtor,
    Int8ArrayProto,
    Int8ArrayCtor,
    Uint8ArrayProto,
    Uint8ArrayCtor,
    Int16ArrayProto,
    Int16ArrayCtor,
    Uint16ArrayProto,
    Uint16ArrayCtor,
    Int32ArrayProto,
    Int32ArrayCtor,
    Uint32ArrayProto,
    Uint32ArrayCtor,
    Float16ArrayProto,
    Float16ArrayCtor,
    Float32ArrayProto,
    Float32ArrayCtor,
    Float64ArrayProto,
    Float64ArrayCtor,
    BigInt64ArrayProto,
    BigInt64ArrayCtor,
    BigUint64ArrayProto,
    BigUint64ArrayCtor,
    Uint8ClampedArrayProto,
    Uint8ClampedArrayCtor,
    ArrayBufferProto,
    ArrayBufferCtor,
    DataViewProto,
    MaxByteLength,
    ArrayProto,
    ArrayValues,
    PromiseProto,
    PromiseCtor,
    AggregateErrorProto,
    SuppressedErrorProto,
    FirstJob,
    LastJob,
    Then,
    Resolve,
    Reject,
    Promise,
    Errors,
    Reason,
    Status,
    IteratorProto,
    IteratorCtor,
    IteratorHelperProto,
    IteratorWrapperProto,
    AsyncIteratorProto,
    AsyncFromSyncIteratorProto,
    GeneratorProto,
    GeneratorFunctionProto,
    AsyncGeneratorFunctionProto,
    AsyncGeneratorProto,
    AsyncFunctionProto,
    ArrayIteratorProto,
    StringIteratorProto,
    MapProto,
    SetProto,
    WeakRefProto,
    RegistryProto,
    Kept,
    WeakMapProto,
    WeakSetProto,
    MapIteratorProto,
    SetIteratorProto,
    ErrorProto,
    TypeErrorProto,
    ReferenceErrorProto,
    RangeErrorProto,
    SyntaxErrorProto,
    EvalErrorProto,
    UriErrorProto,
    DateProto,
    BooleanProto,
    NumberProto,
    BigIntProto,
    StringProto,
    RegExpProto,
    RegExpCtor,
    ApplyIntrinsic,
    RegExpIteratorProto,
    LastIndex,
    SymbolProto,
    /// %ThrowTypeError% (§10.2.4.1).
    ThrowTypeError,
    /// The GlobalSymbolRegistry (§20.4.2.2), as two hidden objects: by
    /// key, and by symbol.
    SymbolRegistry,
    SymbolKeys,
    SymAsyncIterator,
    SymHasInstance,
    SymIsConcatSpreadable,
    SymIterator,
    SymMatch,
    SymMatchAll,
    SymReplace,
    SymSearch,
    SymSpecies,
    SymSplit,
    SymToPrimitive,
    SymToStringTag,
    SymUnscopables,
    Length,
    Prototype,
    Constructor,
    Name,
    Message,
    ToJSON,
    ToISOString,
    ToString,
    ValueOf,
    Undefined,
    Null,
    True,
    False,
    Object,
    Boolean,
    Number,
    BigInt,
    String,
    Symbol,
    Function,
    Empty,
    Error,
    TypeError,
    ReferenceError,
    RangeError,
    SyntaxError,
    NaN,
    Infinity,
    GlobalThis,
    Print,
    Get,
    Set,
    Add,
    Size,
    Keys,
    Has,
    Value,
    Writable,
    Enumerable,
    Configurable,
    Cause,
    Callee,
    Default,
    Join,
    Next,
    Done,
    Return,
    Throw,
    Count,
}

const ATOMS: &[(I, &str)] = &[
    (I::LastIndex, "lastIndex"),
    (I::Then, "then"),
    (I::Resolve, "resolve"),
    (I::Reject, "reject"),
    (I::Promise, "promise"),
    (I::Errors, "errors"),
    (I::Reason, "reason"),
    (I::Status, "status"),
    (I::MaxByteLength, "maxByteLength"),
    (I::Length, "length"),
    (I::Prototype, "prototype"),
    (I::Constructor, "constructor"),
    (I::Name, "name"),
    (I::Message, "message"),
    (I::ToJSON, "toJSON"),
    (I::ToISOString, "toISOString"),
    (I::ToString, "toString"),
    (I::ValueOf, "valueOf"),
    (I::Undefined, "undefined"),
    (I::Null, "null"),
    (I::True, "true"),
    (I::False, "false"),
    (I::Object, "object"),
    (I::Boolean, "boolean"),
    (I::Number, "number"),
    (I::BigInt, "bigint"),
    (I::String, "string"),
    (I::Symbol, "symbol"),
    (I::Function, "function"),
    (I::Empty, ""),
    (I::Error, "Error"),
    (I::TypeError, "TypeError"),
    (I::ReferenceError, "ReferenceError"),
    (I::RangeError, "RangeError"),
    (I::SyntaxError, "SyntaxError"),
    (I::NaN, "NaN"),
    (I::Infinity, "Infinity"),
    (I::GlobalThis, "globalThis"),
    (I::Print, "print"),
    (I::Get, "get"),
    (I::Set, "set"),
    (I::Add, "add"),
    (I::Size, "size"),
    (I::Keys, "keys"),
    (I::Has, "has"),
    (I::Value, "value"),
    (I::Writable, "writable"),
    (I::Enumerable, "enumerable"),
    (I::Configurable, "configurable"),
    (I::Cause, "cause"),
    (I::Callee, "callee"),
    (I::Default, "default"),
    (I::Join, "join"),
    (I::Next, "next"),
    (I::Done, "done"),
    (I::Return, "return"),
    (I::Throw, "throw"),
];

/// The well-known symbols (§6.1.5.1) and their descriptions.
const WELL_KNOWN: &[(I, &str)] = &[
    (I::SymAsyncIterator, "asyncIterator"),
    (I::SymHasInstance, "hasInstance"),
    (I::SymIsConcatSpreadable, "isConcatSpreadable"),
    (I::SymIterator, "iterator"),
    (I::SymMatch, "match"),
    (I::SymMatchAll, "matchAll"),
    (I::SymReplace, "replace"),
    (I::SymSearch, "search"),
    (I::SymSpecies, "species"),
    (I::SymSplit, "split"),
    (I::SymToPrimitive, "toPrimitive"),
    (I::SymToStringTag, "toStringTag"),
    (I::SymUnscopables, "unscopables"),
];

/// The errors the engine throws itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ErrorKind {
    Eval,
    Uri,
    Type,
    Reference,
    Range,
    Syntax,
}

/// A piece of an error message.
#[derive(Clone, Copy)]
pub(crate) enum Piece<'a> {
    S(&'a str),
    /// A primitive, a key, or a short name for an object.
    V(Value),
}

/// One page's script: its heap and realm, and the task it runs.
pub struct Engine {
    pub(crate) heap: Heap,
    intrinsics: Rooted,
    result: Rooted,
    module_result: Option<Rooted>,
    module_gates: BudgetVec<(usize, Rooted)>,
    imports: imports::Imports,
    property_cache: crate::heap::object::PropertyCache,
    ast: Ast,
    scratch: Scratch,
    options: EngineOptions,
    fuel: i64,
    countdown: u32,
    pub(crate) native_depth: u32,
    joining: [Value; MAX_NATIVE_DEPTH as usize + 1],
    running: bool,
    /// A completed script whose checkpoint may still be suspended.
    draining: Option<Outcome>,
    begun: Begun,
    dead: Option<Termination>,
}

fn oom<E>(_: E) -> Termination {
    Termination::OutOfMemory
}

impl Engine {
    /// An engine whose heap is held to `budget`, the page's script child.
    pub fn new(budget: &Budget, options: EngineOptions) -> Result<Engine, Termination> {
        Self::with_compiler_budget(budget, budget, options)
    }

    /// Charge parsing, compilation and shared code to `compiler`. Supply
    /// the parent of `budget` to cap runtime data within that total.
    pub fn with_compiler_budget(
        budget: &Budget,
        compiler: &Budget,
        options: EngineOptions,
    ) -> Result<Engine, Termination> {
        let mut heap = Heap::new(
            budget,
            HeapOptions {
                hash_key: options.hash_key,
                stress: options.stress,
                verify: options.verify,
            },
        )?;
        let count = I::Count as usize;
        let elements =
            heap.retry(|h| Ok(BudgetVec::filled(&h.budget, count, Value::UNDEFINED)?))?;
        let table = heap.alloc_class(
            None,
            Class::Array {
                elements,
                length: count as u32,
            },
        )?;
        let intrinsics = heap.root(table.into())?;
        let result = heap.root(Value::UNDEFINED)?;
        let ast = Ast::new(compiler).map_err(oom)?;
        let scratch = Scratch::new(compiler).map_err(oom)?;
        let mut engine = Engine {
            heap,
            intrinsics,
            result,
            module_result: None,
            module_gates: BudgetVec::new(budget).map_err(oom)?,
            imports: imports::Imports::new(budget)?,
            property_cache: crate::heap::object::PropertyCache::new(),
            ast,
            scratch,
            options,
            fuel: 0,
            countdown: CHECK_EVERY,
            native_depth: 0,
            joining: [Value::UNDEFINED; MAX_NATIVE_DEPTH as usize + 1],
            running: false,
            draining: None,
            begun: Begun::No,
            dead: None,
        };
        engine.make_realm().map_err(|e| match e {
            Abrupt::Term(t) => t,
            _ => Termination::Fault(Fault::Corrupt),
        })?;
        Ok(engine)
    }

    fn table(&self) -> X<ObjRef> {
        self.heap
            .rooted(&self.intrinsics)?
            .object()
            .ok_or_else(fault)
    }

    pub(crate) fn intr(&self, i: I) -> X<Value> {
        match self.heap.class(self.table()?)? {
            Class::Array { elements, .. } => elements.get(i as usize).copied().ok_or_else(fault),
            _ => Err(fault()),
        }
    }

    pub(crate) fn intr_obj(&self, i: I) -> X<ObjRef> {
        self.intr(i)?.object().ok_or_else(fault)
    }

    pub(crate) fn intr_atom(&self, i: I) -> X<StrRef> {
        self.intr(i)?.string().ok_or_else(fault)
    }

    pub(crate) fn intr_key(&self, i: I) -> X<Key> {
        Ok(Key::Prop(PropertyKey::String(self.intr_atom(i)?)))
    }

    fn set_intr(&mut self, i: I, v: Value) -> X<()> {
        let table = self.table()?;
        match self.heap.class_mut(table)? {
            Class::Array { elements, .. } => {
                *elements.get_mut(i as usize).ok_or_else(fault)? = v;
                Ok(())
            }
            _ => Err(fault()),
        }
    }

    /// Reclaim unreachable objects before a host retries an allocation
    /// charged to the idle engine's budget.
    pub fn collect_idle(&mut self) -> Result<(), Termination> {
        self.idle()?;
        self.heap.collect()
    }

    /// The heap, for a host's handles and reads.
    pub fn heap(&self) -> &Heap {
        &self.heap
    }

    /// The last completion value or exception.
    pub fn result(&self) -> Result<Value, Termination> {
        self.heap.rooted(&self.result)
    }

    /// Of the last script or module; no other task changes it.
    pub fn begun(&self) -> Begun {
        self.begun
    }

    /// Whether a task is suspended, waiting for `resume`.
    pub fn suspended(&self) -> bool {
        self.running
    }

    /// Parses, compiles, validates and installs `source` as a script,
    /// then runs it with `fuel`.
    pub fn run_script(
        &mut self,
        host: &mut dyn Host,
        source: &[u8],
        fuel: u64,
    ) -> Result<Outcome, Termination> {
        self.run_script_at(host, source, None, fuel)
    }

    /// Supply a stable script identity for import() in this source and
    /// functions compiled from it. The identity only reaches pending_import.
    pub fn run_script_at(
        &mut self,
        host: &mut dyn Host,
        source: &[u8],
        referrer: Option<usize>,
        fuel: u64,
    ) -> Result<Outcome, Termination> {
        self.idle()?;
        self.begun = Begun::No;
        if let Err(e) = self.check_host(host) {
            return self.finish(Err(e));
        }
        // Parsing, compiling and validating change nothing in the heap: a
        // refusal collects and runs them again once.
        let prepared = match self.prepare(source) {
            Err(Termination::OutOfMemory) => match self.heap.collect() {
                Ok(()) => self.prepare(source),
                Err(t) => Err(t),
            },
            done => done,
        };
        match prepared {
            Ok(Prepared::Program(program)) => self.start(host, program, referrer, fuel),
            Ok(Prepared::EarlyError(message)) => self.early_error(message),
            Err(t) => self.finish(Err(Abrupt::Term(t))),
        }
    }

    fn prepare(&mut self, source: &[u8]) -> Result<Prepared, Termination> {
        self.compile_text(source, false, &[], Default::default(), false)
    }

    fn compile_text(
        &mut self,
        source: &[u8],
        strict: bool,
        lone: &[(usize, u16)],
        eval: crate::parser::EvalContext,
        constructor: bool,
    ) -> Result<Prepared, Termination> {
        let result = self.compile_source(source, strict, lone, eval, constructor);
        // A Program owns the live references even when an eval is never installed.
        self.ast.regexes.clear();
        if !matches!(result, Ok(Prepared::Program(_))) {
            self.trim_parse();
        }
        result
    }

    fn trim_parse(&mut self) {
        if self.ast.nodes.capacity() * core::mem::size_of::<crate::Node>() > crate::MIN_HEADROOM
            || self.ast.units.capacity() * core::mem::size_of::<u16>() > crate::MIN_HEADROOM
        {
            let budget = self.ast.nodes.budget();
            if let (Ok(ast), Ok(scratch)) = (Ast::new(budget), Scratch::new(budget)) {
                self.ast = ast;
                self.scratch = scratch;
            }
        }
    }

    fn compile_source(
        &mut self,
        source: &[u8],
        strict: bool,
        lone: &[(usize, u16)],
        eval: crate::parser::EvalContext,
        constructor: bool,
    ) -> Result<Prepared, Termination> {
        let options = ParseOptions {
            strict,
            hash_key: self.options.hash_key,
        };
        let root = match crate::parser::parse_dynamic(
            source,
            &options,
            &mut self.ast,
            &mut self.scratch,
            lone,
            eval,
        ) {
            Ok(root) => root,
            Err(e) => {
                return match e.kind {
                    ParseErrorKind::OutOfMemory => Err(Termination::OutOfMemory),
                    ParseErrorKind::Internal => Err(Termination::Fault(Fault::Corrupt)),
                    kind => Ok(Prepared::EarlyError(kind.message())),
                }
            }
        };
        let mut anonymous = None;
        if constructor {
            let Some(name) = self.constructor_name(root, source.len()) else {
                return Ok(Prepared::EarlyError("Invalid function source"));
            };
            anonymous = Some(name);
        }
        let budget = self.ast.nodes.budget().try_clone().map_err(oom)?;
        let mut program = match compile(&self.ast, root, &budget) {
            Ok(p) => p,
            Err(CompileError::OutOfMemory) => return Err(Termination::OutOfMemory),
            Err(CompileError::Internal) => return Err(Termination::Fault(Fault::Corrupt)),
            Err(e) => return Ok(Prepared::EarlyError(e.message())),
        };
        if let Some(name) = anonymous {
            program.units.get_mut(1).ok_or(Fault::Bytecode)?.name = NameSrc::Atom(name);
        }
        if program.units.len() > 1 {
            let mut bytes = BudgetVec::with_capacity(&budget, source.len()).map_err(oom)?;
            bytes.try_extend_from_slice(source).map_err(oom)?;
            for &(i, u) in lone {
                bytes
                    .get_mut(i..i + 3)
                    .ok_or(Fault::Corrupt)?
                    .copy_from_slice(&[0xed, 0x80 | ((u >> 6) as u8 & 63), 0x80 | (u as u8 & 63)]);
            }
            program.source = Some(BudgetShared::new(&budget, bytes).map_err(oom)?);
        }
        match validate_program(&program, &budget) {
            Ok(()) => Ok(Prepared::Program(program)),
            Err(Invalid::OutOfMemory) => Err(Termination::OutOfMemory),
            Err(_) => Err(Termination::Fault(Fault::Bytecode)),
        }
    }

    fn start(
        &mut self,
        host: &mut dyn Host,
        program: Program,
        referrer: Option<usize>,
        fuel: u64,
    ) -> Result<Outcome, Termination> {
        let started = self.install_at(program, referrer);
        if let Err(e) = started {
            return self.finish(Err(e));
        }
        self.begun = Begun::Yes;
        self.running = true;
        self.slice(host, fuel)
    }

    /// Parses and compiles into this engine's tree, for a test to change
    /// the units before they run.
    #[cfg(test)]
    #[allow(clippy::unwrap_used)]
    pub(crate) fn compile_for_test(&mut self, source: &str) -> Program {
        let options = ParseOptions {
            strict: false,
            hash_key: self.options.hash_key,
        };
        let root = crate::parser::parse_script(
            source.as_bytes(),
            &options,
            &mut self.ast,
            &mut self.scratch,
        )
        .map_err(|e| e.kind)
        .unwrap();
        let budget = self.heap.budget.try_clone().unwrap();
        compile(&self.ast, root, &budget).unwrap()
    }

    /// Runs units the validator accepted, as a test changed them.
    #[cfg(test)]
    pub(crate) fn run_program(
        &mut self,
        host: &mut dyn Host,
        program: Program,
        fuel: u64,
    ) -> Result<Outcome, Termination> {
        self.start(host, program, None, fuel)
    }

    /// Continues a suspended task with `fuel`.
    pub fn resume(&mut self, host: &mut dyn Host, fuel: u64) -> Result<Outcome, Termination> {
        if let Some(t) = self.dead {
            return Err(t);
        }
        if !self.running {
            return Err(Termination::Fault(Fault::Corrupt));
        }
        if let Err(e) = self.check_host(host) {
            return self.finish(Err(e));
        }
        self.slice(host, fuel)
    }

    fn slice(&mut self, host: &mut dyn Host, fuel: u64) -> Result<Outcome, Termination> {
        self.begin_slice(fuel);
        self.run_slice(host)
    }

    #[cfg(test)]
    pub(crate) fn disable_property_cache(&mut self) {
        self.property_cache.disabled = true;
    }

    #[cfg(test)]
    pub(crate) fn cache_hits(&self) -> (usize, usize) {
        self.property_cache.hits
    }

    fn begin_slice(&mut self, fuel: u64) {
        self.fuel = i64::try_from(fuel).unwrap_or(i64::MAX);
        self.native_depth = 0;
    }

    fn run_slice(&mut self, host: &mut dyn Host) -> Result<Outcome, Termination> {
        if self.draining.is_none() {
            let r = self.execute(host, 0).and_then(|v| self.after_modules(v));
            let outcome = self.finish(r)?;
            if outcome == Outcome::Suspended {
                return Ok(outcome);
            }
            self.begin_jobs(host, outcome)?;
        }
        match self.drain_jobs(host) {
            Ok(()) => {
                self.running = false;
                let outcome = self
                    .draining
                    .take()
                    .ok_or(Termination::Fault(Fault::Corrupt))?;
                self.release_gates(usize::MAX)?;
                self.clear_kept()?;
                self.imports.commit_requests();
                self.module_outcome(outcome)
            }
            Err(e) => self.finish(Err(e)),
        }
    }

    fn finish(&mut self, r: X<Value>) -> Result<Outcome, Termination> {
        let outcome = match r {
            Ok(v) => {
                self.heap.set_rooted(&self.result, v)?;
                Outcome::Normal
            }
            Err(Abrupt::Throw) => {
                let thrown = self.heap.thrown;
                self.heap.thrown = Value::UNDEFINED;
                self.heap.set_rooted(&self.result, thrown)?;
                Outcome::Threw
            }
            Err(Abrupt::Suspend) => return Ok(Outcome::Suspended),
            Err(Abrupt::Term(t)) => {
                self.draining = None;
                self.heap.truncate_registers(0);
                self.heap.thrown = Value::UNDEFINED;
                self.running = false;
                if matches!(t, Termination::OutOfMemory | Termination::Fault(_)) {
                    self.heap.frames.clear();
                    self.dead = Some(t);
                } else if let Err(fault) = self.abort_task() {
                    self.heap.frames.clear();
                    self.dead = Some(fault);
                    return Err(fault);
                }
                return Err(t);
            }
        };
        self.heap.frames.clear();
        self.heap.truncate_registers(0);
        self.running = false;
        Ok(outcome)
    }

    /// Discard work from a cancelled or expired task before reusing the engine.
    fn abort_task(&mut self) -> Result<(), Termination> {
        self.clear_kept()?;
        self.release_gates(0)?;
        self.abort_imports()?;
        if let Some(root) = self.module_result.take() {
            self.heap.unroot(root)?;
        }
        while let Some(frame) = self.heap.frames.pop() {
            if let Some(owner) = frame.continuation {
                self.abort_continuation(owner)
                    .map_err(|_| Termination::Fault(Fault::Corrupt))?;
            }
        }
        self.abort_jobs()
            .map_err(|_| Termination::Fault(Fault::Corrupt))
    }

    /// A script that never ran: its early error as a thrown SyntaxError.
    fn early_error(&mut self, message: &str) -> Result<Outcome, Termination> {
        let e = self.throw(ErrorKind::Syntax, &[Piece::S(message)]);
        self.finish(Err(e))
    }

    /// Installs the units and pushes the script's frame, which roots its
    /// code before the scope rooting the new codes closes.
    fn install(&mut self, program: Program) -> X<()> {
        self.install_at(
            program,
            self.heap.frames.last().and_then(|f| f.code.referrer),
        )
    }

    fn install_at(&mut self, program: Program, referrer: Option<usize>) -> X<()> {
        let scope = self.heap.open_scope()?;
        let r = self
            .install_in(&program, &scope, referrer)
            .and_then(|code| self.push_script(code));
        self.trim_parse();
        let closed = self.heap.close_scope(&scope);
        r?;
        Ok(closed?)
    }

    /// Makes each unit's code a heap object, inner functions first.
    fn install_in(
        &mut self,
        program: &Program,
        scope: &crate::heap::Scope,
        referrer: Option<usize>,
    ) -> X<ObjRef> {
        let n = program.units.len();
        let mut refs: BudgetVec<Option<ObjRef>> = self
            .heap
            .retry(|h| Ok(BudgetVec::filled(&h.budget, n, None)?))?;
        for i in (0..n).rev() {
            let unit = program.units.get(i).ok_or_else(fault)?;
            let mut values: BudgetVec<Value> = self
                .heap
                .retry(|h| Ok(BudgetVec::with_capacity(&h.budget, unit.consts.len())?))?;
            for &c in unit.consts.iter() {
                let v: Value = match c {
                    Const::RegExp(index) => {
                        let re = program
                            .regexes
                            .get(index as usize)
                            .ok_or_else(fault)?
                            .try_clone()
                            .map_err(oom)?;
                        self.heap.alloc_class(None, Class::RegExp(re))?.into()
                    }
                    Const::Template(list) => self.template_object(list)?,
                    Const::Number(x) => Value::number(x),
                    Const::Atom(a) => self.intern_ast(AstText::Atom(a))?.into(),
                    Const::Text(t) => self.intern_ast(AstText::Text(t))?.into(),
                    Const::NumKey(x) => self.number_atom(x)?.into(),
                };
                self.heap.local(scope, v)?;
                values.push_within_capacity(v).map_err(|_| fault())?;
            }
            let name = self.function_name(unit.name_prefix, unit.name)?;
            self.heap.local(scope, name)?;
            // Building the code changes nothing in the heap: a refusal
            // collects and builds it again once.
            let shared = match self.make_code(program, i, &refs, &values, name, referrer) {
                Err(Abrupt::Term(Termination::OutOfMemory)) => {
                    self.heap.collect()?;
                    self.make_code(program, i, &refs, &values, name, referrer)?
                }
                done => done?,
            };
            let obj = self.heap.alloc_class(None, Class::Code(shared))?;
            self.heap.local(scope, obj.into())?;
            *refs.get_mut(i).ok_or_else(fault)? = Some(obj);
        }
        refs.first().copied().flatten().ok_or_else(fault)
    }

    /// Unit `i`'s code, shared, its constants the rooted `values`.
    fn make_code(
        &mut self,
        program: &Program,
        i: usize,
        refs: &BudgetVec<Option<ObjRef>>,
        values: &BudgetVec<Value>,
        name: Value,
        referrer: Option<usize>,
    ) -> X<BudgetShared<Code>> {
        let unit = program.units.get(i).ok_or_else(fault)?;
        let budget = program.units.budget();
        let mut consts = BudgetVec::with_capacity(budget, values.len()).map_err(oom)?;
        consts.try_extend_from_slice(values).map_err(oom)?;
        let mut children = BudgetVec::with_capacity(budget, unit.children.len()).map_err(oom)?;
        for &c in unit.children.iter() {
            let r = refs.get(c as usize).copied().flatten().ok_or_else(fault)?;
            children.push_within_capacity(r).map_err(|_| fault())?;
        }
        let mut ops = BudgetVec::with_capacity(budget, unit.ops.len()).map_err(oom)?;
        ops.try_extend_from_slice(&unit.ops).map_err(oom)?;
        let mut scopes = BudgetVec::with_capacity(budget, unit.scopes.len()).map_err(oom)?;
        scopes.try_extend_from_slice(&unit.scopes).map_err(oom)?;
        let mut handlers = BudgetVec::with_capacity(budget, unit.handlers.len()).map_err(oom)?;
        handlers
            .try_extend_from_slice(&unit.handlers)
            .map_err(oom)?;
        let code = Code {
            referrer,
            span: unit.span,
            source: program
                .source
                .as_ref()
                .map(|s| s.try_clone())
                .transpose()
                .map_err(oom)?,
            ops,
            consts,
            children,
            scopes,
            handlers,
            nregs: unit.nregs,
            nparams: unit.nparams,
            length: unit.length,
            rest: unit.rest,
            simple: unit.simple,
            kind: unit.kind,
            strict: unit.strict,
            arguments_reg: unit.arguments_reg,
            name,
        };
        Ok(BudgetShared::new(budget, code).map_err(oom)?)
    }

    /// One pair of frozen arrays per syntactic site, shared by all
    /// closures over this code (§13.2.8.4 GetTemplateObject).
    fn template_object(&mut self, list: crate::ast::List) -> X<Value> {
        self.rooted(|e| {
            let cooked = e.new_array()?;
            e.tpush(cooked.into())?;
            let raw = e.new_array()?;
            e.tpush(raw.into())?;
            let key = PropertyKey::String(e.heap.intern_str("raw")?);
            e.heap.define_own(cooked, key, raw.into(), Attrs::new(0))?;
            for i in 0..list.len {
                let id = *e.ast.list(list).get(i as usize).ok_or_else(fault)?;
                let crate::Kind::TemplateElement { cooked: c, raw: r } =
                    e.ast.node(id).ok_or_else(fault)?.kind
                else {
                    return Err(fault());
                };
                let index = e.index_atom(i, true)?.ok_or_else(fault)?;
                let mark = e.tpush(index.into())?;
                for (obj, piece) in [(cooked, c), (raw, Some(r))] {
                    let v = match piece {
                        Some(t) => e.intern_ast(AstText::Text(t))?.into(),
                        None => Value::UNDEFINED,
                    };
                    e.heap.define_own(
                        obj,
                        PropertyKey::String(index),
                        v,
                        Attrs::new(Attrs::ENUMERABLE),
                    )?;
                }
                e.trunc(mark);
            }
            for obj in [cooked, raw] {
                let Class::Array { length, .. } = e.heap.class_mut(obj)? else {
                    return Err(fault());
                };
                *length = list.len;
                e.heap.fix_length(obj)?;
                e.heap.prevent_extensions(obj)?;
            }
            Ok(cooked.into())
        })
    }

    fn intern_ast(&mut self, text: AstText) -> X<StrRef> {
        let units: &[u16] = match text {
            AstText::Atom(a) => self.ast.atom(crate::ast::Atom(a)),
            AstText::Text(t) => self.ast.text(t),
        };
        Ok(self.heap.intern_units(units)?)
    }

    fn function_name(&mut self, prefix: u8, src: NameSrc) -> X<Value> {
        let base = match src {
            NameSrc::Field | NameSrc::Computed(_) | NameSrc::None => self.intr_atom(I::Empty)?,
            NameSrc::Atom(a) => self.intern_ast(AstText::Atom(a))?,
            NameSrc::Text(t) => self.intern_ast(AstText::Text(t))?,
            NameSrc::Number(x) => self.number_atom(x)?,
        };
        if prefix == 0 {
            return Ok(base.into());
        }
        let mark = self.tpush(base.into())?;
        let joined = self
            .heap
            .intern_str(if prefix == 1 { "get " } else { "set " })
            .map_err(Abrupt::from)
            .and_then(|p| {
                self.tpush(p.into())?;
                Ok(self.heap.concat(p, base)?)
            });
        self.trunc(mark);
        let joined = joined?;
        Ok(self.heap.intern(joined)?.into())
    }

    fn push_script(&mut self, code_obj: ObjRef) -> X<()> {
        let code = match self.heap.class(code_obj)? {
            Class::Code(c) => c.try_clone().map_err(oom)?,
            _ => return Err(fault()),
        };
        let base = self.heap.registers_len();
        let global = self.intr(I::Global)?;
        self.grow_registers(base, code.nregs)?;
        self.set_abs(off(base, REG_THIS)?, global)?;
        self.push_frame(Frame {
            continuation: None,
            eval: None,
            code_obj,
            code,
            env: None,
            env_depth: 0,
            strict_class: false,
            base,
            pc: 0,
            ret: NO_REG,
            construct: false,
        })
    }

    // Registers.

    pub(crate) fn abs(&self, at: u32) -> X<Value> {
        self.heap
            .registers
            .get(at as usize)
            .copied()
            .ok_or_else(fault)
    }

    pub(crate) fn set_abs(&mut self, at: u32, v: Value) -> X<()> {
        *self.heap.registers.get_mut(at as usize).ok_or_else(fault)? = v;
        Ok(())
    }

    /// Makes the registers reach `base + n`, the new ones `undefined`.
    fn grow_registers(&mut self, base: u32, n: u32) -> X<()> {
        let end = base.checked_add(n).ok_or_else(fault)? as usize;
        let len = self.heap.registers.len();
        if end > len {
            let more = end - len;
            self.heap.pinned(&[], |h| {
                h.safepoint()?;
                h.retry(|h| Ok(h.registers.try_reserve(more)?))
            })?;
            for _ in 0..more {
                self.heap
                    .registers
                    .push_within_capacity(Value::UNDEFINED)
                    .map_err(|_| fault())?;
            }
        }
        Ok(())
    }

    /// Makes the registers end where the frame back on top of the stack
    /// ends. A callee's window starts inside its caller's, so the
    /// callee's own callees may have cut the stack below the caller's end;
    /// what they cut was the caller's dead temporaries, past its call's
    /// registers, and comes back `undefined`, into capacity the stack
    /// already had, so nothing is allocated with a result in hand.
    fn fit_registers(&mut self, end: u32) -> X<()> {
        let len = self.heap.registers_len();
        if len > end {
            self.heap.truncate_registers(end);
        }
        for _ in len..end {
            self.heap
                .registers
                .push_within_capacity(Value::UNDEFINED)
                .map_err(|_| Abrupt::from(Fault::Corrupt))?;
        }
        Ok(())
    }

    /// Roots a value past the frames' registers until `trunc`.
    pub(crate) fn tpush(&mut self, v: Value) -> X<u32> {
        Ok(self.heap.push_register(v)?)
    }

    pub(crate) fn trunc(&mut self, mark: u32) {
        self.heap.truncate_registers(mark);
    }

    fn push_frame(&mut self, frame: Frame) -> X<()> {
        if self.heap.frames.len() == self.heap.frames.capacity() {
            // The frame's code and environment are reachable from the
            // callee register; reserving first keeps them so.
            self.heap.pinned(&[], |h| {
                h.safepoint()?;
                h.retry(|h| Ok(h.frames.try_reserve(1)?))
            })?;
        }
        self.heap
            .frames
            .push_within_capacity(frame)
            .map_err(|_| Abrupt::from(Fault::Corrupt))
    }

    fn frame(&self) -> X<&Frame> {
        self.heap.frames.last().ok_or_else(fault)
    }

    fn strict(&self) -> X<bool> {
        let f = self.frame()?;
        Ok(f.code.strict || f.strict_class)
    }

    fn frame_mut(&mut self) -> X<&mut Frame> {
        self.heap.frames.last_mut().ok_or_else(fault)
    }

    // The loop.

    /// Runs until the frame at index `stop` returns, giving its value.
    pub(crate) fn execute(&mut self, host: &mut dyn Host, stop: usize) -> X<Value> {
        loop {
            match self.run(host, stop) {
                Err(Abrupt::Throw) => {
                    if let Flow::Exit(v) = self.unwind(host, stop)? {
                        return Ok(v);
                    }
                }
                done => return done,
            }
        }
    }

    fn run(&mut self, host: &mut dyn Host, stop: usize) -> X<Value> {
        loop {
            let (code, base) = {
                let f = self.frame()?;
                (f.code.try_clone().map_err(oom)?, f.base)
            };
            let depth = self.heap.frames.len();
            loop {
                // Stop before decoding, charging or advancing the PC.
                // The preceding instruction has rooted its result.
                if self.fuel <= 0 && self.native_depth == 0 {
                    return Err(Abrupt::Suspend);
                }
                let pc = self.frame()?.pc;
                match self.instruction(host, &code, base, pc, stop)? {
                    Flow::Next => {}
                    Flow::Frame => break,
                    Flow::Exit(v) => return Ok(v),
                }
                if self.heap.frames.len() != depth {
                    break;
                }
            }
        }
    }

    /// Backward exception handlers and job boundaries.
    fn checkpoint(&mut self) -> X<()> {
        if self.options.stress {
            self.heap.collect()?;
        }
        if self.fuel <= 0 && self.native_depth == 0 {
            return Err(Abrupt::Suspend);
        }
        Ok(())
    }

    fn tick(&mut self, host: &mut dyn Host) -> X<()> {
        self.countdown = self.countdown.saturating_sub(1);
        if self.countdown == 0 {
            self.countdown = CHECK_EVERY;
            self.check_host(host)?;
        }
        Ok(())
    }

    pub(crate) fn check_host(&mut self, host: &mut dyn Host) -> X<()> {
        Self::check_limits(host)
    }
    fn check_limits(host: &mut dyn Host) -> X<()> {
        if host.cancelled() {
            return Err(Termination::Cancelled.into());
        }
        if let Some(deadline) = host.deadline() {
            if host.now() >= deadline {
                return Err(Termination::Deadline.into());
            }
        }
        Ok(())
    }

    /// Pops frames to the innermost handler of the exception, above
    /// `stop`. An async frame rejects its promise at this boundary.
    fn unwind(&mut self, host: &mut dyn Host, stop: usize) -> X<Flow> {
        loop {
            if self.heap.frames.len() <= stop {
                return Err(Abrupt::Throw);
            }
            let pc = self.frame()?.pc;
            let found = {
                let f = self.frame()?;
                let h = f
                    .code
                    .handlers
                    .iter()
                    .find(|h| h.start < pc && pc <= h.end)
                    .map(|h| (h.target, h.scope));
                h
            };
            if let Some((target, scope)) = found {
                let depth = {
                    let code = &self.frame()?.code;
                    let mut d = 0u32;
                    let mut s = scope;
                    while s != ROOT {
                        d += 1;
                        s = code.scopes.get(s as usize).ok_or_else(fault)?.parent;
                    }
                    d
                };
                while self.frame()?.env_depth > depth {
                    let env = self.frame()?.env.ok_or_else(fault)?;
                    let parent = self.heap.env_parent(env)?;
                    let f = self.frame_mut()?;
                    f.env = parent;
                    f.env_depth -= 1;
                }
                let (base, nregs) = {
                    let f = self.frame()?;
                    (f.base, f.code.nregs)
                };
                let end = base.checked_add(nregs).ok_or_else(fault)?;
                self.fit_registers(end)?;
                // Leaving a class ends strict evaluation. The internal
                // yield* handler restores it if still inside the class.
                self.frame_mut()?.strict_class = false;
                self.frame_mut()?.pc = target;
                // Charge backward handlers like backward jumps. A task
                // can resume at any handler with the exception in flight.
                if target < pc {
                    self.fuel = self.fuel.saturating_sub(FUEL_BACK_EDGE);
                    self.checkpoint()?;
                }
                return Ok(Flow::Frame);
            }
            if self.frame()?.code.kind.async_generator() && self.frame()?.continuation.is_some() {
                let reason = core::mem::replace(&mut self.heap.thrown, Value::UNDEFINED);
                return self.finish_async_generator(host, reason, true, stop);
            }
            if let Some(owner) = self.frame()?.continuation {
                self.complete_frame(owner)?;
            }
            if self.async_body()? {
                let promise = self.async_result()?;
                self.reject_promise(host, promise, self.heap.thrown)?;
                self.heap.thrown = Value::UNDEFINED;
                return self.return_to_caller(promise.into(), stop);
            }
            // The remaining module frames are siblings or importers,
            // never callers of a synchronously throwing module.
            if self.frame()?.code.kind == CodeKind::Module {
                let rank = self
                    .reg(self.frame()?.base, crate::bytecode::REG_CALLEE)?
                    .as_number()
                    .ok_or_else(fault)? as usize;
                self.failed_graph(rank, self.frame()?.code.referrer)?;
                self.release_gates(rank)?;
                return Err(Abrupt::Throw);
            }
            self.heap.frames.pop();
            if self.heap.frames.len() > stop {
                let (base, nregs) = {
                    let f = self.frame()?;
                    (f.base, f.code.nregs)
                };
                let end = base.checked_add(nregs).ok_or_else(fault)?;
                self.fit_registers(end)?;
            }
        }
    }

    // Calls.

    /// IsCallable (§7.2.3).
    pub(crate) fn callable(&self, v: Value) -> X<bool> {
        let Some(o) = v.object() else {
            return Ok(false);
        };
        Ok(matches!(
            self.heap.class(o)?,
            Class::Closure { code: Some(_), .. }
                | Class::Native(_)
                | Class::Promise(Record::Function(..))
                | Class::Bound { .. }
                | Class::Proxy { callable: true, .. }
                | Class::Revoker(_)
        ))
    }

    /// Enters a function whose callee, `this`, new.target slot and
    /// arguments are in registers from `base`. A built-in runs at once and
    /// gives its value. Bound functions, Function's `call` and `apply`,
    /// and Reflect's `apply` and `construct` unwrap in registers, so calls
    /// through them add no Rust frame.
    fn enter(
        &mut self,
        host: &mut dyn Host,
        base: u32,
        argc: u32,
        ret: u32,
        construct: bool,
    ) -> X<Entered> {
        let new_target = if construct {
            self.abs(base)?
        } else {
            Value::UNDEFINED
        };
        self.enter_target(host, base, argc, ret, construct, new_target)
    }
    fn enter_target(
        &mut self,
        host: &mut dyn Host,
        base: u32,
        mut argc: u32,
        ret: u32,
        mut construct: bool,
        mut new_target: Value,
    ) -> X<Entered> {
        let mut steps = 0usize;
        let (code_obj, env, callee) = loop {
            steps += 1;
            if steps > MAX_FRAMES {
                return Err(self.throw(ErrorKind::Range, &[Piece::S("too much recursion")]));
            }
            if steps > 1 {
                self.fuel = self.fuel.saturating_sub(FUEL_CALL);
                self.tick(host)?;
            }
            let callee = self.abs(base)?;
            let class = match callee.object() {
                Some(o) => match self.heap.class(o)? {
                    Class::Closure {
                        code: Some(code),
                        env,
                        ..
                    } => Callee::Closure(*code, *env),
                    Class::Native(id) => Callee::Native(*id),
                    Class::Revoker(_) => Callee::Native(Native::ProxyRevoke as u32),
                    Class::Proxy {
                        callable: true,
                        constructible,
                        ..
                    } => Callee::Proxy(o, *constructible),
                    Class::Promise(Record::Function(id, _)) => Callee::Native(*id as u32),
                    Class::Bound { target, this, args } => {
                        Callee::Bound(*target, *this, args.len())
                    }
                    _ => Callee::None,
                },
                None => Callee::None,
            };
            match class {
                Callee::Closure(code, env) => break (code, env, callee),
                Callee::None => {
                    return Err(self.throw(
                        ErrorKind::Type,
                        &[Piece::V(callee), Piece::S(" is not a function")],
                    ));
                }
                Callee::Proxy(proxy, constructible) => {
                    if construct && !constructible {
                        return Err(self.type_error("Proxy target is not a constructor"));
                    }
                    // Forwarding replaces the callee. Keep the original
                    // new.target live across further lookups and calls.
                    if construct {
                        self.set_reg(base, REG_NEW_TARGET, new_target)?;
                    }
                    if let Some(v) = self.call_proxy(host, proxy, base, argc, new_target)? {
                        return Ok(Entered::Value(v));
                    }
                }
                Callee::Native(id) => {
                    let n = natives::native(id)?;
                    if !construct && n == Native::FunctionCall {
                        // call(thisArg, ...args): the target is `this`.
                        let target = self.abs(off(base, REG_THIS)?)?;
                        let this = if argc > 0 {
                            self.abs(off(base, REG_PARAMS)?)?
                        } else {
                            Value::UNDEFINED
                        };
                        self.set_abs(base, target)?;
                        self.set_abs(off(base, REG_THIS)?, this)?;
                        self.charge(host, argc.min(1))?;
                        for i in 1..argc {
                            self.charge(host, 1)?;
                            let v = self.abs(off(off(base, REG_PARAMS)?, i)?)?;
                            self.set_abs(off(off(base, REG_PARAMS)?, i - 1)?, v)?;
                        }
                        argc = argc.saturating_sub(1);
                        continue;
                    }
                    if !construct
                        && matches!(
                            n,
                            Native::FunctionApply | Native::ReflectApply | Native::ReflectConstruct
                        )
                    {
                        (argc, new_target) = self.spread_apply(host, base, argc, n)?;
                        construct = !new_target.is_undefined();
                        continue;
                    }
                    if construct && !natives::is_constructor(id) {
                        return Err(self.throw(
                            ErrorKind::Type,
                            &[Piece::V(callee), Piece::S(" is not a constructor")],
                        ));
                    }
                    let this = if construct {
                        self.set_abs(off(base, REG_NEW_TARGET)?, new_target)?;
                        Value::UNDEFINED
                    } else {
                        self.abs(off(base, REG_THIS)?)?
                    };
                    let a = natives::Args {
                        this,
                        at: off(base, REG_PARAMS)?,
                        argc,
                        new_target,
                        callee,
                    };
                    if matches!(
                        n,
                        Native::GeneratorNext | Native::GeneratorReturn | Native::GeneratorThrow
                    ) {
                        return self.resume_generator(host, n, &a, base, ret);
                    }
                    if matches!(
                        n,
                        Native::AsyncGeneratorNext
                            | Native::AsyncGeneratorReturn
                            | Native::AsyncGeneratorThrow
                    ) {
                        return self.async_request(host, n, &a, base, ret);
                    }
                    let v = self.call_native(host, id, a)?;
                    return Ok(Entered::Value(v));
                }
                Callee::Bound(target, this, k) => {
                    if construct && new_target == callee {
                        new_target = target;
                    }
                    let k = u32::try_from(k).map_err(|_| fault())?;
                    let total = argc.checked_add(k).ok_or_else(fault)?;
                    if total as usize > MAX_ARGUMENTS {
                        return Err(self.throw(
                            ErrorKind::Range,
                            &[Piece::S("too many arguments in function call")],
                        ));
                    }
                    let args_at = base.checked_add(REG_PARAMS).ok_or_else(fault)?;
                    if k > 0 {
                        // Each argument moves: charged as a built-in's work.
                        self.grow_registers(base, REG_PARAMS + total)?;
                        for i in (0..argc).rev() {
                            self.charge(host, 1)?;
                            let v = self.abs(off(args_at, i)?)?;
                            self.set_abs(off(off(args_at, k)?, i)?, v)?;
                        }
                    }
                    let o = callee.object().ok_or_else(fault)?;
                    for i in 0..k {
                        self.charge(host, 1)?;
                        let v = match self.heap.class(o)? {
                            Class::Bound { args, .. } => {
                                args.get(i as usize).copied().ok_or_else(fault)?
                            }
                            _ => return Err(fault()),
                        };
                        self.set_abs(off(args_at, i)?, v)?;
                    }
                    self.set_abs(base, target)?;
                    self.set_abs(off(base, REG_THIS)?, this)?;
                    argc = total;
                }
            }
        };
        let code = match self.heap.class(code_obj)? {
            Class::Code(c) => c.try_clone().map_err(oom)?,
            _ => return Err(fault()),
        };
        if !construct && code.kind.class() {
            return Err(self.type_error("Class constructor requires new"));
        }
        if construct && !code.kind.constructor() {
            return Err(self.throw(
                ErrorKind::Type,
                &[Piece::V(callee), Piece::S(" is not a constructor")],
            ));
        }
        if self.heap.frames.len() >= MAX_FRAMES {
            return Err(self.throw(ErrorKind::Range, &[Piece::S("too much recursion")]));
        }
        let this_at = off(base, REG_THIS)?;
        let new_target_at = off(base, REG_NEW_TARGET)?;
        if construct {
            if code.kind.derived() {
                self.set_abs(this_at, Value::HOLE)?;
            } else {
                let proto = self.proto_from_ctor(host, new_target, I::ObjectProto)?;
                let this = self.heap.alloc_object(Some(proto))?;
                self.set_abs(this_at, this.into())?;
            }
            self.set_abs(new_target_at, new_target)?;
        } else {
            self.set_abs(new_target_at, Value::UNDEFINED)?;
            if !code.strict && !code.kind.arrow() {
                // OrdinaryCallBindThis (§10.2.1.2): sloppy code's `this` is
                // the global object for undefined and null, else an object.
                let this = self.abs(this_at)?;
                if this.is_undefined() || this.is_null() {
                    let global = self.intr(I::Global)?;
                    self.set_abs(this_at, global)?;
                } else if this.object().is_none() {
                    let boxed = self.object_of(this)?;
                    self.set_abs(this_at, boxed.into())?;
                }
            }
        }
        self.grow_registers(base, code.nregs)?;
        let at = off(base, REG_PARAMS)?;
        let arguments = if code.arguments_reg != NO_REG {
            let mapped = (!code.strict && code.simple).then_some(code.nparams);
            Some(self.make_arguments(host, at, argc, callee, mapped)?)
        } else {
            None
        };
        let rest = if code.rest {
            let first = code.nparams.checked_sub(1).ok_or_else(fault)?;
            let array = self.rooted(|e| {
                if let Some(args) = arguments {
                    e.tpush(args.into())?;
                }
                let arr = e.new_array()?;
                e.tpush(arr.into())?;
                for i in first..argc {
                    e.charge(host, 1)?;
                    let v = e.abs(off(at, i)?)?;
                    e.array_append(arr, v)?;
                }
                Ok(arr)
            })?;
            Some((first, array))
        } else {
            None
        };
        let given = argc.min(code.nparams);
        for r in REG_PARAMS.saturating_add(given)..code.nregs {
            self.set_abs(off(base, r)?, Value::UNDEFINED)?;
        }
        if let Some((first, arr)) = rest {
            self.set_abs(off(at, first)?, arr.into())?;
        }
        if let Some(a) = arguments {
            self.set_abs(off(base, code.arguments_reg)?, a.into())?;
        }
        if code.kind.async_function() {
            let promise = self.pending_promise()?;
            self.set_abs(off(at, code.nparams)?, promise.into())?;
        }
        // Past the frame's registers lie only arguments beyond its
        // parameters, which `arguments` already holds if it is made (apply
        // and a bound function grow the stack for them), and the caller's
        // dead temporaries above the call: let go here rather than held
        // until the frame returns, which gives them back as `undefined`.
        let end = off(base, code.nregs)?;
        if self.heap.registers_len() > end {
            self.heap.truncate_registers(end);
        }
        self.push_frame(Frame {
            continuation: None,
            eval: None,
            code_obj,
            code,
            env,
            env_depth: 0,
            strict_class: false,
            base,
            pc: 0,
            ret,
            construct,
        })?;
        Ok(Entered::Frame)
    }

    /// Proxy [[Call]] and [[Construct]] (§10.5.12–13). An absent trap
    /// continues the caller's dispatch loop with the same arguments.
    fn call_proxy(
        &mut self,
        host: &mut dyn Host,
        proxy: ObjRef,
        base: u32,
        argc: u32,
        new_target: Value,
    ) -> X<Option<Value>> {
        self.rooted(|e| {
            let construct = !new_target.is_undefined();
            let name = if construct { "construct" } else { "apply" };
            let (target, handler, trap) = e.proxy_trap(host, proxy, name)?;
            let Some(trap) = trap else {
                e.set_abs(base, target.into())?;
                return Ok(None);
            };
            // The originals stay in registers through array creation.
            let start = off(base, REG_PARAMS)?;
            let mut elements = e
                .heap
                .retry(|h| Ok(BudgetVec::with_capacity(&h.budget, argc as usize)?))?;
            for i in 0..argc {
                e.charge(host, 1)?;
                let value = e.abs(off(start, i)?)?;
                elements.push_within_capacity(value).map_err(|_| fault())?;
            }
            let array = e.heap.alloc_class(
                Some(e.intr_obj(I::ArrayProto)?),
                Class::Array {
                    elements,
                    length: argc,
                },
            )?;
            let args = if construct {
                [target.into(), array.into(), new_target]
            } else {
                [target.into(), e.reg(base, REG_THIS)?, array.into()]
            };
            let result = e.call(host, trap, handler.into(), &args)?;
            if construct && result.object().is_none() {
                return Err(e.type_error("Proxy construct trap must return an object"));
            }
            Ok(Some(result))
        })
    }

    fn spread_arguments(&mut self, host: &mut dyn Host, call: u32, direct_eval: bool) -> X<u32> {
        let staging = off(call, REG_NEW_TARGET)?;
        let array = self.abs(staging)?.object().ok_or_else(fault)?;
        let len = self.elements_len(array)?;
        if len as usize > MAX_ARGUMENTS {
            self.set_abs(staging, Value::UNDEFINED)?;
            return Err(self.throw(
                ErrorKind::Range,
                &[Piece::S("too many arguments in function call")],
            ));
        }
        // All arguments have been evaluated. Direct eval reads only the first.
        let len = if direct_eval { len.min(1) } else { len };
        let start = off(call, REG_PARAMS)?;
        self.grow_registers(start, len)?;
        for i in 0..len {
            self.charge(host, 1)?;
            let value = self.element(array, i)?;
            if value == Value::HOLE {
                return Err(fault());
            }
            self.set_abs(off(start, i)?, value)?;
        }
        self.set_abs(staging, Value::UNDEFINED)?;
        Ok(len)
    }

    /// Function.prototype.apply (§20.2.3.1) and Reflect.apply and
    /// construct (§28.1). Reuse the call window, so chains of calls
    /// through these built-ins take no additional Rust frames.
    fn spread_apply(
        &mut self,
        host: &mut dyn Host,
        base: u32,
        argc: u32,
        native: Native,
    ) -> X<(u32, Value)> {
        let args = off(base, REG_PARAMS)?;
        let arg = |i| {
            if i < argc {
                self.abs(off(args, i)?)
            } else {
                Ok(Value::UNDEFINED)
            }
        };
        let (target, this, list, new_target) = match native {
            Native::FunctionApply => (
                self.abs(off(base, REG_THIS)?)?,
                arg(0)?,
                arg(1)?,
                Value::UNDEFINED,
            ),
            Native::ReflectApply => (arg(0)?, arg(1)?, arg(2)?, Value::UNDEFINED),
            Native::ReflectConstruct => {
                let target = arg(0)?;
                let list = arg(1)?;
                let new_target = if argc > 2 { arg(2)? } else { target };
                if !self.constructor(host, target)?
                    || (argc > 2 && !self.constructor(host, new_target)?)
                {
                    return Err(self.type_error("Reflect.construct requires constructors"));
                }
                (target, Value::UNDEFINED, list, new_target)
            }
            _ => return Err(fault()),
        };
        if native != Native::ReflectConstruct && !self.callable(target)? {
            return Err(self.throw(
                ErrorKind::Type,
                &[Piece::V(target), Piece::S(" is not a function")],
            ));
        }
        self.set_abs(base, target)?;
        self.set_abs(off(base, REG_THIS)?, this)?;
        // Moving gathered arguments down can overwrite new.target's
        // original register before the constructor reads its prototype.
        self.set_abs(off(base, REG_NEW_TARGET)?, new_target)?;
        if native == Native::FunctionApply && (list.is_undefined() || list.is_null()) {
            return Ok((0, new_target));
        }
        if list.object().is_none() {
            return Err(self.throw(
                ErrorKind::Type,
                &[Piece::S("CreateListFromArrayLike called on non-object")],
            ));
        }
        // The list stays rooted where it is read from; its elements are
        // gathered above every live register, then moved down.
        let top = self.heap.registers_len();
        let r = (|| -> X<u32> {
            self.tpush(list)?;
            let len = self.length_of(host, list)?;
            if len > MAX_ARGUMENTS as f64 {
                return Err(self.throw(
                    ErrorKind::Range,
                    &[Piece::S("too many arguments in function call")],
                ));
            }
            let len = len as u32;
            let from = top.checked_add(1).ok_or_else(fault)?;
            self.grow_registers(from, len)?;
            for i in 0..len {
                self.charge(host, 1)?;
                let v = self.get(host, list, Key::Index(i))?;
                self.set_abs(from.checked_add(i).ok_or_else(fault)?, v)?;
            }
            self.grow_registers(args, len)?;
            for i in 0..len {
                self.charge(host, 1)?;
                let v = self.abs(from.checked_add(i).ok_or_else(fault)?)?;
                self.set_abs(args.checked_add(i).ok_or_else(fault)?, v)?;
            }
            Ok(len)
        })();
        let end = match r {
            // Grown already to `base + REG_PARAMS + len`, which did not wrap.
            Ok(len) => base.saturating_add(REG_PARAMS).saturating_add(len).max(top),
            Err(_) => top,
        };
        self.trunc(end);
        r.map(|len| (len, new_target))
    }

    /// §10.4.4.6–7. Sloppy simple functions supply their formal count
    /// for mapping and expose `callee`. Others use %ThrowTypeError%.
    fn make_arguments(
        &mut self,
        host: &mut dyn Host,
        at: u32,
        argc: u32,
        callee: Value,
        mapped: Option<u32>,
    ) -> X<ObjRef> {
        let proto = self.intr_obj(I::ObjectProto)?;
        let count = argc.min(mapped.unwrap_or(0)) as usize;
        let slots = self
            .heap
            .retry(|h| Ok(BudgetVec::filled(&h.budget, count, None)?))?;
        let obj = self.heap.alloc_class(
            Some(proto),
            Class::Arguments {
                env: None,
                slots,
                links: 0,
            },
        )?;
        let mark = self.tpush(obj.into())?;
        let r = (|| -> X<()> {
            for i in 0..argc {
                self.charge(host, 1)?;
                let key = self.index_atom(i, true)?.ok_or_else(fault)?;
                let v = self.abs(off(at, i)?)?;
                self.heap
                    .define_own(obj, PropertyKey::String(key), v, Attrs::DEFAULT)?;
            }
            let key = PropertyKey::String(self.intr_atom(I::Length)?);
            let attrs = Attrs::new(Attrs::WRITABLE | Attrs::CONFIGURABLE);
            self.heap
                .define_own(obj, key, Value::number(f64::from(argc)), attrs)?;
            let key = PropertyKey::String(self.intr_atom(I::Callee)?);
            if mapped.is_none() {
                let thrower = self.intr(I::ThrowTypeError)?;
                let pair = self.heap.alloc_class(
                    None,
                    Class::Accessor {
                        get: thrower,
                        set: thrower,
                    },
                )?;
                self.heap
                    .define_own(obj, key, pair.into(), Attrs::new(Attrs::ACCESSOR))?;
            } else {
                self.heap.define_own(obj, key, callee, attrs)?;
            }
            let iterator = self.intr(I::SymIterator)?.symbol().ok_or_else(fault)?;
            let values = self.intr(I::ArrayValues)?;
            self.heap
                .define_own(obj, PropertyKey::Symbol(iterator), values, attrs)?;
            Ok(())
        })();
        self.trunc(mark);
        r?;
        Ok(obj)
    }

    /// Calls `callee` from Rust, re-entering the interpreter: a built-in's
    /// callback (td-js/DESIGN.md, "Frames"). At most `MAX_CALL_ARGS`
    /// arguments, pinned until they reach registers.
    pub(crate) fn call(
        &mut self,
        host: &mut dyn Host,
        callee: Value,
        this: Value,
        args: &[Value],
    ) -> X<Value> {
        self.invoke(host, callee, this, args, false)
    }
    fn invoke(
        &mut self,
        host: &mut dyn Host,
        callee: Value,
        this: Value,
        args: &[Value],
        construct: bool,
    ) -> X<Value> {
        if self.native_depth >= MAX_NATIVE_DEPTH {
            return Err(self.throw(ErrorKind::Range, &[Piece::S("too much recursion")]));
        }
        if args.len() > MAX_CALL_ARGS {
            return Err(fault());
        }
        let argc = u32::try_from(args.len()).map_err(|_| fault())?;
        let base = self.heap.registers_len();
        let mut values = [Value::UNDEFINED; 3 + MAX_CALL_ARGS];
        values[0] = callee;
        values[1] = this;
        for (slot, &a) in values.iter_mut().skip(3).zip(args) {
            *slot = a;
        }
        let n = 3 + args.len();
        let mut edges = [crate::heap::Edge::Value(Value::UNDEFINED); 2 + MAX_CALL_ARGS];
        edges[0] = crate::heap::Edge::Value(callee);
        edges[1] = crate::heap::Edge::Value(this);
        for (slot, &a) in edges.iter_mut().skip(2).zip(args) {
            *slot = crate::heap::Edge::Value(a);
        }
        self.heap.pinned(&edges, |h| {
            h.safepoint()?;
            h.retry(|h| Ok(h.registers.try_reserve(n)?))
        })?;
        for &v in values.iter().take(n) {
            self.heap
                .registers
                .push_within_capacity(v)
                .map_err(|_| fault())?;
        }
        self.native_depth += 1;
        let r = (|| -> X<Value> {
            match self.enter(host, base, argc, NO_REG, construct)? {
                Entered::Value(v) => Ok(v),
                Entered::Frame => {
                    let stop = self.heap.frames.len().checked_sub(1).ok_or_else(fault)?;
                    self.execute(host, stop)
                }
            }
        })();
        self.native_depth -= 1;
        self.trunc(base);
        r
    }

    // Errors.

    /// Throws a new error of `kind` with the message the pieces make;
    /// what to propagate.
    pub(crate) fn throw(&mut self, kind: ErrorKind, pieces: &[Piece<'_>]) -> Abrupt {
        match self.make_error(kind, pieces) {
            Ok(e) => {
                self.heap.thrown = e.into();
                Abrupt::Throw
            }
            Err(a) => a,
        }
    }

    fn make_error(&mut self, kind: ErrorKind, pieces: &[Piece<'_>]) -> X<ObjRef> {
        let mut units = [0u16; 240];
        let mut len = 0usize;
        for piece in pieces {
            match *piece {
                Piece::S(s) => {
                    for u in s.encode_utf16() {
                        if let Some(slot) = units.get_mut(len) {
                            *slot = u;
                            len += 1;
                        }
                    }
                }
                Piece::V(v) => self.describe(v, &mut units, &mut len)?,
            }
        }
        let proto = self.intr_obj(match kind {
            ErrorKind::Type => I::TypeErrorProto,
            ErrorKind::Reference => I::ReferenceErrorProto,
            ErrorKind::Range => I::RangeErrorProto,
            ErrorKind::Syntax => I::SyntaxErrorProto,
            ErrorKind::Eval => I::EvalErrorProto,
            ErrorKind::Uri => I::UriErrorProto,
        })?;
        let e = self.heap.alloc_class(Some(proto), Class::Error)?;
        // A rejection reason need never be thrown.
        self.rooted(|engine| {
            engine.tpush(e.into())?;
            let text = units.get(..len).ok_or_else(fault)?;
            let message = engine.heap.alloc_string(StrView::Utf16(text))?;
            let key = PropertyKey::String(engine.intr_atom(I::Message)?);
            let attrs = Attrs::new(Attrs::WRITABLE | Attrs::CONFIGURABLE);
            engine.heap.define_own(e, key, message.into(), attrs)?;
            Ok(e)
        })
    }

    /// A value as an error message shows it, without running script.
    fn describe(&self, v: Value, units: &mut [u16], len: &mut usize) -> X<()> {
        let mut put = |s: &mut dyn Iterator<Item = u16>| {
            for u in s {
                if let Some(slot) = units.get_mut(*len) {
                    *slot = u;
                    *len += 1;
                }
            }
        };
        match v.kind() {
            crate::ValueKind::BigInt => put(&mut "a BigInt".encode_utf16()),
            crate::ValueKind::String => {
                let s = v.string().ok_or_else(fault)?;
                match self.heap.str_ref(s)?.view() {
                    Some(view) => put(&mut view.units().take(60)),
                    None => put(&mut "a string".encode_utf16()),
                }
            }
            crate::ValueKind::Number => {
                let mut text = [0u8; numconv::NUMBER_TEXT];
                let n = numconv::number_to_text(v.as_number().unwrap_or(f64::NAN), &mut text);
                put(&mut text.iter().take(n).map(|&b| u16::from(b)));
            }
            crate::ValueKind::Undefined => put(&mut "undefined".encode_utf16()),
            crate::ValueKind::Null => put(&mut "null".encode_utf16()),
            crate::ValueKind::Boolean => put(&mut if v == Value::TRUE {
                "true".encode_utf16()
            } else {
                "false".encode_utf16()
            }),
            crate::ValueKind::Symbol => put(&mut "Symbol()".encode_utf16()),
            crate::ValueKind::Object => {
                let f = self.callable(v)?;
                put(&mut if f { "function" } else { "object" }.encode_utf16());
            }
        }
        Ok(())
    }
}

/// A script made ready to run, or the early error it throws instead.
enum Prepared {
    Program(Program),
    EarlyError(&'static str),
}

#[derive(Clone, Copy)]
enum AstText {
    Atom(u32),
    Text(crate::ast::Text),
}

/// What an instruction did to the frames.
pub(crate) enum Flow {
    Next,
    /// A frame was pushed or popped.
    Frame,
    /// The frame at `stop` returned this.
    Exit(Value),
}

/// What entering a callee did: pushed its frame, or ran a built-in.
pub(crate) enum Entered {
    Frame,
    Value(Value),
}

/// A callee as `enter` unwraps it.
enum Callee {
    Closure(ObjRef, Option<EnvRef>),
    Native(u32),
    Bound(Value, Value, usize),
    Proxy(ObjRef, bool),
    None,
}

impl Engine {
    fn reg(&self, base: u32, r: u32) -> X<Value> {
        self.abs(base.checked_add(r).ok_or_else(fault)?)
    }

    fn set_reg(&mut self, base: u32, r: u32, v: Value) -> X<()> {
        self.set_abs(base.checked_add(r).ok_or_else(fault)?, v)
    }

    fn env_at(&self, depth: u32) -> X<EnvRef> {
        let mut env = self.frame()?.env.ok_or_else(fault)?;
        for _ in 0..depth {
            env = self.heap.env_parent(env)?.ok_or_else(fault)?;
        }
        Ok(env)
    }

    #[allow(clippy::too_many_lines)]
    fn instruction(
        &mut self,
        host: &mut dyn Host,
        code: &Code,
        base: u32,
        pc: u32,
        stop: usize,
    ) -> X<Flow> {
        let ops: &[u8] = &code.ops;
        let at = pc as usize;
        let op = ops
            .get(at)
            .and_then(|&b| Op::from_byte(b))
            .ok_or_else(fault)?;
        let a = |i: usize| operand(ops, at, i).ok_or_else(fault);
        let next = pc.checked_add(op.len() as u32).ok_or_else(fault)?;
        let cost = match op {
            Op::Call
            | Op::SuperCall
            | Op::Eval
            | Op::New
            | Op::RestProps
            | Op::CopyProps
            | Op::Import
            | Op::ImportSource
            | Op::ImportDefer
            | Op::Await
            | Op::GeneratorStart
            | Op::Yield
            | Op::YieldResult
            | Op::AsyncDelegateResult
            | Op::Delegate
            | Op::IterStart
            | Op::AsyncIterStart
            | Op::AsyncIterNext
            | Op::AsyncIterUnpack
            | Op::AsyncIterReturn
            | Op::IterStep
            | Op::IterSkip
            | Op::IterClose
            | Op::IterCloseThrow => FUEL_CALL,
            Op::Class
            | Op::PrivateName
            | Op::NewObject
            | Op::NewRegExp
            | Op::NewArray
            | Op::MakeClosure
            | Op::PushEnv
            | Op::CopyEnv
            | Op::ForInStart => FUEL_ALLOC,
            Op::GetPrivate
            | Op::SetPrivate
            | Op::GetSuper
            | Op::SetSuper
            | Op::HasPrivate
            | Op::GetProp
            | Op::SetProp
            | Op::GetElem
            | Op::SetElem
            | Op::GetGlobal
            | Op::GetCallee
            | Op::GetResolved
            | Op::SetGlobal
            | Op::Resolve
            | Op::PutResolved
            | Op::SetAnnex
            | Op::DeleteProp
            | Op::DeleteElem
            | Op::In
            | Op::Instanceof
            | Op::ForInNext => FUEL_PROPERTY,
            _ => FUEL_PLAIN,
        };
        // Any instruction that may jump backward, taken or not, is a back
        // edge for the extra fuel charge and stress collection.
        let mut backward = false;
        for (i, &kind) in op.operands().iter().enumerate() {
            if kind == crate::bytecode::Operand::Jump && a(i)? <= pc {
                backward = true;
            }
        }
        if self.options.stress && (backward || cost == FUEL_CALL) {
            self.heap.collect()?;
        }
        self.fuel = self.fuel.saturating_sub(cost);
        if backward {
            self.fuel = self.fuel.saturating_sub(FUEL_BACK_EDGE);
        }
        self.tick(host)?;
        self.frame_mut()?.pc = next;
        match op {
            Op::Nop => {}
            Op::LoadUndef => self.set_reg(base, a(0)?, Value::UNDEFINED)?,
            Op::LoadNull => self.set_reg(base, a(0)?, Value::NULL)?,
            Op::LoadTrue => self.set_reg(base, a(0)?, Value::TRUE)?,
            Op::LoadFalse => self.set_reg(base, a(0)?, Value::FALSE)?,
            Op::LoadHole => self.set_reg(base, a(0)?, Value::HOLE)?,
            Op::LoadInt => self.set_reg(base, a(0)?, Value::int(a(1)? as i32))?,
            Op::LoadConst => {
                let v = code.consts.get(a(1)? as usize).copied().ok_or_else(fault)?;
                self.set_reg(base, a(0)?, v)?;
            }
            Op::Move => {
                let v = self.reg(base, a(1)?)?;
                self.set_reg(base, a(0)?, v)?;
            }
            Op::GetEnv => {
                let env = self.env_at(a(1)?)?;
                let v = self.heap.env_get(env, a(2)?)?;
                self.set_reg(base, a(0)?, v)?;
            }
            Op::SetEnv => {
                let env = self.env_at(a(0)?)?;
                let v = self.reg(base, a(2)?)?;
                self.heap.env_set(env, a(1)?, v)?;
            }
            Op::MapArgument => {
                let obj = self
                    .reg(base, code.arguments_reg)?
                    .object()
                    .ok_or_else(fault)?;
                self.map_argument(obj, a(0)?, a(1)?)?;
            }
            Op::WithObject => {
                let env = self.frame()?.env.ok_or_else(fault)?;
                let o = self.object_of(self.reg(base, a(0)?)?)?;
                self.heap.env_mut(env)?.with_object = Some(o);
            }
            Op::VariableEnv | Op::BindName | Op::BindContext => {
                let env = self.frame()?.env.ok_or_else(fault)?;
                match op {
                    Op::VariableEnv => self.heap.env_mut(env)?.variable = true,
                    Op::BindName => {
                        let name = code
                            .consts
                            .get(a(0)? as usize)
                            .and_then(|v| v.string())
                            .ok_or_else(fault)?;
                        let names = self.env_names(env)?;
                        let tag = 4.0 * f64::from(a(1)?) + f64::from(a(2)?);
                        self.heap.define_own(
                            names,
                            PropertyKey::String(name),
                            Value::number(tag),
                            Attrs::new(Attrs::ENUMERABLE),
                        )?;
                    }
                    _ => {
                        if code.kind.method() {
                            self.heap.env_mut(env)?.method =
                                Some(self.abs(base)?.object().ok_or_else(fault)?);
                        }
                        *self
                            .heap
                            .env_mut(env)?
                            .context
                            .get_mut(a(1)? as usize)
                            .ok_or_else(fault)? = Some(a(0)?)
                    }
                }
            }
            Op::PushEnv => {
                let size = code.scopes.get(a(0)? as usize).ok_or_else(fault)?.size;
                let parent = self.frame()?.env;
                let env = self.heap.alloc_env_filled(parent, size, Value::HOLE)?;
                let f = self.frame_mut()?;
                f.env = Some(env);
                f.env_depth = f.env_depth.checked_add(1).ok_or_else(fault)?;
            }
            Op::PopEnv => {
                let env = self.frame()?.env.ok_or_else(fault)?;
                let parent = self.heap.env_parent(env)?;
                let f = self.frame_mut()?;
                f.env = parent;
                f.env_depth = f.env_depth.checked_sub(1).ok_or_else(fault)?;
            }
            Op::CopyEnv => {
                let env = self.frame()?.env.ok_or_else(fault)?;
                let copy = self.heap.copy_env(env)?;
                self.frame_mut()?.env = Some(copy);
            }
            Op::CheckHole => {
                if self.reg(base, a(0)?)? == Value::HOLE {
                    let name = code.consts.get(a(1)? as usize).copied().ok_or_else(fault)?;
                    return Err(self.throw(
                        ErrorKind::Reference,
                        &[
                            Piece::S("Cannot access '"),
                            Piece::V(name),
                            Piece::S("' before initialization"),
                        ],
                    ));
                }
            }
            Op::ThrowConst => {
                return Err(self.throw(
                    ErrorKind::Type,
                    &[Piece::S("Assignment to constant variable.")],
                ));
            }
            Op::GetGlobal
            | Op::GetCallee
            | Op::GetResolved
            | Op::SetGlobal
            | Op::Resolve
            | Op::PutResolved
            | Op::TypeofGlobal
            | Op::DeleteGlobal
            | Op::CheckLex
            | Op::CheckVar
            | Op::CheckDeclVar
            | Op::DeclVar
            | Op::DeclFunc
            | Op::DeclLex
            | Op::InitLex
            | Op::CheckFunc
            | Op::DeclAnnex
            | Op::SetAnnex => self.global_op(host, code, base, op, at)?,
            Op::Neg
            | Op::Pos
            | Op::BitNot
            | Op::Not
            | Op::Typeof
            | Op::BigLiteral
            | Op::ToNumeric
            | Op::Inc
            | Op::Dec
            | Op::ToStr
            | Op::ToKey => {
                let v = self.reg(base, a(1)?)?;
                let r = self.unary(host, op, v)?;
                self.set_reg(base, a(0)?, r)?;
            }
            Op::Add
            | Op::Sub
            | Op::Mul
            | Op::Div
            | Op::Rem
            | Op::Exp
            | Op::Shl
            | Op::Shr
            | Op::UShr
            | Op::BitAnd
            | Op::BitOr
            | Op::BitXor
            | Op::Eq
            | Op::Ne
            | Op::StrictEq
            | Op::StrictNe
            | Op::Lt
            | Op::Gt
            | Op::Le
            | Op::Ge
            | Op::Instanceof
            | Op::In => {
                let l = self.reg(base, a(1)?)?;
                let r = self.reg(base, a(2)?)?;
                let v = self.binary(host, op, l, r)?;
                self.set_reg(base, a(0)?, v)?;
            }
            Op::Jump => self.frame_mut()?.pc = a(0)?,
            Op::JumpIfTrue | Op::JumpIfFalse => {
                let v = self.reg(base, a(0)?)?;
                if self.truthy(v)? == (op == Op::JumpIfTrue) {
                    self.frame_mut()?.pc = a(1)?;
                }
            }
            Op::JumpIfDefined => {
                if !self.reg(base, a(0)?)?.is_undefined() {
                    self.frame_mut()?.pc = a(1)?;
                }
            }
            Op::JumpIfNullish | Op::JumpIfNotNullish => {
                let v = self.reg(base, a(0)?)?;
                let nullish = v.is_undefined() || v.is_null();
                if nullish == (op == Op::JumpIfNullish) {
                    self.frame_mut()?.pc = a(1)?;
                }
            }
            Op::JumpIfInt => {
                if self.reg(base, a(0)?)?.as_int() == Some(a(1)? as i32) {
                    self.frame_mut()?.pc = a(2)?;
                }
            }
            Op::NewRegExp => {
                let template = code
                    .consts
                    .get(a(1)? as usize)
                    .and_then(|v| v.object())
                    .ok_or_else(fault)?;
                let Class::RegExp(re) = self.heap.class(template)? else {
                    return Err(fault());
                };
                let re = re.try_clone().map_err(oom)?;
                let v = self.new_regexp(self.intr_obj(I::RegExpProto)?, re)?;
                self.set_reg(base, a(0)?, v)?;
            }
            Op::NewObject => {
                let proto = self.intr_obj(I::ObjectProto)?;
                let o = self.heap.alloc_object(Some(proto))?;
                self.set_reg(base, a(0)?, o.into())?;
            }
            Op::NewArray => {
                let o = self.new_array()?;
                self.set_reg(base, a(0)?, o.into())?;
            }
            Op::ArrayPush | Op::ArrayHole => {
                let arr = self.reg(base, a(0)?)?.object().ok_or_else(fault)?;
                let v = if op == Op::ArrayPush {
                    self.reg(base, a(1)?)?
                } else {
                    Value::HOLE
                };
                self.array_append(arr, v)?;
            }
            Op::CheckCoercible => {
                let v = self.reg(base, a(0)?)?;
                if v.is_null() || v.is_undefined() {
                    return Err(self.type_error("Cannot destructure null or undefined"));
                }
            }
            Op::CopyProps | Op::RestProps => {
                let dst = self.reg(base, a(0)?)?.object().ok_or_else(fault)?;
                let excluded = if op == Op::RestProps {
                    Some(self.reg(base, a(2)?)?.object().ok_or_else(fault)?)
                } else {
                    None
                };
                self.copy_properties(host, dst, self.reg(base, a(1)?)?, false, excluded)?;
            }
            Op::DefineField => {
                let o = self.reg(base, a(0)?)?;
                let key = code.consts.get(a(1)? as usize).copied().ok_or_else(fault)?;
                let v = self.reg(base, a(2)?)?;
                let key = self.key_of(host, key, true)?;
                self.define_data(host, o, key, v)?;
            }
            Op::DefineElem => {
                let o = self.reg(base, a(0)?)?;
                let key = self.reg(base, a(1)?)?;
                let key = self.key_of(host, key, true)?;
                let v = self.reg(base, a(2)?)?;
                self.define_data(host, o, key, v)?;
            }
            Op::DefineGetter | Op::DefineSetter => {
                let o = self.reg(base, a(0)?)?;
                let key = self.reg(base, a(1)?)?;
                let key = self.key_of(host, key, true)?;
                let f = self.reg(base, a(2)?)?;
                self.define_accessor(o, key, f, op == Op::DefineGetter)?;
            }
            Op::SetProtoLiteral => {
                let o = self.reg(base, a(0)?)?.object().ok_or_else(fault)?;
                let v = self.reg(base, a(1)?)?;
                if let Some(p) = v.object() {
                    self.heap.set_proto(o, Some(p))?;
                } else if v.is_null() {
                    self.heap.set_proto(o, None)?;
                }
            }
            Op::GetProp => {
                let o = self.reg(base, a(1)?)?;
                let key = code.consts.get(a(2)? as usize).copied().ok_or_else(fault)?;
                let v = match self
                    .heap
                    .named_data(&mut self.property_cache, o, key, None)?
                {
                    Some(v) => v,
                    None => {
                        let key = self.key_of(host, key, false)?;
                        self.get(host, o, key)?
                    }
                };
                self.set_reg(base, a(0)?, v)?;
            }
            Op::SetProp => {
                let o = self.reg(base, a(0)?)?;
                let key = code.consts.get(a(1)? as usize).copied().ok_or_else(fault)?;
                let v = self.reg(base, a(2)?)?;
                if self
                    .heap
                    .named_data(&mut self.property_cache, o, key, Some(v))?
                    .is_none()
                {
                    let key = self.key_of(host, key, true)?;
                    self.set(host, o, key, v, self.strict()?)?;
                }
            }
            Op::GetElem => {
                let o = self.reg(base, a(1)?)?;
                if o.is_undefined() || o.is_null() {
                    let k = self.reg(base, a(2)?)?;
                    return Err(self.read_error(o, k));
                }
                let key = self.reg(base, a(2)?)?;
                let key = self.key_of(host, key, false)?;
                let v = self.get(host, o, key)?;
                self.set_reg(base, a(0)?, v)?;
            }
            Op::SetElem => {
                let o = self.reg(base, a(0)?)?;
                if o.is_undefined() || o.is_null() {
                    let k = self.reg(base, a(1)?)?;
                    return Err(self.write_error(o, k));
                }
                let key = self.reg(base, a(1)?)?;
                let key = self.key_of(host, key, true)?;
                let v = self.reg(base, a(2)?)?;
                self.set(host, o, key, v, self.strict()?)?;
            }
            Op::DeleteProp | Op::DeleteElem => {
                let o = self.reg(base, a(1)?)?;
                let key = if op == Op::DeleteProp {
                    code.consts.get(a(2)? as usize).copied().ok_or_else(fault)?
                } else {
                    self.reg(base, a(2)?)?
                };
                if o.is_undefined() || o.is_null() {
                    return Err(self.throw(
                        ErrorKind::Type,
                        &[Piece::S("Cannot convert undefined or null to object")],
                    ));
                }
                let key = self.key_of(host, key, false)?;
                let done = self.delete(host, o, key, self.strict()?)?;
                self.set_reg(base, a(0)?, Value::bool(done))?;
            }
            Op::Call | Op::Eval | Op::New | Op::SuperCall => {
                let ret = base.checked_add(a(0)?).ok_or_else(fault)?;
                let call = base.checked_add(a(1)?).ok_or_else(fault)?;
                let direct_eval =
                    op == Op::Eval && self.is_native(self.abs(call)?, natives::Native::Eval)?;
                let argc = if a(2)? == crate::bytecode::SPREAD_ARGS {
                    self.spread_arguments(host, call, direct_eval)?
                } else {
                    a(2)?
                };
                if direct_eval {
                    let input = if argc == 0 {
                        Value::UNDEFINED
                    } else {
                        self.abs(off(call, REG_PARAMS)?)?
                    };
                    let value = self.perform_eval(host, input, true)?;
                    self.fit_registers(off(base, code.nregs)?)?;
                    self.set_abs(ret, value)?;
                    return Ok(Flow::Next);
                }
                let entered = if op == Op::SuperCall {
                    let argc = if a(2)? == crate::bytecode::FORWARD_ARGS {
                        self.forward_args(host, call, self.reg(base, code.arguments_reg)?)?
                    } else {
                        argc
                    };
                    let target = self.super_target(host)?;
                    self.enter_target(host, call, argc, ret, true, target)?
                } else {
                    self.enter(host, call, argc, ret, op == Op::New)?
                };
                return Ok(match entered {
                    Entered::Frame => Flow::Frame,
                    Entered::Value(v) => {
                        // A built-in reached through `apply` or a bound
                        // function ran on registers grown past this
                        // frame's; they root nothing once it returns.
                        // Fitting allocates nothing, so `v` stays.
                        let end = base.checked_add(code.nregs).ok_or_else(fault)?;
                        self.fit_registers(end)?;
                        self.set_abs(ret, v)?;
                        Flow::Next
                    }
                });
            }
            Op::StrictClass | Op::EndStrictClass => {
                self.frame_mut()?.strict_class = op == Op::StrictClass
            }
            Op::Class
            | Op::PrivateName
            | Op::ComputedName
            | Op::FieldName
            | Op::SetHome
            | Op::SetFields
            | Op::PublicElement
            | Op::PrivateElement
            | Op::Fields
            | Op::PrivateMethods
            | Op::NextField
            | Op::FieldValue
            | Op::GetPrivate
            | Op::SetPrivate
            | Op::HasPrivate
            | Op::CheckThis
            | Op::SuperThis
            | Op::SuperBase
            | Op::GetSuper
            | Op::SetSuper
            | Op::DeleteSuper
            | Op::SuperCtor
            | Op::BindThis => {
                self.class_op(host, base, code, op, a)?;
            }
            Op::MakeClosure => {
                let child = code
                    .children
                    .get(a(1)? as usize)
                    .copied()
                    .ok_or_else(fault)?;
                self.make_closure(base, a(0)?, child)?;
            }
            Op::Import | Op::ImportSource | Op::ImportDefer => {
                let specifier = self.reg(base, a(0)?)?;
                let options = self.reg(base, a(1)?)?;
                let promise = self.request_import(host, code.referrer, specifier, options, op)?;
                self.set_reg(base, a(0)?, promise.into())?;
            }
            Op::Await => {
                let value = self.reg(base, a(0)?)?;
                self.suspend_async(host, value, a(0)?, a(1)?)?;
                let promise = if code.kind.async_generator() {
                    self.current_request(self.frame()?.continuation.ok_or_else(fault)?)?
                        .promise
                } else {
                    self.async_result()?
                };
                return self.return_to_caller(promise.into(), stop);
            }
            Op::GeneratorStart => return self.new_generator(host, base, stop),
            Op::Yield | Op::YieldResult => {
                let owner = self.frame()?.continuation.ok_or_else(fault)?;
                let value = self.reg(base, a(0)?)?;
                if code.kind.async_generator() {
                    return self.async_yield(host, owner, a(0)?, a(1)?, stop);
                }
                let result = if op == Op::Yield {
                    self.iterator_result(host, value, false)?
                } else {
                    value
                };
                self.save_frame(host, owner, a(0)?, a(1)?)?;
                return self.return_to_caller(result, stop);
            }
            Op::Delegate => {
                let it = self.reg(base, a(0)?)?;
                let next = self.reg(base, a(1)?)?;
                let value = self.reg(base, a(2)?)?;
                let mode = self.reg(base, a(3)?)?.as_int().ok_or_else(fault)?;
                let (out, mode) = if code.kind.async_generator() {
                    self.async_delegate(host, it, next, value, mode)?
                } else {
                    self.delegate(host, it, next, value, mode)?
                };
                self.set_reg(base, a(2)?, out)?;
                self.set_reg(base, a(3)?, Value::int(mode))?;
            }
            Op::AsyncDelegateResult => {
                let result = self.reg(base, a(0)?)?;
                let mode = self.reg(base, a(1)?)?.as_int().ok_or_else(fault)?;
                let (out, mode) = self.async_delegate_result(host, result, mode)?;
                self.set_reg(base, a(0)?, out)?;
                self.set_reg(base, a(1)?, Value::int(mode))?;
            }
            Op::Return => {
                let v = self.reg(base, a(0)?)?;
                return self.leave(host, v, stop);
            }
            Op::Throw => {
                self.heap.thrown = self.reg(base, a(0)?)?;
                return Err(Abrupt::Throw);
            }
            Op::Catch => {
                let v = self.heap.thrown;
                self.heap.thrown = Value::UNDEFINED;
                self.set_reg(base, a(0)?, v)?;
            }
            Op::IterStart | Op::AsyncIterStart => {
                let src = self.reg(base, a(2)?)?;
                let (it, next) = self.rooted(|e| {
                    if op == Op::AsyncIterStart {
                        return e.async_iterator_record(host, src);
                    }
                    let method = e.iterator_method(host, src)?;
                    e.iterator_record(host, src, method)
                })?;
                self.set_reg(base, a(0)?, it)?;
                self.set_reg(base, a(1)?, next)?;
            }
            Op::AsyncIterNext => {
                let it = self.reg(base, a(1)?)?;
                let next = self.reg(base, a(2)?)?;
                let value = self.call(host, next, it, &[])?;
                self.set_reg(base, a(0)?, value)?;
            }
            Op::AsyncIterUnpack => {
                let result = self.reg(base, a(0)?)?;
                let value = self.iterator_value(host, result, true)?;
                self.set_reg(base, a(0)?, value.unwrap_or(Value::UNDEFINED))?;
                self.set_reg(base, a(1)?, Value::bool(value.is_none()))?;
            }
            Op::AsyncIterReturn => {
                let it = self.reg(base, a(1)?)?;
                if let Some(f) = self.get_method(host, it, self.intr_key(I::Return)?)? {
                    let result = self.call(host, f, it, &[])?;
                    self.set_reg(base, a(0)?, result)?;
                } else {
                    self.frame_mut()?.pc = a(2)?;
                }
            }
            Op::CheckIterResult => self.check_iter_result(self.reg(base, a(0)?)?)?,
            Op::IterStep | Op::IterSkip => {
                let read = op == Op::IterStep;
                let i = usize::from(read);
                let done = a(i + 2)?;
                let mut v = Value::UNDEFINED;
                if self.reg(base, done)? == Value::FALSE {
                    // Step failures do not call return during unwinding.
                    self.set_reg(base, done, Value::TRUE)?;
                    let it = self.reg(base, a(i)?)?;
                    let next = self.reg(base, a(i + 1)?)?;
                    if let Some(value) = self.iterator_step(host, it, next, read)? {
                        self.set_reg(base, done, Value::FALSE)?;
                        v = value;
                    }
                }
                if read {
                    self.set_reg(base, a(0)?, v)?;
                }
            }
            Op::IterClose | Op::IterCloseThrow => {
                if self.reg(base, a(1)?)? == Value::FALSE {
                    self.set_reg(base, a(1)?, Value::TRUE)?;
                    self.iterator_close(host, self.reg(base, a(0)?)?, op == Op::IterCloseThrow)?;
                }
            }
            Op::ForInStart => {
                let o = self.reg(base, a(1)?)?;
                let it = self.for_in_start(host, o)?;
                self.set_reg(base, a(0)?, it.into())?;
            }
            Op::ForInNext => {
                let it = self.reg(base, a(1)?)?.object().ok_or_else(fault)?;
                match self.for_in_next(host, it)? {
                    Some(key) => self.set_reg(base, a(0)?, key)?,
                    None => self.frame_mut()?.pc = a(2)?,
                }
            }
        }
        Ok(Flow::Next)
    }

    fn async_body(&self) -> X<bool> {
        let f = self.frame()?;
        Ok(f.code.kind.async_function()
            || (f.code.kind == CodeKind::Module
                && self.reg(f.base, REG_PARAMS)?.object().is_some()))
    }

    fn async_result(&self) -> X<ObjRef> {
        let f = self.frame()?;
        self.reg(f.base, off(REG_PARAMS, f.code.nparams)?)?
            .object()
            .ok_or_else(fault)
    }

    fn suspend_async(&mut self, host: &mut dyn Host, value: Value, dst: u32, mode: u32) -> X<()> {
        // PromiseResolve can throw synchronously. Save only after it
        // succeeds, with the original handler chain still active.
        self.rooted(|e| {
            let promise = e.intrinsic_promise_resolve(host, value)?;
            e.tpush(promise.into())?;
            let owner = match e.frame()?.continuation {
                Some(owner) => owner,
                None => {
                    let owner = e.heap.alloc_class(
                        None,
                        Class::Continuation(
                            Continuation::Executing,
                            crate::heap::object::Requests::Function(e.async_result()?),
                        ),
                    )?;
                    e.frame_mut()?.continuation = Some(owner);
                    owner
                }
            };
            e.save_frame(host, owner, dst, mode)?;
            e.attach_reaction(promise, crate::heap::promise::Reaction::Await(owner))
        })
    }

    fn leave(&mut self, host: &mut dyn Host, v: Value, stop: usize) -> X<Flow> {
        if self.frame()?.code.kind.async_generator() {
            return self.finish_async_generator(host, v, false, stop);
        }
        if self.async_body()? {
            let promise = self.async_result()?;
            if let Some(owner) = self.frame()?.continuation {
                self.complete_frame(owner)?;
            }
            self.resolve_promise(host, promise, v)?;
            return self.return_to_caller(promise.into(), stop);
        }
        if let Some(owner) = self.frame()?.continuation {
            self.complete_frame(owner)?;
            let result = self.iterator_result(host, v, true)?;
            return self.return_to_caller(result, stop);
        }
        let v = if self.frame()?.code.kind.derived() && v.object().is_none() {
            if !v.is_undefined() {
                Err(self.type_error("Derived constructor returned a primitive"))
            } else {
                self.super_this(host)
            }
        } else {
            Ok(v)
        };
        // Constructor result checks happen outside the body's handlers.
        let v = match v {
            Ok(v) => v,
            Err(e) => {
                self.heap.frames.pop();
                return Err(e);
            }
        };
        self.return_to_caller(v, stop)
    }

    fn return_to_caller(&mut self, v: Value, stop: usize) -> X<Flow> {
        let frame = self.heap.frames.pop().ok_or_else(fault)?;
        let v = if frame.construct && v.object().is_none() {
            self.abs(off(frame.base, REG_THIS)?)?
        } else {
            v
        };
        if self.heap.frames.len() <= stop {
            return Ok(Flow::Exit(v));
        }
        let (base, nregs) = {
            let f = self.frame()?;
            (f.base, f.code.nregs)
        };
        let end = base.checked_add(nregs).ok_or_else(fault)?;
        self.fit_registers(end)?;
        if frame.ret != NO_REG {
            self.set_abs(frame.ret, v)?;
        }
        Ok(Flow::Frame)
    }

    /// A closure of `child` over the frame's environment, with its
    /// `length`, `name` and, for a constructor, `prototype` (§10.2.3 to
    /// §10.2.10).
    fn make_closure(&mut self, base: u32, dst: u32, child: ObjRef) -> X<()> {
        let (kind, nparams, name) = match self.heap.class(child)? {
            Class::Code(c) => (c.kind, c.length, c.name),
            _ => return Err(fault()),
        };
        let env = self.frame()?.env;
        let proto = self.intr_obj(if kind.async_generator() {
            I::AsyncGeneratorFunctionProto
        } else if kind.is_async() {
            I::AsyncFunctionProto
        } else if kind.generator() {
            I::GeneratorFunctionProto
        } else {
            I::FunctionProto
        })?;
        let f = self.heap.alloc_class(
            Some(proto),
            Class::Closure {
                env,
                code: Some(child),
                home: None,
                fields: None,
                key: Value::UNDEFINED,
                private: false,
            },
        )?;
        self.set_reg(base, dst, f.into())?;
        let fixed = Attrs::new(Attrs::CONFIGURABLE);
        let key = PropertyKey::String(self.intr_atom(I::Length)?);
        self.heap
            .define_own(f, key, Value::number(f64::from(nparams)), fixed)?;
        let key = PropertyKey::String(self.intr_atom(I::Name)?);
        self.heap.define_own(f, key, name, fixed)?;
        if kind == CodeKind::Normal || kind.generator() {
            let object_proto = self.intr_obj(if kind.async_generator() {
                I::AsyncGeneratorProto
            } else if kind.generator() {
                I::GeneratorProto
            } else {
                I::ObjectProto
            })?;
            let p = self.heap.alloc_object(Some(object_proto))?;
            let key = PropertyKey::String(self.intr_atom(I::Prototype)?);
            self.heap
                .define_own(f, key, p.into(), Attrs::new(Attrs::WRITABLE))?;
            if kind.generator() {
                return Ok(());
            }
            let key = PropertyKey::String(self.intr_atom(I::Constructor)?);
            let attrs = Attrs::new(Attrs::WRITABLE | Attrs::CONFIGURABLE);
            self.heap.define_own(p, key, f.into(), attrs)?;
        }
        Ok(())
    }

    /// Adds `key` to the global record's [[VarNames]] (§9.1.1.4.17 step
    /// 6). Only eval can make a configurable function property. Ordinary
    /// function declarations already fail CheckLex as restricted.
    fn add_var_name(&mut self, key: PropertyKey) -> X<()> {
        let names = self.intr_obj(I::GlobalVarNames)?;
        if self.heap.get_own(names, key)?.is_none() {
            self.heap
                .define_own(names, key, Value::TRUE, Attrs::DEFAULT)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn global_op(
        &mut self,
        host: &mut dyn Host,
        code: &Code,
        base: u32,
        op: Op,
        at: usize,
    ) -> X<()> {
        let ops: &[u8] = &code.ops;
        let a = |i: usize| operand(ops, at, i).ok_or_else(fault);
        if op == Op::GetCallee {
            self.set_reg(base, a(2)?, Value::UNDEFINED)?;
        }
        let name_at = match op {
            Op::GetGlobal
            | Op::GetCallee
            | Op::GetResolved
            | Op::TypeofGlobal
            | Op::DeleteGlobal
            | Op::SetGlobal
            | Op::Resolve
            | Op::PutResolved
            | Op::InitLex
            | Op::SetAnnex => 1,
            _ => 0,
        };
        let name = code
            .consts
            .get(a(name_at)? as usize)
            .copied()
            .and_then(|v| v.string())
            .ok_or_else(fault)?;
        let key = PropertyKey::String(name);
        let global = self.intr_obj(I::Global)?;
        if self.frame()?.env.is_some()
            && self.dynamic_op(
                host,
                base,
                op,
                key,
                a(0)?,
                if matches!(op, Op::PutResolved | Op::GetCallee | Op::GetResolved) {
                    a(2)?
                } else if matches!(op, Op::DeclLex | Op::DeclFunc) {
                    a(1)?
                } else {
                    0
                },
            )?
        {
            return Ok(());
        }
        let op = if op == Op::GetCallee {
            Op::GetGlobal
        } else {
            op
        };
        let eval = self.frame()?.eval.is_some();
        let decl_attrs = Attrs::new(
            Attrs::WRITABLE | Attrs::ENUMERABLE | if eval { Attrs::CONFIGURABLE } else { 0 },
        );
        let lex = self.intr_obj(I::GlobalLex)?;
        let lexical = self.heap.get_own(lex, key)?;
        let tdz = |e: &mut Self| {
            e.throw(
                ErrorKind::Reference,
                &[
                    Piece::S("Cannot access '"),
                    Piece::V(name.into()),
                    Piece::S("' before initialization"),
                ],
            )
        };
        let undeclared = |e: &mut Self| {
            e.throw(
                ErrorKind::Reference,
                &[Piece::V(name.into()), Piece::S(" is not defined")],
            )
        };
        let redeclared = |e: &mut Self| {
            e.throw(
                ErrorKind::Syntax,
                &[
                    Piece::S("Identifier '"),
                    Piece::V(name.into()),
                    Piece::S("' has already been declared"),
                ],
            )
        };
        // CanDeclareGlobalVar and CanDeclareGlobalFunction (§9.1.1.4.15,
        // §9.1.1.4.16): a non-extensible global takes no new binding.
        let undeclarable = |e: &mut Self, what: &str| {
            e.throw(
                ErrorKind::Type,
                &[
                    Piece::S("Cannot declare global "),
                    Piece::S(what),
                    Piece::S(" '"),
                    Piece::V(name.into()),
                    Piece::S("'"),
                ],
            )
        };
        let gkey = Key::Prop(key);
        match op {
            Op::GetGlobal | Op::TypeofGlobal | Op::GetResolved => {
                if op == Op::GetResolved && self.reg(base, a(2)?)?.as_number() == Some(-1.0) {
                    return Err(undeclared(self));
                }
                let v = match lexical {
                    Some((v, _)) if v == Value::HOLE => return Err(tdz(self)),
                    Some((v, _)) => Some(v),
                    None => {
                        if self.has(host, global, gkey)? {
                            Some(self.get(host, global.into(), gkey)?)
                        } else {
                            None
                        }
                    }
                };
                let r = match (op, v) {
                    (Op::GetGlobal | Op::GetResolved, Some(v)) => v,
                    (Op::GetGlobal | Op::GetResolved, None) => return Err(undeclared(self)),
                    (_, Some(v)) => self.type_of(v)?,
                    (_, None) => self.intr(I::Undefined)?,
                };
                self.set_reg(base, a(0)?, r)?;
            }
            Op::Resolve => {
                let depth =
                    if self.strict()? && lexical.is_none() && !self.has(host, global, gkey)? {
                        -1.0
                    } else {
                        0.0
                    };
                self.set_reg(base, a(0)?, Value::number(depth))?;
            }
            Op::PutResolved | Op::SetGlobal => {
                if op == Op::PutResolved && self.reg(base, a(2)?)?.as_number() == Some(-1.0) {
                    return Err(undeclared(self));
                }
                let v = self.reg(base, a(0)?)?;
                match lexical {
                    Some((old, _)) if old == Value::HOLE => return Err(tdz(self)),
                    Some((_, attrs)) if !attrs.has(Attrs::WRITABLE) => {
                        return Err(self.throw(
                            ErrorKind::Type,
                            &[Piece::S("Assignment to constant variable.")],
                        ))
                    }
                    Some(_) => {
                        self.heap.set_own(lex, key, v)?;
                    }
                    None => {
                        if self.strict()? && !self.has(host, global, gkey)? {
                            return Err(undeclared(self));
                        }
                        self.set(host, global.into(), gkey, v, self.strict()?)?;
                    }
                }
            }
            Op::DeleteGlobal => {
                let done = if lexical.is_some() {
                    false
                } else {
                    // DeleteBinding (§9.1.1.4.7): an own property deleted
                    // leaves [[VarNames]] too.
                    let own = self.heap.get_own(global, key)?.is_some();
                    let done = self.delete(host, global.into(), gkey, false)?;
                    if own && done {
                        let names = self.intr_obj(I::GlobalVarNames)?;
                        self.heap.delete_own(names, key)?;
                    }
                    done
                };
                self.set_reg(base, a(0)?, Value::bool(done))?;
            }
            Op::CheckLex => {
                // §16.1.7 step 3: a var name, a lexical one or a
                // non-configurable global property is taken.
                let restricted = matches!(
                    self.heap.get_own(global, key)?,
                    Some((_, attrs)) if !attrs.has(Attrs::CONFIGURABLE)
                );
                let names = self.intr_obj(I::GlobalVarNames)?;
                let var = self.heap.get_own(names, key)?.is_some();
                if lexical.is_some() || restricted || var {
                    return Err(redeclared(self));
                }
            }
            Op::CheckVar => {
                if lexical.is_some() {
                    return Err(redeclared(self));
                }
            }
            Op::CheckDeclVar => {
                if self.heap.get_own(global, key)?.is_none() && !self.heap.is_extensible(global)? {
                    return Err(undeclarable(self, "variable"));
                }
            }
            Op::DeclVar => {
                if self.heap.get_own(global, key)?.is_none() {
                    let attrs = decl_attrs;
                    self.heap.define_own(global, key, Value::UNDEFINED, attrs)?;
                }
                self.add_var_name(key)?;
            }
            Op::CheckFunc => {
                if lexical.is_some() {
                    return Err(redeclared(self));
                }
                let existing = self.heap.get_own(global, key)?;
                if existing.is_none() && !self.heap.is_extensible(global)? {
                    return Err(undeclarable(self, "function"));
                }
                if let Some((_, attrs)) = existing {
                    let plain = attrs.has(Attrs::WRITABLE)
                        && attrs.has(Attrs::ENUMERABLE)
                        && !attrs.has(Attrs::ACCESSOR);
                    if !attrs.has(Attrs::CONFIGURABLE) && !plain {
                        return Err(self.throw(
                            ErrorKind::Type,
                            &[
                                Piece::S("Cannot redefine property: "),
                                Piece::V(name.into()),
                            ],
                        ));
                    }
                }
            }
            Op::DeclAnnex => {
                // B.3.2.2: CreateGlobalVarBinding wherever
                // CanDeclareGlobalVar holds, an own property kept as it is.
                let own = self.heap.get_own(global, key)?.is_some();
                if lexical.is_none() && (own || self.heap.is_extensible(global)?) {
                    if !own {
                        let attrs = decl_attrs;
                        self.heap.define_own(global, key, Value::UNDEFINED, attrs)?;
                    }
                    self.add_var_name(key)?;
                }
            }
            Op::SetAnnex => {
                // B.3.2.2's store runs where instantiation found the name
                // definable: an own binding, or a global still extensible
                // (one made non-extensible never takes a binding again).
                let definable =
                    self.heap.get_own(global, key)?.is_some() || self.heap.is_extensible(global)?;
                if lexical.is_none() && definable {
                    let v = self.reg(base, a(0)?)?;
                    self.set(host, global.into(), gkey, v, false)?;
                }
            }
            Op::DeclFunc => {
                // CheckFunc vouched for an existing property.
                let f = self.reg(base, a(1)?)?;
                match self.heap.get_own(global, key)? {
                    Some((_, attrs)) if !attrs.has(Attrs::CONFIGURABLE) => {
                        self.heap.set_own(global, key, f)?;
                    }
                    _ => {
                        let attrs = decl_attrs;
                        self.heap.define_own(global, key, f, attrs)?;
                    }
                }
                if eval {
                    self.add_var_name(key)?;
                }
            }
            Op::DeclLex => {
                let konst = a(1)? == 1;
                let mut bits = Attrs::ENUMERABLE;
                if !konst {
                    bits |= Attrs::WRITABLE;
                }
                self.heap
                    .define_own(lex, key, Value::HOLE, Attrs::new(bits))?;
            }
            Op::InitLex => {
                let v = self.reg(base, a(0)?)?;
                if !self.heap.set_own(lex, key, v)? {
                    return Err(fault());
                }
            }
            _ => return Err(fault()),
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod numconv_for_tests {
    pub(crate) fn number_text(x: f64) -> String {
        let mut buf = [0u8; super::numconv::NUMBER_TEXT];
        let n = super::numconv::number_to_text(x, &mut buf);
        String::from_utf8_lossy(buf.get(..n).unwrap_or(&[])).into_owned()
    }
}
