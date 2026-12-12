//! The interpreter (td-js/DESIGN.md, "Interpreter", "Bounded work",
//! "Suspension", "The host"): an engine holding one heap and its realm,
//! which compiles a script, validates and installs its code, and runs it
//! in slices of fuel over frames on its own stack, never a Rust frame per
//! JavaScript call.
//!
//! Every instruction is charged fuel; calls and backward jumps are
//! charged more and are where a slice may end, the frame's place kept so
//! `resume` continues there. The deadline and the cancel flag are read
//! every `CHECK_EVERY` instructions and end the task at once. A built-in
//! that calls back into script (an accessor, a `valueOf`) runs a nested
//! loop over the same stack, at most `MAX_NATIVE_DEPTH` deep; a slice
//! only ends with no such loop below it.

mod natives;
mod numconv;
mod ops;
mod props;

use crate::ast::Ast;
use crate::bytecode::{
    operand, Code, CodeKind, Op, NO_REG, REG_NEW_TARGET, REG_PARAMS, REG_THIS, ROOT,
};
use crate::compile::{compile, CompileError, Const, NameSrc, Program};
use crate::heap::object::Class;
use crate::heap::{Attrs, Fault, Heap, HeapOptions, PropertyKey, Rooted, StrView, Termination};
use crate::parser::{parse_script, ParseOptions, Scratch};
use crate::syntax_error::ParseErrorKind;
use crate::validate::{validate_program, Invalid};
use crate::value::{EnvRef, ObjRef, StrRef, Value};
use props::Key;
use td_alloc::{Budget, BudgetShared, BudgetVec};

pub(crate) use natives::Native;

/// The deepest the frame stack goes; a call past it throws RangeError.
pub const MAX_FRAMES: usize = 10_000;
/// How deeply built-ins calling back into script may nest.
pub const MAX_NATIVE_DEPTH: u32 = 64;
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

/// What td-js asks of its host (td-js/DESIGN.md, "The host"). The job
/// queues, module loading, wall clock and random bits join with the
/// stages that need them.
pub trait Host {
    /// The test runner's `print` and the console: one line.
    fn print(&mut self, text: StrView<'_>);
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

/// A frame of the interpreter's stack.
pub(crate) struct Frame {
    pub(crate) code_obj: ObjRef,
    pub(crate) code: BudgetShared<Code>,
    pub(crate) env: Option<EnvRef>,
    /// Environments pushed in this frame and not popped.
    pub(crate) env_depth: u32,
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

/// The realm's values, kept in one hidden array the engine roots.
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
    ArrayProto,
    ErrorProto,
    TypeErrorProto,
    ReferenceErrorProto,
    RangeErrorProto,
    SyntaxErrorProto,
    Length,
    Prototype,
    Constructor,
    Name,
    Message,
    ToString,
    ValueOf,
    Undefined,
    Null,
    True,
    False,
    Object,
    Boolean,
    Number,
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
    Count,
}

const ATOMS: &[(I, &str)] = &[
    (I::Length, "length"),
    (I::Prototype, "prototype"),
    (I::Constructor, "constructor"),
    (I::Name, "name"),
    (I::Message, "message"),
    (I::ToString, "toString"),
    (I::ValueOf, "valueOf"),
    (I::Undefined, "undefined"),
    (I::Null, "null"),
    (I::True, "true"),
    (I::False, "false"),
    (I::Object, "object"),
    (I::Boolean, "boolean"),
    (I::Number, "number"),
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
];

/// The errors the engine throws itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ErrorKind {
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
    ast: Ast,
    scratch: Scratch,
    options: EngineOptions,
    fuel: i64,
    countdown: u32,
    pub(crate) native_depth: u32,
    running: bool,
    dead: Option<Termination>,
}

fn oom<E>(_: E) -> Termination {
    Termination::OutOfMemory
}

impl Engine {
    /// An engine whose heap is held to `budget`, the page's script child.
    pub fn new(budget: &Budget, options: EngineOptions) -> Result<Engine, Termination> {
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
        let ast = Ast::new(budget).map_err(oom)?;
        let scratch = Scratch::new(budget).map_err(oom)?;
        let mut engine = Engine {
            heap,
            intrinsics,
            result,
            ast,
            scratch,
            options,
            fuel: 0,
            countdown: CHECK_EVERY,
            native_depth: 0,
            running: false,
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

    fn make_realm(&mut self) -> X<()> {
        for &(i, name) in ATOMS {
            let a = self.heap.intern_str(name)?;
            self.set_intr(i, a.into())?;
        }
        let object_proto = self.heap.alloc_object(None)?;
        self.set_intr(I::ObjectProto, object_proto.into())?;
        let function_proto = self
            .heap
            .alloc_class(Some(object_proto), Class::Native(Native::Noop as u32))?;
        self.set_intr(I::FunctionProto, function_proto.into())?;
        let elements = self.heap.retry(|h| Ok(BudgetVec::new(&h.budget)?))?;
        let array_proto = self.heap.alloc_class(
            Some(object_proto),
            Class::Array {
                elements,
                length: 0,
            },
        )?;
        self.set_intr(I::ArrayProto, array_proto.into())?;
        let hidden = Attrs::new(Attrs::WRITABLE | Attrs::CONFIGURABLE);
        let error_proto = self.heap.alloc_object(Some(object_proto))?;
        self.set_intr(I::ErrorProto, error_proto.into())?;
        for (slot, name) in [
            (I::ErrorProto, I::Error),
            (I::TypeErrorProto, I::TypeError),
            (I::ReferenceErrorProto, I::ReferenceError),
            (I::RangeErrorProto, I::RangeError),
            (I::SyntaxErrorProto, I::SyntaxError),
        ] {
            let proto = if slot == I::ErrorProto {
                error_proto
            } else {
                let p = self.heap.alloc_object(Some(error_proto))?;
                self.set_intr(slot, p.into())?;
                p
            };
            let name_key = PropertyKey::String(self.intr_atom(I::Name)?);
            let name_value = self.intr(name)?;
            self.heap.define_own(proto, name_key, name_value, hidden)?;
            let message_key = PropertyKey::String(self.intr_atom(I::Message)?);
            let empty = self.intr(I::Empty)?;
            self.heap.define_own(proto, message_key, empty, hidden)?;
        }
        let global = self.heap.alloc_object(Some(object_proto))?;
        self.set_intr(I::Global, global.into())?;
        let global_lex = self.heap.alloc_object(None)?;
        self.set_intr(I::GlobalLex, global_lex.into())?;
        let var_names = self.heap.alloc_object(None)?;
        self.set_intr(I::GlobalVarNames, var_names.into())?;
        let fixed = Attrs::new(0);
        for (name, value) in [
            (I::Undefined, Value::UNDEFINED),
            (I::NaN, Value::NAN),
            (I::Infinity, Value::number(f64::INFINITY)),
        ] {
            let key = PropertyKey::String(self.intr_atom(name)?);
            self.heap.define_own(global, key, value, fixed)?;
        }
        let key = PropertyKey::String(self.intr_atom(I::GlobalThis)?);
        self.heap.define_own(global, key, global.into(), hidden)?;
        let methods = [
            (object_proto, I::ToString, Native::ObjectToString),
            (object_proto, I::ValueOf, Native::ObjectValueOf),
            (array_proto, I::ToString, Native::ArrayToString),
            (error_proto, I::ToString, Native::ErrorToString),
        ];
        for (target, name, native) in methods {
            self.define_native(target, name, native)?;
        }
        if self.options.print {
            self.define_native(global, I::Print, Native::Print)?;
        }
        Ok(())
    }

    fn define_native(&mut self, target: ObjRef, name: I, native: Native) -> X<()> {
        let proto = self.intr_obj(I::FunctionProto)?;
        let f = self
            .heap
            .alloc_class(Some(proto), Class::Native(native as u32))?;
        let key = PropertyKey::String(self.intr_atom(name)?);
        let attrs = Attrs::new(Attrs::WRITABLE | Attrs::CONFIGURABLE);
        self.heap.define_own(target, key, f.into(), attrs)?;
        Ok(())
    }

    /// The heap, for a host's handles and reads.
    pub fn heap(&self) -> &Heap {
        &self.heap
    }

    /// The last completion value or exception.
    pub fn result(&self) -> Result<Value, Termination> {
        self.heap.rooted(&self.result)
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
        if let Some(t) = self.dead {
            return Err(t);
        }
        if self.running {
            return Err(Termination::Fault(Fault::Corrupt));
        }
        // Parsing, compiling and validating change nothing in the heap: a
        // refusal collects and runs them again once.
        let prepared = match self.prepare(source) {
            Err(Termination::OutOfMemory) => match self.heap.collect_now() {
                Ok(()) => self.prepare(source),
                Err(t) => Err(t),
            },
            done => done,
        };
        match prepared {
            Ok(Prepared::Program(program)) => self.start(host, program, fuel),
            Ok(Prepared::EarlyError(message)) => self.early_error(message),
            Err(t) => self.finish(Err(Abrupt::Term(t))),
        }
    }

    fn prepare(&mut self, source: &[u8]) -> Result<Prepared, Termination> {
        let options = ParseOptions {
            strict: false,
            hash_key: self.options.hash_key,
        };
        let root = match parse_script(source, &options, &mut self.ast, &mut self.scratch) {
            Ok(root) => root,
            Err(e) => {
                return match e.kind {
                    ParseErrorKind::OutOfMemory => Err(Termination::OutOfMemory),
                    ParseErrorKind::Internal => Err(Termination::Fault(Fault::Corrupt)),
                    kind => Ok(Prepared::EarlyError(kind.message())),
                }
            }
        };
        let budget = self.heap.budget.try_clone().map_err(oom)?;
        let program = match compile(&self.ast, root, &budget) {
            Ok(p) => p,
            Err(CompileError::OutOfMemory) => return Err(Termination::OutOfMemory),
            Err(CompileError::Internal) => return Err(Termination::Fault(Fault::Corrupt)),
            Err(e) => return Ok(Prepared::EarlyError(e.message())),
        };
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
        fuel: u64,
    ) -> Result<Outcome, Termination> {
        let started = self.install(program);
        if let Err(e) = started {
            return self.finish(Err(e));
        }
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
        let root = parse_script(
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
        self.start(host, program, fuel)
    }

    /// Continues a suspended task with `fuel`.
    pub fn resume(&mut self, host: &mut dyn Host, fuel: u64) -> Result<Outcome, Termination> {
        if let Some(t) = self.dead {
            return Err(t);
        }
        if !self.running {
            return Err(Termination::Fault(Fault::Corrupt));
        }
        self.slice(host, fuel)
    }

    fn slice(&mut self, host: &mut dyn Host, fuel: u64) -> Result<Outcome, Termination> {
        self.fuel = i64::try_from(fuel).unwrap_or(i64::MAX);
        self.native_depth = 0;
        let r = self.execute(host, 0);
        self.finish(r)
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
                self.heap.frames.clear();
                self.heap.truncate_registers(0);
                self.heap.thrown = Value::UNDEFINED;
                self.running = false;
                if matches!(t, Termination::OutOfMemory | Termination::Fault(_)) {
                    self.dead = Some(t);
                }
                return Err(t);
            }
        };
        self.heap.frames.clear();
        self.heap.truncate_registers(0);
        self.running = false;
        Ok(outcome)
    }

    /// A script that never ran: its early error as a thrown SyntaxError.
    fn early_error(&mut self, message: &str) -> Result<Outcome, Termination> {
        let e = self.throw(ErrorKind::Syntax, &[Piece::S(message)]);
        self.finish(Err(e))
    }

    /// Installs the units and pushes the script's frame, which roots its
    /// code before the scope rooting the new codes closes.
    fn install(&mut self, program: Program) -> X<()> {
        let scope = self.heap.open_scope()?;
        let r = self
            .install_in(&program, &scope)
            .and_then(|code| self.push_script(code));
        let closed = self.heap.close_scope(&scope);
        r?;
        Ok(closed?)
    }

    /// Makes each unit's code a heap object, inner functions first.
    fn install_in(&mut self, program: &Program, scope: &crate::heap::Scope) -> X<ObjRef> {
        let n = program.units.len();
        let mut refs: BudgetVec<Option<ObjRef>> = self
            .heap
            .retry(|h| Ok(BudgetVec::filled(&h.budget, n, None)?))?;
        for i in (0..n).rev() {
            let unit = program.units.get(i).ok_or_else(fault)?;
            let mut values: BudgetVec<Value> = self.heap.retry(|h| {
                Ok(td_alloc::BudgetVec::with_capacity(
                    &h.budget,
                    unit.consts.len(),
                )?)
            })?;
            for &c in unit.consts.iter() {
                let v: Value = match c {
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
            let shared = match self.make_code(program, i, &refs, &values, name) {
                Err(Abrupt::Term(Termination::OutOfMemory)) => {
                    self.heap.collect_now()?;
                    self.make_code(program, i, &refs, &values, name)?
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
    ) -> X<BudgetShared<Code>> {
        let unit = program.units.get(i).ok_or_else(fault)?;
        let budget = &self.heap.budget;
        let mut consts = td_alloc::BudgetVec::with_capacity(budget, values.len()).map_err(oom)?;
        consts.try_extend_from_slice(values).map_err(oom)?;
        let mut children =
            td_alloc::BudgetVec::with_capacity(budget, unit.children.len()).map_err(oom)?;
        for &c in unit.children.iter() {
            let r = refs.get(c as usize).copied().flatten().ok_or_else(fault)?;
            children.push_within_capacity(r).map_err(|_| fault())?;
        }
        let mut ops = td_alloc::BudgetVec::with_capacity(budget, unit.ops.len()).map_err(oom)?;
        ops.try_extend_from_slice(&unit.ops).map_err(oom)?;
        let mut scopes =
            td_alloc::BudgetVec::with_capacity(budget, unit.scopes.len()).map_err(oom)?;
        scopes.try_extend_from_slice(&unit.scopes).map_err(oom)?;
        let mut handlers =
            td_alloc::BudgetVec::with_capacity(budget, unit.handlers.len()).map_err(oom)?;
        handlers
            .try_extend_from_slice(&unit.handlers)
            .map_err(oom)?;
        let code = Code {
            ops,
            consts,
            children,
            scopes,
            handlers,
            nregs: unit.nregs,
            nparams: unit.nparams,
            kind: unit.kind,
            strict: unit.strict,
            arguments_reg: unit.arguments_reg,
            name,
        };
        Ok(BudgetShared::new(budget, code).map_err(oom)?)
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
            NameSrc::None => self.intr_atom(I::Empty)?,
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
                Ok(self.heap.concatenate(p, base)?)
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
        self.set_abs(base + REG_THIS, global)?;
        self.push_frame(Frame {
            code_obj,
            code,
            env: None,
            env_depth: 0,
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
                h.retry(|h| Ok(BudgetVec::try_reserve(&mut h.registers, more)?))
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
                h.retry(|h| Ok(BudgetVec::try_reserve(&mut h.frames, 1)?))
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

    fn frame_mut(&mut self) -> X<&mut Frame> {
        self.heap.frames.last_mut().ok_or_else(fault)
    }

    // The loop.

    /// Runs until the frame at index `stop` returns, giving its value.
    pub(crate) fn execute(&mut self, host: &mut dyn Host, stop: usize) -> X<Value> {
        loop {
            match self.run(host, stop) {
                Err(Abrupt::Throw) => self.unwind(stop)?,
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

    /// At a call or a backward jump: a stress collection, and the end of
    /// the slice when fuel is out and no built-in is below.
    fn checkpoint(&mut self) -> X<()> {
        if self.options.stress {
            self.heap.collect_now()?;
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
    /// `stop`; none there, the exception goes on to the caller.
    fn unwind(&mut self, stop: usize) -> X<()> {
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
                self.frame_mut()?.pc = target;
                // A handler at or before the throwing instruction is a back
                // edge as a backward jump is: a loop made only of a throw
                // and its handler still meets the fuel check. The task
                // resumes at the handler, the exception still in flight.
                if target < pc {
                    self.fuel = self.fuel.saturating_sub(FUEL_BACK_EDGE);
                    self.checkpoint()?;
                }
                return Ok(());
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

    fn callable(&self, v: Value) -> X<bool> {
        let Some(o) = v.object() else {
            return Ok(false);
        };
        Ok(matches!(
            self.heap.class(o)?,
            Class::Closure { code: Some(_), .. } | Class::Native(_)
        ))
    }

    /// Enters a function whose callee, `this`, new.target slot and
    /// arguments are in registers from `base`.
    fn enter(
        &mut self,
        host: &mut dyn Host,
        base: u32,
        argc: u32,
        ret: u32,
        construct: bool,
    ) -> X<Flow> {
        let callee = self.abs(base)?;
        let target = match callee.object() {
            Some(o) => match self.heap.class(o)? {
                Class::Closure {
                    code: Some(code),
                    env,
                } => Some((*code, *env)),
                Class::Native(id) => {
                    let id = *id;
                    if construct {
                        return Err(self.throw(
                            ErrorKind::Type,
                            &[Piece::V(callee), Piece::S(" is not a constructor")],
                        ));
                    }
                    let this = self.abs(base + 1)?;
                    let v = self.call_native(host, id, this, base + REG_PARAMS, argc)?;
                    if ret != NO_REG {
                        self.set_abs(ret, v)?;
                    }
                    return Ok(Flow::Next);
                }
                _ => None,
            },
            None => None,
        };
        let Some((code_obj, env)) = target else {
            return Err(self.throw(
                ErrorKind::Type,
                &[Piece::V(callee), Piece::S(" is not a function")],
            ));
        };
        let code = match self.heap.class(code_obj)? {
            Class::Code(c) => c.try_clone().map_err(oom)?,
            _ => return Err(fault()),
        };
        if construct && code.kind != CodeKind::Normal {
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
            let proto_key = self.intr_key(I::Prototype)?;
            let proto = self.get(host, callee, proto_key)?;
            let proto = match proto.object() {
                Some(p) => p,
                None => self.intr_obj(I::ObjectProto)?,
            };
            let this = self.heap.alloc_object(Some(proto))?;
            self.set_abs(this_at, this.into())?;
            self.set_abs(new_target_at, callee)?;
        } else {
            self.set_abs(new_target_at, Value::UNDEFINED)?;
            if !code.strict && code.kind != CodeKind::Arrow {
                let this = self.abs(this_at)?;
                if this.is_undefined() || this.is_null() {
                    let global = self.intr(I::Global)?;
                    self.set_abs(this_at, global)?;
                }
            }
        }
        self.grow_registers(base, code.nregs)?;
        let arguments = if code.arguments_reg != NO_REG {
            Some(self.make_arguments(off(base, REG_PARAMS)?, argc)?)
        } else {
            None
        };
        let given = argc.min(code.nparams);
        for r in REG_PARAMS.saturating_add(given)..code.nregs {
            self.set_abs(off(base, r)?, Value::UNDEFINED)?;
        }
        if let Some(a) = arguments {
            self.set_abs(off(base, code.arguments_reg)?, a.into())?;
        }
        self.push_frame(Frame {
            code_obj,
            code,
            env,
            env_depth: 0,
            base,
            pc: 0,
            ret,
            construct,
        })?;
        Ok(Flow::Frame)
    }

    /// An unmapped arguments object (§10.4.4.6) of the `argc` values in
    /// registers from `at`.
    fn make_arguments(&mut self, at: u32, argc: u32) -> X<ObjRef> {
        let proto = self.intr_obj(I::ObjectProto)?;
        let obj = self.heap.alloc_object(Some(proto))?;
        let mark = self.tpush(obj.into())?;
        let r = (|| -> X<()> {
            for i in 0..argc {
                let key = self.index_atom(i, true)?.ok_or_else(fault)?;
                let v = self.abs(off(at, i)?)?;
                self.heap
                    .define_own(obj, PropertyKey::String(key), v, Attrs::DEFAULT)?;
            }
            let key = PropertyKey::String(self.intr_atom(I::Length)?);
            let attrs = Attrs::new(Attrs::WRITABLE | Attrs::CONFIGURABLE);
            self.heap
                .define_own(obj, key, Value::number(f64::from(argc)), attrs)?;
            Ok(())
        })();
        self.trunc(mark);
        r?;
        Ok(obj)
    }

    /// Calls `callee` from Rust, re-entering the interpreter: a built-in's
    /// callback (td-js/DESIGN.md, "Frames"). The values must be at most
    /// four: they are pinned until they reach registers.
    pub(crate) fn call(
        &mut self,
        host: &mut dyn Host,
        callee: Value,
        this: Value,
        args: &[Value],
    ) -> X<Value> {
        if self.native_depth >= MAX_NATIVE_DEPTH {
            return Err(self.throw(ErrorKind::Range, &[Piece::S("too much recursion")]));
        }
        let argc = u32::try_from(args.len()).map_err(|_| fault())?;
        if args.len() > 2 {
            return Err(fault());
        }
        let base = self.heap.registers_len();
        let mut values = [Value::UNDEFINED; 5];
        values[0] = callee;
        values[1] = this;
        for (slot, &a) in values.iter_mut().skip(3).zip(args) {
            *slot = a;
        }
        let n = 3 + args.len();
        let edges = [
            crate::heap::Edge::Value(callee),
            crate::heap::Edge::Value(this),
            crate::heap::Edge::Value(args.first().copied().unwrap_or(Value::UNDEFINED)),
            crate::heap::Edge::Value(args.get(1).copied().unwrap_or(Value::UNDEFINED)),
        ];
        self.heap.pinned(&edges, |h| {
            h.safepoint()?;
            h.retry(|h| Ok(BudgetVec::try_reserve(&mut h.registers, n)?))
        })?;
        for &v in values.iter().take(n) {
            self.heap
                .registers
                .push_within_capacity(v)
                .map_err(|_| fault())?;
        }
        self.native_depth += 1;
        let native = match callee.object() {
            Some(o) => match self.heap.class(o)? {
                Class::Native(id) => Some(*id),
                _ => None,
            },
            None => None,
        };
        let r = (|| -> X<Value> {
            if let Some(id) = native {
                return self.call_native(host, id, this, base + REG_PARAMS, argc);
            }
            match self.enter(host, base, argc, NO_REG, false)? {
                Flow::Frame => {
                    let stop = self.heap.frames.len().checked_sub(1).ok_or_else(fault)?;
                    self.execute(host, stop)
                }
                _ => Err(fault()),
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
        })?;
        let e = self.heap.alloc_object(Some(proto))?;
        // The error is rooted as the exception while its message is made.
        self.heap.thrown = e.into();
        let text = units.get(..len).ok_or_else(fault)?;
        let message = self.heap.alloc_string(StrView::Utf16(text))?;
        let key = PropertyKey::String(self.intr_atom(I::Message)?);
        let attrs = Attrs::new(Attrs::WRITABLE | Attrs::CONFIGURABLE);
        self.heap.define_own(e, key, message.into(), attrs)?;
        Ok(e)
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
            Op::Call | Op::New => FUEL_CALL,
            Op::NewObject
            | Op::NewArray
            | Op::MakeClosure
            | Op::PushEnv
            | Op::CopyEnv
            | Op::ForInStart => FUEL_ALLOC,
            Op::GetProp
            | Op::SetProp
            | Op::GetElem
            | Op::SetElem
            | Op::GetGlobal
            | Op::SetGlobal
            | Op::SetAnnex
            | Op::DeleteProp
            | Op::DeleteElem
            | Op::In
            | Op::Instanceof
            | Op::ForInNext => FUEL_PROPERTY,
            _ => FUEL_PLAIN,
        };
        // Any instruction that may jump backward, taken or not, is a back
        // edge: no loop, however its bytecode was made, escapes the check.
        let mut backward = false;
        for (i, &kind) in op.operands().iter().enumerate() {
            if kind == crate::bytecode::Operand::Jump && a(i)? <= pc {
                backward = true;
            }
        }
        // Fuel is checked before a resumable instruction is charged, so a
        // slice always runs at least one.
        if backward || matches!(op, Op::Call | Op::New) {
            self.checkpoint()?;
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
            | Op::SetGlobal
            | Op::TypeofGlobal
            | Op::DeleteGlobal
            | Op::CheckLex
            | Op::CheckVar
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
            Op::DefineField => {
                let o = self.reg(base, a(0)?)?;
                let key = code.consts.get(a(1)? as usize).copied().ok_or_else(fault)?;
                let v = self.reg(base, a(2)?)?;
                let key = self.key_of(host, key, true)?;
                self.define_data(o, key, v)?;
            }
            Op::DefineElem => {
                let o = self.reg(base, a(0)?)?;
                let key = self.reg(base, a(1)?)?;
                let key = self.key_of(host, key, true)?;
                let v = self.reg(base, a(2)?)?;
                self.define_data(o, key, v)?;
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
                let key = self.key_of(host, key, false)?;
                let v = self.get(host, o, key)?;
                self.set_reg(base, a(0)?, v)?;
            }
            Op::SetProp => {
                let o = self.reg(base, a(0)?)?;
                let key = code.consts.get(a(1)? as usize).copied().ok_or_else(fault)?;
                let key = self.key_of(host, key, true)?;
                let v = self.reg(base, a(2)?)?;
                self.set(host, o, key, v, code.strict)?;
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
                self.set(host, o, key, v, code.strict)?;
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
                let done = self.delete(o, key, code.strict)?;
                self.set_reg(base, a(0)?, Value::bool(done))?;
            }
            Op::Call | Op::New => {
                let ret = base.checked_add(a(0)?).ok_or_else(fault)?;
                let call = base.checked_add(a(1)?).ok_or_else(fault)?;
                return self.enter(host, call, a(2)?, ret, op == Op::New);
            }
            Op::MakeClosure => {
                let child = code
                    .children
                    .get(a(1)? as usize)
                    .copied()
                    .ok_or_else(fault)?;
                self.make_closure(base, a(0)?, child)?;
            }
            Op::Return => {
                let v = self.reg(base, a(0)?)?;
                return self.leave(v, stop);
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
            Op::ForInStart => {
                let o = self.reg(base, a(1)?)?;
                let it = self.for_in_start(o)?;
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

    fn leave(&mut self, v: Value, stop: usize) -> X<Flow> {
        let frame = self.heap.frames.pop().ok_or_else(fault)?;
        let v = if frame.construct && v.object().is_none() {
            self.abs(frame.base + REG_THIS)?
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
            Class::Code(c) => (c.kind, c.nparams, c.name),
            _ => return Err(fault()),
        };
        let env = self.frame()?.env;
        let proto = self.intr_obj(I::FunctionProto)?;
        let f = self.heap.alloc_class(
            Some(proto),
            Class::Closure {
                env,
                code: Some(child),
            },
        )?;
        self.set_reg(base, dst, f.into())?;
        let fixed = Attrs::new(Attrs::CONFIGURABLE);
        let key = PropertyKey::String(self.intr_atom(I::Length)?);
        self.heap
            .define_own(f, key, Value::number(f64::from(nparams)), fixed)?;
        let key = PropertyKey::String(self.intr_atom(I::Name)?);
        self.heap.define_own(f, key, name, fixed)?;
        if kind == CodeKind::Normal {
            let object_proto = self.intr_obj(I::ObjectProto)?;
            let p = self.heap.alloc_object(Some(object_proto))?;
            let key = PropertyKey::String(self.intr_atom(I::Prototype)?);
            self.heap
                .define_own(f, key, p.into(), Attrs::new(Attrs::WRITABLE))?;
            let key = PropertyKey::String(self.intr_atom(I::Constructor)?);
            let attrs = Attrs::new(Attrs::WRITABLE | Attrs::CONFIGURABLE);
            self.heap.define_own(p, key, f.into(), attrs)?;
        }
        Ok(())
    }

    /// Adds `key` to the global record's [[VarNames]] (§9.1.1.4.17 step
    /// 6). A function binding (§9.1.1.4.18) needs no entry: it leaves
    /// its property non-configurable, which CheckLex refuses already
    /// and nothing deletes.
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
        let name_at = match op {
            Op::GetGlobal
            | Op::TypeofGlobal
            | Op::DeleteGlobal
            | Op::SetGlobal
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
        let gkey = Key::Prop(key);
        match op {
            Op::GetGlobal | Op::TypeofGlobal => {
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
                    (Op::GetGlobal, Some(v)) => v,
                    (Op::GetGlobal, None) => return Err(undeclared(self)),
                    (_, Some(v)) => self.type_of(v)?,
                    (_, None) => self.intr(I::Undefined)?,
                };
                self.set_reg(base, a(0)?, r)?;
            }
            Op::SetGlobal => {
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
                        if code.strict && !self.has(host, global, gkey)? {
                            return Err(undeclared(self));
                        }
                        self.set(host, global.into(), gkey, v, code.strict)?;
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
                    let done = self.delete(global.into(), gkey, false)?;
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
            Op::DeclVar => {
                if self.heap.get_own(global, key)?.is_none() {
                    let attrs = Attrs::new(Attrs::WRITABLE | Attrs::ENUMERABLE);
                    self.heap.define_own(global, key, Value::UNDEFINED, attrs)?;
                }
                self.add_var_name(key)?;
            }
            Op::CheckFunc => {
                if lexical.is_some() {
                    return Err(redeclared(self));
                }
                if let Some((_, attrs)) = self.heap.get_own(global, key)? {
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
                if lexical.is_none() {
                    if self.heap.get_own(global, key)?.is_none() {
                        let attrs = Attrs::new(Attrs::WRITABLE | Attrs::ENUMERABLE);
                        self.heap.define_own(global, key, Value::UNDEFINED, attrs)?;
                    }
                    self.add_var_name(key)?;
                }
            }
            Op::SetAnnex => {
                if lexical.is_none() {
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
                        let attrs = Attrs::new(Attrs::WRITABLE | Attrs::ENUMERABLE);
                        self.heap.define_own(global, key, f, attrs)?;
                    }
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
