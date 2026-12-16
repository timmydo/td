//! td-js bytecode (td-js/DESIGN.md, "Compiler"): register instructions
//! as bytes, an opcode followed by its operands, each a little-endian
//! `u32`, and the tables a function's code carries beside them. The
//! compiler writes it, the validator checks it once, and the interpreter
//! reads it; nothing else interprets these bytes.

use crate::value::{ObjRef, Value};
use td_alloc::BudgetVec;

/// The most bytes of bytecode one function holds.
pub const MAX_BYTECODE: usize = 1 << 24;
/// The most registers one function's frame holds.
pub const MAX_REGISTERS: u32 = 1 << 16;
/// The most constants one function holds.
pub const MAX_CONSTANTS: usize = 1 << 20;
/// The most bindings one environment holds.
pub const MAX_ENV_SLOTS: u32 = 1 << 16;
/// The most environment scopes, handlers or inner functions one function
/// holds.
pub const MAX_TABLE: usize = 1 << 20;

/// No scope: the function's entry environment, the closure's own.
pub const ROOT: u32 = u32::MAX;
/// No register.
pub const NO_REG: u32 = u32::MAX;
/// A default derived constructor forwards the original arguments.
pub const FORWARD_ARGS: u32 = u32::MAX - 1;

/// Completion tags for finally dispatch, suspension and delegation.
pub(crate) const FIN_NORMAL: i32 = 0;
pub(crate) const FIN_THROW: i32 = 1;
pub(crate) const FIN_RETURN: i32 = 2;
pub(crate) const FIN_YIELD: i32 = 3;

/// The fixed registers of every frame.
pub const REG_CALLEE: u32 = 0;
pub const REG_THIS: u32 = 1;
pub const REG_NEW_TARGET: u32 = 2;
/// The first parameter's register.
pub const REG_PARAMS: u32 = 3;

/// For Call, Eval and New, gather the arguments from the dense array
/// in the new.target slot before entering the callee.
pub const SPREAD_ARGS: u32 = u32::MAX;

/// What an operand names, which the validator checks it against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operand {
    /// A register of the frame.
    Reg,
    /// Any constant.
    Const,
    /// A constant that is a string, a name.
    Name,
    /// An instruction boundary in this function.
    Jump,
    /// A signed immediate.
    Int,
    /// An unsigned immediate whose bound the instruction states.
    Count,
    /// An inner function, by its index in the children table.
    Child,
    /// An environment scope, by its index in the scopes table.
    Scope,
    /// How many environments out from the current one.
    Depth,
    /// A slot in the environment `Depth` names.
    Slot,
    LocalSlot,
}

use Operand::{Child, Const, Count, Depth, Int, Jump, LocalSlot, Name, Reg, Scope, Slot};

macro_rules! opcodes {
    ($($(#[$doc:meta])* $name:ident = [$($operand:expr),*],)*) => {
        /// An instruction's opcode, its first byte.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(u8)]
        pub enum Op { $($(#[$doc])* $name,)* }

        const ALL: &[Op] = &[$(Op::$name,)*];

        impl Op {
            /// The operands that follow the opcode, in order.
            pub fn operands(self) -> &'static [Operand] {
                match self { $(Op::$name => &[$($operand),*],)* }
            }
        }
    };
}

opcodes! {
    Nop = [],
    LoadUndef = [Reg],
    LoadNull = [Reg],
    LoadTrue = [Reg],
    LoadFalse = [Reg],
    /// The uninitialized marker of a lexical binding in its TDZ.
    LoadHole = [Reg],
    LoadInt = [Reg, Int],
    LoadConst = [Reg, Const],
    Move = [Reg, Reg],
    /// dst, depth, slot.
    GetEnv = [Reg, Depth, Slot],
    /// depth, slot, value.
    SetEnv = [Depth, Slot, Reg],
    PushEnv = [Scope],
    VariableEnv = [],
    WithObject = [Reg],
    BindName = [Name, LocalSlot, Count],
    /// Link one arguments index to its parameter in the current scope.
    MapArgument = [Count, LocalSlot],
    BindContext = [LocalSlot, Count],
    PopEnv = [],
    /// Replaces the current environment with a copy of it, a loop's
    /// per-iteration bindings (§14.7.4.4).
    CopyEnv = [],
    /// Throws ReferenceError when the register holds the TDZ marker.
    CheckHole = [Reg, Name],
    /// Throws TypeError: an assignment to a constant binding.
    ThrowConst = [Name],
    GetGlobal = [Reg, Name],
    GetCallee = [Reg, Name, Reg],
    GetResolved = [Reg, Name, Reg],
    SetGlobal = [Reg, Name],
    /// Keep the lexical depth of an assignment target across the RHS.
    Resolve = [Reg, Name],
    PutResolved = [Reg, Name, Reg],
    TypeofGlobal = [Reg, Name],
    DeleteGlobal = [Reg, Name],
    /// GlobalDeclarationInstantiation's checks (§16.1.7), then its
    /// bindings.
    CheckLex = [Name],
    CheckVar = [Name],
    DeclVar = [Name],
    DeclFunc = [Name, Reg],
    /// name, 1 when the binding is `const`.
    DeclLex = [Name, Count],
    InitLex = [Reg, Name],
    /// CanDeclareGlobalFunction's check, before any binding is made.
    CheckFunc = [Name],
    /// CanDeclareGlobalVar's check, after the functions'.
    CheckDeclVar = [Name],
    /// B.3.2.2: a block function's global `var`, unless a lexical binding
    /// has its name; and its store, skipped then.
    DeclAnnex = [Name],
    SetAnnex = [Reg, Name],
    Neg = [Reg, Reg],
    Pos = [Reg, Reg],
    BitNot = [Reg, Reg],
    Not = [Reg, Reg],
    Typeof = [Reg, Reg],
    BigLiteral = [Reg, Reg],
    ToNumeric = [Reg, Reg],
    Inc = [Reg, Reg],
    Dec = [Reg, Reg],
    ToStr = [Reg, Reg],
    /// ToPropertyKey, so a key is converted once where a compound
    /// assignment reads and writes it.
    ToKey = [Reg, Reg],
    Add = [Reg, Reg, Reg],
    Sub = [Reg, Reg, Reg],
    Mul = [Reg, Reg, Reg],
    Div = [Reg, Reg, Reg],
    Rem = [Reg, Reg, Reg],
    Exp = [Reg, Reg, Reg],
    Shl = [Reg, Reg, Reg],
    Shr = [Reg, Reg, Reg],
    UShr = [Reg, Reg, Reg],
    BitAnd = [Reg, Reg, Reg],
    BitOr = [Reg, Reg, Reg],
    BitXor = [Reg, Reg, Reg],
    Eq = [Reg, Reg, Reg],
    Ne = [Reg, Reg, Reg],
    StrictEq = [Reg, Reg, Reg],
    StrictNe = [Reg, Reg, Reg],
    Lt = [Reg, Reg, Reg],
    Gt = [Reg, Reg, Reg],
    Le = [Reg, Reg, Reg],
    Ge = [Reg, Reg, Reg],
    Instanceof = [Reg, Reg, Reg],
    In = [Reg, Reg, Reg],
    Jump = [Jump],
    JumpIfTrue = [Reg, Jump],
    JumpIfFalse = [Reg, Jump],
    JumpIfDefined = [Reg, Jump],
    JumpIfNullish = [Reg, Jump],
    JumpIfNotNullish = [Reg, Jump],
    /// Jumps when the register holds exactly this integer.
    JumpIfInt = [Reg, Int, Jump],
    NewRegExp = [Reg, Const],
    NewObject = [Reg],
    NewArray = [Reg],
    ArrayPush = [Reg, Reg],
    ArrayHole = [Reg],
    /// object, key, value: CreateDataPropertyOrThrow.
    DefineField = [Reg, Name, Reg],
    DefineElem = [Reg, Reg, Reg],
    /// object, key, function.
    DefineGetter = [Reg, Reg, Reg],
    DefineSetter = [Reg, Reg, Reg],
    CopyProps = [Reg, Reg],
    RestProps = [Reg, Reg, Reg],
    CheckCoercible = [Reg],
    /// A literal's `__proto__: value` (§13.2.5.5).
    SetProtoLiteral = [Reg, Reg],
    GetProp = [Reg, Reg, Name],
    SetProp = [Reg, Name, Reg],
    GetElem = [Reg, Reg, Reg],
    SetElem = [Reg, Reg, Reg],
    DeleteProp = [Reg, Reg, Name],
    DeleteElem = [Reg, Reg, Reg],
    /// dst, base, argc: the callee in `base`, `this` after it, a slot
    /// for `new.target`, then the arguments.
    Call = [Reg, Reg, Count],
    Eval = [Reg, Reg, Count],
    New = [Reg, Reg, Count],
    MakeClosure = [Reg, Child],
    /// Heritage and computed keys execute in strict code even
    /// when embedded in a sloppy script or function.
    StrictClass = [],
    EndStrictClass = [],
    // §15.7. The class constructor and the prototype it creates.
    Class = [Reg, Reg, Reg],
    PrivateName = [Reg, Name],
    ComputedName = [Reg, Reg],
    FieldName = [Reg],
    SetHome = [Reg, Reg],
    SetFields = [Reg, Reg],
    PublicElement = [Reg, Reg, Reg],
    PrivateElement = [Reg, Reg, Reg],
    Fields = [Reg],
    PrivateMethods = [Reg, Reg],
    NextField = [Reg, Reg, Reg],
    FieldValue = [Reg, Reg, Reg],
    GetPrivate = [Reg, Reg, Reg],
    SetPrivate = [Reg, Reg, Reg],
    HasPrivate = [Reg, Reg, Reg],
    CheckThis = [Reg],
    SuperThis = [Reg],
    SuperBase = [Reg],
    GetSuper = [Reg, Reg, Reg],
    SetSuper = [Reg, Reg, Reg],
    DeleteSuper = [],
    SuperCtor = [Reg],
    SuperCall = [Reg, Reg, Count],
    BindThis = [Reg],
    /// Suspend after FunctionDeclarationInstantiation.
    GeneratorStart = [],
    /// Value to yield and receive, kind of the incoming completion.
    Yield = [Reg, Reg],
    /// Like Yield, preserving the delegated result object.
    YieldResult = [Reg, Reg],
    /// Iterator, cached next, value and completion kind.
    Delegate = [Reg, Reg, Reg, Reg],
    /// Interpret the awaited method result of an async yield*.
    AsyncDelegateResult = [Reg, Reg],
    /// Operand and result, kind of the incoming completion.
    Await = [Reg, Reg],
    Import = [Reg,Reg],
    ImportSource = [Reg,Reg],
    ImportDefer = [Reg,Reg],
    Return = [Reg],
    Throw = [Reg],
    /// The exception a handler caught.
    Catch = [Reg],
    ForInStart = [Reg, Reg],
    /// dst key, iterator, where to go when done.
    ForInNext = [Reg, Reg, Jump],
    /// Iterator record (iterator, next), source.
    IterStart = [Reg, Reg, Reg],
    /// As for IterStart, preferring @@asyncIterator.
    AsyncIterStart = [Reg, Reg, Reg],
    /// Result to await, iterator, next.
    AsyncIterNext = [Reg, Reg, Reg],
    /// Awaited result replaced by the value, done flag.
    AsyncIterUnpack = [Reg, Reg],
    /// Result to await, iterator, where to go if return is absent.
    AsyncIterReturn = [Reg, Reg, Jump],
    CheckIterResult = [Reg],
    /// dst, iterator, next, done. A failed step marks the iterator done.
    IterStep = [Reg, Reg, Reg, Reg],
    /// Like IterStep, without reading the result's value.
    IterSkip = [Reg, Reg, Reg],
    /// iterator, done. A throw completion wins over a throwing return.
    IterClose = [Reg, Reg],
    IterCloseThrow = [Reg, Reg],
}

impl Op {
    pub fn from_byte(byte: u8) -> Option<Op> {
        ALL.get(usize::from(byte)).copied()
    }

    /// The instruction's length in bytes.
    pub fn len(self) -> usize {
        1 + 4 * self.operands().len()
    }

    /// Whether control never falls through to the next instruction.
    pub fn ends_block(self) -> bool {
        matches!(self, Op::Jump | Op::Return | Op::Throw | Op::ThrowConst)
    }
}

/// An environment the function pushes: its enclosing scope (another
/// entry, earlier in the table, or `ROOT`) and how many bindings it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EnvScope {
    pub parent: u32,
    pub size: u32,
}

/// An exception handler: instructions starting in `start..end` that
/// throw go to `target`, the environments popped back to `scope`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Handler {
    pub start: u32,
    pub end: u32,
    pub target: u32,
    pub scope: u32,
}

/// What a function's code is, which decides how it is called.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeKind {
    Script,
    Module,
    /// A function declaration or expression: callable and a constructor.
    Normal,
    Generator,
    GeneratorMethod,
    AsyncGenerator,
    AsyncGeneratorMethod,
    Async,
    AsyncArrow,
    AsyncMethod,
    Arrow,
    Method,
    Getter,
    Setter,
    Constructor,
    Derived,
    DefaultDerived,
    Field,
    StaticBlock,
}

impl CodeKind {
    pub fn constructor(self) -> bool {
        self == Self::Normal || self.class()
    }
    pub fn class(self) -> bool {
        self == Self::Constructor || self.derived()
    }
    pub fn derived(self) -> bool {
        matches!(self, Self::Derived | Self::DefaultDerived)
    }
    pub fn generator(self) -> bool {
        matches!(self, Self::Generator | Self::GeneratorMethod) || self.async_generator()
    }
    pub fn async_generator(self) -> bool {
        matches!(self, Self::AsyncGenerator | Self::AsyncGeneratorMethod)
    }
    pub fn arrow(self) -> bool {
        matches!(self, Self::Arrow | Self::AsyncArrow)
    }
    pub fn is_async(self) -> bool {
        self == Self::Module || self.async_function() || self.async_generator()
    }
    pub fn async_function(self) -> bool {
        matches!(self, Self::Async | Self::AsyncArrow | Self::AsyncMethod)
    }
    pub fn method(self) -> bool {
        !matches!(
            self,
            Self::Script
                | Self::Module
                | Self::Arrow
                | Self::AsyncArrow
                | Self::Normal
                | Self::Generator
                | Self::AsyncGenerator
                | Self::Async
        )
    }
}

/// One function's compiled code, installed in the heap as a hidden object
/// no script reaches. It never changes once installed.
pub struct Code {
    pub(crate) referrer: Option<usize>,
    pub source: Option<td_alloc::BudgetShared<BudgetVec<u8>>>,
    pub span: crate::Span,
    pub ops: BudgetVec<u8>,
    pub consts: BudgetVec<Value>,
    pub children: BudgetVec<ObjRef>,
    pub scopes: BudgetVec<EnvScope>,
    pub handlers: BudgetVec<Handler>,
    pub nregs: u32,
    pub nparams: u32,
    pub length: u32,
    pub rest: bool,
    pub simple: bool,
    pub kind: CodeKind,
    pub strict: bool,
    /// Where the call puts the `arguments` object, or `NO_REG`.
    pub arguments_reg: u32,
    /// The function's name, a string, or `undefined`.
    pub name: Value,
}

/// Reads operand `i` of the instruction at `pc`.
pub fn operand(ops: &[u8], pc: usize, i: usize) -> Option<u32> {
    let at = pc.checked_add(1)?.checked_add(i.checked_mul(4)?)?;
    let bytes = ops.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes(<[u8; 4]>::try_from(bytes).ok()?))
}
