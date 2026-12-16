//! Emission (ECMA-262 §13 to §16.1 for the core subset): each function's
//! statements and expressions as register bytecode, over an explicit
//! stack of work items, never recursing. Bindings an inner function
//! captures live in environments, the rest in registers; temporaries are
//! allocated as a stack and freed when an item ends.
//!
//! A script's completion value (§14 "Runtime Semantics: Evaluation",
//! UpdateEmpty) is kept in one register: statements whose completion is
//! never empty (`if`, loops, `switch`, `try`) set it to `undefined` as
//! they begin, and expression statements write it; a `finally` block
//! writes a register of its own, copied out only when it ends abruptly by
//! `break` or `continue`.

use super::analyze::{analyze, kind, Analysis, BindKind};
use super::{CompileError, NONE};
use crate::ast::{Ast, DeclKind, FunctionKind, Kind, NodeId, Text};
use crate::bytecode::{
    CodeKind, EnvScope, Handler, Op, Operand, MAX_BYTECODE, MAX_CONSTANTS, MAX_ENV_SLOTS,
    MAX_REGISTERS, MAX_TABLE, NO_REG, REG_CALLEE, REG_NEW_TARGET, REG_PARAMS, REG_THIS, ROOT,
};
use td_alloc::{Budget, BudgetVec};

type R<T> = Result<T, CompileError>;

/// A constant before installation: the interpreter makes each a value.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Const {
    Number(f64),
    /// A name, interned.
    Atom(u32),
    /// A string literal's cooked value, interned.
    Text(Text),
    /// A numeric property key: its canonical string, interned.
    NumKey(f64),
    Template(crate::ast::List),
    RegExp(u32),
}

/// Where a function's name comes from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum NameSrc {
    None,
    /// Use the enclosing initializer's field key at run time.
    Field,
    /// Register holding an object literal's computed key.
    Computed(u32),
    Atom(u32),
    Text(Text),
    Number(f64),
}

/// One function's bytecode and tables, before installation.
pub(crate) struct Unit {
    pub span: crate::Span,
    pub ops: BudgetVec<u8>,
    pub consts: BudgetVec<Const>,
    /// Inner functions, as indices of units.
    pub children: BudgetVec<u32>,
    pub scopes: BudgetVec<EnvScope>,
    pub outer: BudgetVec<u32>,
    pub handlers: BudgetVec<Handler>,
    pub nregs: u32,
    pub nparams: u32,
    pub length: u32,
    pub rest: bool,
    pub simple: bool,
    pub kind: CodeKind,
    pub strict: bool,
    pub arguments_reg: u32,
    /// `get ` (1) or `set ` (2) before the name, or nothing (0).
    pub name_prefix: u8,
    pub name: NameSrc,
}

/// A script's units, the script first.
pub(crate) struct Program {
    pub regexes: BudgetVec<td_alloc::BudgetShared<crate::ast::RegExp>>,
    pub module_body: u32,
    pub top_level_await: bool,
    pub source: Option<td_alloc::BudgetShared<BudgetVec<u8>>>,
    pub units: BudgetVec<Unit>,
}

#[derive(Clone, Copy, Debug)]
enum Loc {
    None,
    Reg(u32),
    Env { genv: u32, slot: u32 },
    Global,
}

#[derive(Clone, Copy, Debug)]
enum CtlKind {
    Loop {
        brk: u32,
        cont: u32,
    },
    Breakable {
        brk: u32,
    },
    Label {
        brk: u32,
    },
    Scope,
    Finally {
        kind: u32,
        val: u32,
        entry: u32,
        fin: u32,
    },
    FinallyBody {
        inner: u32,
        outer: u32,
    },
}

#[derive(Clone, Copy, Debug)]
struct Ctl {
    kind: CtlKind,
    labels: (u32, u32),
}

/// The completion kinds a `finally` block dispatches on; a jump out is
/// `FIN_JUMPS` and up.
const FIN_NORMAL: u32 = crate::bytecode::FIN_NORMAL as u32;
const FIN_THROW: u32 = crate::bytecode::FIN_THROW as u32;
const FIN_RETURN: u32 = crate::bytecode::FIN_RETURN as u32;
const FIN_JUMPS: u32 = crate::bytecode::FIN_YIELD as u32 + 1;

#[derive(Clone, Copy, Debug)]
struct FinJump {
    fin: u32,
    code: u32,
    target: u32,
    cont: bool,
}

#[derive(Clone, Copy, Debug)]
enum W {
    Stmt(NodeId),
    Expr(NodeId, u32),
    Callee(NodeId, u32),
    /// An expression whose value is dropped.
    Discard(NodeId),
    Op(Op, [u32; 4]),
    Bind(u32),
    FreeTo(u32),
    Enter(u32),
    With(u32),
    EndWith,
    Exit(u32),
    PushCtl(Ctl),
    PopCtl,
    PushChain(u32),
    PopChain,
    /// Jump to the label when the condition is (or is not) true.
    Cond(NodeId, u32, bool),
    Store {
        b: u32,
        atom: u32,
        src: u32,
        init: bool,
    },
    Handler {
        start: u32,
        end: u32,
        target: u32,
        scope: u32,
    },
    SetCompletion(u32),
    FinallyDispatch {
        kind: u32,
        val: u32,
        fin: u32,
    },
    CaseTest {
        test: NodeId,
        disc: u32,
        label: u32,
    },
    TemplatePart {
        expr: NodeId,
        quasi: NodeId,
        dst: u32,
    },
    ArrayElem {
        expr: NodeId,
        dst: u32,
    },
    EndStrictClass,
    ClassBody {
        node: NodeId,
        dst: u32,
        parent: u32,
    },
    Element {
        node: NodeId,
        ctor: u32,
        proto: u32,
        fields: u32,
        statics: u32,
    },
    Initialize {
        list: u32,
        this: u32,
    },
    Prop {
        prop: NodeId,
        dst: u32,
    },
    Declare(NodeId, DeclKind),
    Pattern {
        target: NodeId,
        src: u32,
        init: bool,
    },
    PatternItem {
        node: NodeId,
        from: step::Input,
        init: bool,
    },
    DeleteIn(NodeId, u32),
    /// Returns the register's value, through any `finally` around.
    Ret(u32),
    End,
}

mod step;

fn oom<E>(_: E) -> CompileError {
    CompileError::OutOfMemory
}

fn push<T>(v: &mut BudgetVec<T>, item: T) -> R<()> {
    v.try_push(item).map_err(oom)
}

fn get<T: Copy>(v: &BudgetVec<T>, i: u32) -> R<T> {
    v.get(i as usize).copied().ok_or(CompileError::Internal)
}

fn len32<T>(v: &BudgetVec<T>) -> R<u32> {
    u32::try_from(v.len()).map_err(|_| CompileError::TooLarge)
}

/// Looks through parentheses.
fn bare(ast: &Ast, mut node: NodeId) -> R<NodeId> {
    while let Kind::Paren(inner) = kind(ast, node)? {
        node = inner;
    }
    Ok(node)
}

/// Whether `node` is an anonymous function definition (§8.4.3).
fn anonymous_function(ast: &Ast, node: NodeId) -> R<bool> {
    Ok(matches!(
        kind(ast, bare(ast, node)?)?,
        Kind::Function(f) if f.name.is_none()
    ))
}

struct Emitter<'a> {
    module_body: u32,
    top_level_await: bool,
    ast: &'a Ast,
    an: &'a Analysis,
    budget: &'a Budget,
    locs: BudgetVec<Loc>,
    genv_size: BudgetVec<u32>,
    /// Per function: its unit, or NONE until queued.
    func_unit: BudgetVec<u32>,
    func_name: BudgetVec<(u8, NameSrc)>,
    /// Per unit: its function, and where its outer chain lies in `chains`.
    unit_func: BudgetVec<u32>,
    unit_chain: BudgetVec<(u32, u32)>,
    chains: BudgetVec<u32>,
    /// Per atom: the unit and index of its constant in that unit.
    atom_const: BudgetVec<(u32, u32)>,
    units: BudgetVec<Unit>,

    // The function being compiled.
    unit: u32,
    func: u32,
    strict: bool,
    ops: BudgetVec<u8>,
    consts: BudgetVec<Const>,
    children: BudgetVec<u32>,
    scopes: BudgetVec<EnvScope>,
    env_genv: BudgetVec<u32>,
    handlers: BudgetVec<Handler>,
    labels: BudgetVec<u32>,
    fixups: BudgetVec<(u32, u32)>,
    next_reg: u32,
    max_reg: u32,
    state: u32,
    ctl: BudgetVec<Ctl>,
    label_atoms: BudgetVec<u32>,
    chain: BudgetVec<u32>,
    completion: u32,
    fin_jumps: BudgetVec<FinJump>,
    fin_return: BudgetVec<bool>,
    work: BudgetVec<W>,
    /// Items a step builds before pushing them, first to run first.
    pending: BudgetVec<W>,
    arguments_reg: u32,
}

/// Compiles the script at `root`.
pub(crate) fn compile(ast: &Ast, root: NodeId, budget: &Budget) -> R<Program> {
    let an = analyze(ast, root, budget)?;
    let mut e = Emitter {
        module_body: 0,
        top_level_await: false,
        ast,
        an: &an,
        budget,
        locs: BudgetVec::filled(budget, an.bindings.len(), Loc::None).map_err(oom)?,
        genv_size: BudgetVec::new(budget).map_err(oom)?,
        func_unit: BudgetVec::filled(budget, an.funcs.len(), NONE).map_err(oom)?,
        func_name: BudgetVec::filled(budget, an.funcs.len(), (0, NameSrc::None)).map_err(oom)?,
        unit_func: BudgetVec::new(budget).map_err(oom)?,
        unit_chain: BudgetVec::new(budget).map_err(oom)?,
        chains: BudgetVec::new(budget).map_err(oom)?,
        atom_const: BudgetVec::filled(budget, ast.atom_count(), (NONE, 0)).map_err(oom)?,
        units: BudgetVec::new(budget).map_err(oom)?,
        unit: 0,
        func: 0,
        strict: false,
        ops: BudgetVec::new(budget).map_err(oom)?,
        consts: BudgetVec::new(budget).map_err(oom)?,
        children: BudgetVec::new(budget).map_err(oom)?,
        scopes: BudgetVec::new(budget).map_err(oom)?,
        env_genv: BudgetVec::new(budget).map_err(oom)?,
        handlers: BudgetVec::new(budget).map_err(oom)?,
        labels: BudgetVec::new(budget).map_err(oom)?,
        fixups: BudgetVec::new(budget).map_err(oom)?,
        next_reg: 0,
        max_reg: 0,
        state: ROOT,
        ctl: BudgetVec::new(budget).map_err(oom)?,
        label_atoms: BudgetVec::new(budget).map_err(oom)?,
        chain: BudgetVec::new(budget).map_err(oom)?,
        completion: NO_REG,
        fin_jumps: BudgetVec::new(budget).map_err(oom)?,
        fin_return: BudgetVec::new(budget).map_err(oom)?,
        work: BudgetVec::new(budget).map_err(oom)?,
        pending: BudgetVec::new(budget).map_err(oom)?,
        arguments_reg: NO_REG,
    };
    let script = get_func_of(&an, root)?;
    e.queue(script, 0, 0)?;
    let mut next = 0u32;
    while next < len32(&e.unit_func)? {
        e.function(next)?;
        next += 1;
    }
    let mut regexes = BudgetVec::with_capacity(budget, ast.regexes.len()).map_err(oom)?;
    for re in ast.regexes.iter() {
        regexes
            .try_push(re.try_clone().map_err(oom)?)
            .map_err(oom)?;
    }
    if ast.module().is_some() {
        e.units.first_mut().ok_or(CompileError::Internal)?.kind = CodeKind::Module;
    }
    Ok(Program {
        top_level_await: e.top_level_await,
        regexes,
        module_body: e.module_body,
        units: e.units,
        source: None,
    })
}

fn get_func_of(an: &Analysis, node: NodeId) -> R<u32> {
    let f = get(&an.node_scope, node.0)?;
    if f == NONE {
        return Err(CompileError::Internal);
    }
    Ok(f)
}

impl Emitter<'_> {
    // Units and constants.

    /// Gives function `f` a unit, closing over the chain at `chains[start..start+len]`.
    fn queue(&mut self, f: u32, start: u32, len: u32) -> R<u32> {
        let unit = len32(&self.unit_func)?;
        if unit as usize >= MAX_TABLE {
            return Err(CompileError::TooLarge);
        }
        push(&mut self.unit_func, f)?;
        push(&mut self.unit_chain, (start, len))?;
        *self
            .func_unit
            .get_mut(f as usize)
            .ok_or(CompileError::Internal)? = unit;
        Ok(unit)
    }

    /// The child index of the function at `node`, queued with the chain
    /// of environments around this point.
    fn child(&mut self, node: NodeId) -> R<u32> {
        let f = get_func_of(self.an, node)?;
        if get(&self.func_unit, f)? != NONE {
            return Err(CompileError::Internal);
        }
        let start = len32(&self.chains)?;
        let mut s = self.state;
        while s != ROOT {
            push(&mut self.chains, get(&self.env_genv, s)?)?;
            s = self
                .scopes
                .get(s as usize)
                .ok_or(CompileError::Internal)?
                .parent;
        }
        let (os, ol) = get(&self.unit_chain, self.unit)?;
        for i in os..os.saturating_add(ol) {
            let g = get(&self.chains, i)?;
            push(&mut self.chains, g)?;
        }
        let len = len32(&self.chains)? - start;
        let unit = self.queue(f, start, len)?;
        let index = len32(&self.children)?;
        if index as usize >= MAX_TABLE {
            return Err(CompileError::TooLarge);
        }
        push(&mut self.children, unit)?;
        Ok(index)
    }

    fn constant(&mut self, c: Const) -> R<u32> {
        if let Const::Atom(a) = c {
            let (unit, index) = get(&self.atom_const, a)?;
            if unit == self.unit {
                return Ok(index);
            }
        }
        let index = len32(&self.consts)?;
        if index as usize >= MAX_CONSTANTS {
            return Err(CompileError::TooLarge);
        }
        push(&mut self.consts, c)?;
        if let Const::Atom(a) = c {
            *self
                .atom_const
                .get_mut(a as usize)
                .ok_or(CompileError::Internal)? = (self.unit, index);
        }
        Ok(index)
    }

    fn atom(&mut self, atom: u32) -> R<u32> {
        self.constant(Const::Atom(atom))
    }

    // Registers, labels and instructions.

    fn temp(&mut self) -> R<u32> {
        let r = self.next_reg;
        self.next_reg = r.checked_add(1).ok_or(CompileError::TooLarge)?;
        if self.next_reg > MAX_REGISTERS {
            return Err(CompileError::TooLarge);
        }
        self.max_reg = self.max_reg.max(self.next_reg);
        Ok(r)
    }

    fn temps(&mut self, n: u32) -> R<u32> {
        let r = self.next_reg;
        self.next_reg = r.checked_add(n).ok_or(CompileError::TooLarge)?;
        if self.next_reg > MAX_REGISTERS {
            return Err(CompileError::TooLarge);
        }
        self.max_reg = self.max_reg.max(self.next_reg);
        Ok(r)
    }

    fn label(&mut self) -> R<u32> {
        let l = len32(&self.labels)?;
        push(&mut self.labels, NONE)?;
        Ok(l)
    }

    fn op(&mut self, op: Op, args: &[u32]) -> R<()> {
        if self.unit == 0
            && self.ast.module().is_some()
            && matches!(op, Op::Await | Op::AsyncIterStart)
        {
            self.top_level_await = true;
        }
        let operands = op.operands();
        if operands.len() != args.len() {
            return Err(CompileError::Internal);
        }
        if self.ops.len().saturating_add(op.len()) > MAX_BYTECODE {
            return Err(CompileError::TooLarge);
        }
        push(&mut self.ops, op as u8)?;
        for (&kind, &arg) in operands.iter().zip(args) {
            if kind == Operand::Jump {
                let at = len32(&self.ops)?;
                push(&mut self.fixups, (at, arg))?;
            }
            for b in arg.to_le_bytes() {
                push(&mut self.ops, b)?;
            }
        }
        Ok(())
    }

    fn op3(op: Op, args: &[u32]) -> W {
        let mut a = [0u32; 4];
        for (slot, &v) in a.iter_mut().zip(args) {
            *slot = v;
        }
        W::Op(op, a)
    }

    fn emit_w(&mut self, op: Op, a: [u32; 4]) -> R<()> {
        let n = op.operands().len();
        self.op(op, a.get(..n).ok_or(CompileError::Internal)?)
    }

    /// Pushes work items to run in the order given.
    fn seq(&mut self, items: &[W]) -> R<()> {
        for &item in items.iter().rev() {
            push(&mut self.work, item)?;
        }
        Ok(())
    }

    fn load_number(&mut self, dst: u32, n: f64) -> R<()> {
        let i = n as i32;
        if f64::from(i) == n && !(i == 0 && n.is_sign_negative()) {
            return self.op(Op::LoadInt, &[dst, i as u32]);
        }
        let c = self.constant(Const::Number(n))?;
        self.op(Op::LoadConst, &[dst, c])
    }

    fn undef_completion(&mut self) -> R<()> {
        if self.completion != NO_REG {
            self.op(Op::LoadUndef, &[self.completion])?;
        }
        Ok(())
    }

    // Environments and bindings.

    /// How far out the environment `genv` is from here.
    fn depth_of(&self, genv: u32) -> R<u32> {
        let mut depth = 0u32;
        let mut s = self.state;
        while s != ROOT {
            if get(&self.env_genv, s)? == genv {
                return Ok(depth);
            }
            depth += 1;
            s = self
                .scopes
                .get(s as usize)
                .ok_or(CompileError::Internal)?
                .parent;
        }
        let (os, ol) = get(&self.unit_chain, self.unit)?;
        for i in os..os.saturating_add(ol) {
            if get(&self.chains, i)? == genv {
                return Ok(depth);
            }
            depth += 1;
        }
        Err(CompileError::Internal)
    }

    fn binding_name(&mut self, b: u32, atom: u32) -> R<u32> {
        let atom = if b == NONE {
            atom
        } else {
            self.an
                .bindings
                .get(b as usize)
                .ok_or(CompileError::Internal)?
                .atom
        };
        self.atom(atom)
    }

    fn load(&mut self, b: u32, atom: u32, dst: u32) -> R<()> {
        let loc = if b == NONE || self.an.dynamic && atom != NONE {
            Loc::Global
        } else {
            get(&self.locs, b)?
        };
        match loc {
            Loc::Global => {
                let c = self.binding_name(b, atom)?;
                return self.op(Op::GetGlobal, &[dst, c]);
            }
            Loc::Reg(r) => self.op(Op::Move, &[dst, r])?,
            Loc::Env { genv, slot } => {
                let d = self.depth_of(genv)?;
                self.op(Op::GetEnv, &[dst, d, slot])?;
            }
            Loc::None => return Err(CompileError::Internal),
        }
        let kind = self
            .an
            .bindings
            .get(b as usize)
            .ok_or(CompileError::Internal)?
            .kind;
        if kind.lexical() {
            let c = self.binding_name(b, atom)?;
            self.op(Op::CheckHole, &[dst, c])?;
        }
        Ok(())
    }

    fn write(&mut self, b: u32, src: u32) -> R<()> {
        match get(&self.locs, b)? {
            Loc::Reg(r) => {
                if r != src {
                    self.op(Op::Move, &[r, src])?;
                }
                Ok(())
            }
            Loc::Env { genv, slot } => {
                let d = self.depth_of(genv)?;
                self.op(Op::SetEnv, &[d, slot, src])
            }
            _ => Err(CompileError::Internal),
        }
    }

    fn store(&mut self, b: u32, atom: u32, src: u32, init: bool) -> R<()> {
        if b == NONE || self.an.dynamic && !init && atom != NONE {
            let c = self.atom(atom)?;
            return self.op(Op::SetGlobal, &[src, c]);
        }
        let binding = self
            .an
            .bindings
            .get(b as usize)
            .ok_or(CompileError::Internal)?;
        let kind = binding.kind;
        match kind {
            BindKind::Global => {
                let c = self.binding_name(b, atom)?;
                self.op(Op::SetGlobal, &[src, c])
            }
            BindKind::GlobalLex => {
                let c = self.binding_name(b, atom)?;
                self.op(if init { Op::InitLex } else { Op::SetGlobal }, &[src, c])
            }
            BindKind::FuncSelf if !init => {
                if self.strict {
                    let c = self.binding_name(b, atom)?;
                    self.op(Op::ThrowConst, &[c])?;
                }
                Ok(())
            }
            BindKind::Let | BindKind::Const | BindKind::Formal if !init => {
                let t = self.temp()?;
                self.load(b, atom, t)?;
                self.next_reg = t;
                if kind == BindKind::Const {
                    let c = self.binding_name(b, atom)?;
                    return self.op(Op::ThrowConst, &[c]);
                }
                self.write(b, src)
            }
            _ => self.write(b, src),
        }
    }

    fn scope_bindings(&self, scope: u32) -> R<u32> {
        Ok(self
            .an
            .scopes
            .get(scope as usize)
            .ok_or(CompileError::Internal)?
            .head)
    }

    /// Opens an environment of `size` slots, its bindings' `genv`.
    fn push_env(&mut self, size: u32) -> R<u32> {
        if size > MAX_ENV_SLOTS {
            return Err(CompileError::TooLarge);
        }
        let genv = len32(&self.genv_size)?;
        push(&mut self.genv_size, size)?;
        let index = len32(&self.scopes)?;
        if index as usize >= MAX_TABLE {
            return Err(CompileError::TooLarge);
        }
        push(
            &mut self.scopes,
            EnvScope {
                parent: self.state,
                size,
            },
        )?;
        push(&mut self.env_genv, genv)?;
        self.op(Op::PushEnv, &[index])?;
        self.state = index;
        Ok(genv)
    }

    fn bind_eval(&mut self, id: u32, slot: u32) -> R<()> {
        let b = self
            .an
            .bindings
            .get(id as usize)
            .ok_or(CompileError::Internal)?;
        let kind = b.kind;
        let ck = self
            .an
            .funcs
            .get(self.func as usize)
            .ok_or(CompileError::Internal)?
            .kind;
        if !self.an.dynamic
            && !(ck.method() && matches!(kind, BindKind::This | BindKind::NewTarget))
        {
            return Ok(());
        }
        if matches!(kind, BindKind::This | BindKind::NewTarget) {
            if ck != CodeKind::Script {
                self.op(
                    Op::BindContext,
                    &[slot, u32::from(kind == BindKind::NewTarget)],
                )?;
            }
            return Ok(());
        }
        let mode = match kind {
            BindKind::Let | BindKind::LexFunction => 1,
            BindKind::Arguments | BindKind::Formal
                if self
                    .an
                    .funcs
                    .get(self.func as usize)
                    .is_some_and(|r| r.param_scope == b.scope) =>
            {
                1
            }
            BindKind::Const => 2,
            BindKind::FuncSelf => 3,
            _ => 0,
        };
        let name = self.atom(b.atom)?;
        self.op(Op::BindName, &[name, slot, mode])
    }

    fn pop_env(&mut self) -> R<()> {
        self.op(Op::PopEnv, &[])?;
        self.state = self
            .scopes
            .get(self.state as usize)
            .ok_or(CompileError::Internal)?
            .parent;
        Ok(())
    }

    /// Lays out a block scope's bindings and opens it: an environment for
    /// those captured, registers for the rest, lexical ones in their TDZ,
    /// its functions made.
    fn enter(&mut self, scope: u32) -> R<()> {
        let mut captured = 0u32;
        let mut at = self.scope_bindings(scope)?;
        while at != NONE {
            let b = self
                .an
                .bindings
                .get(at as usize)
                .ok_or(CompileError::Internal)?;
            let next = b.next;
            if b.captured {
                captured += 1;
            } else {
                let r = self.temp()?;
                *self
                    .locs
                    .get_mut(at as usize)
                    .ok_or(CompileError::Internal)? = Loc::Reg(r);
                if b.kind.lexical() {
                    self.op(Op::LoadHole, &[r])?;
                }
            }
            at = next;
        }
        if captured > 0 {
            let genv = self.push_env(captured)?;
            push(
                &mut self.ctl,
                Ctl {
                    kind: CtlKind::Scope,
                    labels: (0, 0),
                },
            )?;
            let mut slot = 0u32;
            let mut at = self.scope_bindings(scope)?;
            while at != NONE {
                let b = self
                    .an
                    .bindings
                    .get(at as usize)
                    .ok_or(CompileError::Internal)?;
                let next = b.next;
                if b.captured {
                    *self
                        .locs
                        .get_mut(at as usize)
                        .ok_or(CompileError::Internal)? = Loc::Env { genv, slot };
                    self.bind_eval(at, slot)?;
                    slot += 1;
                }
                at = next;
            }
        }
        let mut at = self.scope_bindings(scope)?;
        while at != NONE {
            let b = self
                .an
                .bindings
                .get(at as usize)
                .ok_or(CompileError::Internal)?;
            let (next, node, kind) = (b.next, b.node, b.kind);
            if kind == BindKind::LexFunction && node != NONE {
                let t = self.temp()?;
                let k = self.child(NodeId(node))?;
                self.op(Op::MakeClosure, &[t, k])?;
                self.write(at, t)?;
                self.next_reg = t;
            }
            at = next;
        }
        Ok(())
    }

    fn scope_has_env(&self, scope: u32) -> R<bool> {
        let mut at = self.scope_bindings(scope)?;
        while at != NONE {
            let b = self
                .an
                .bindings
                .get(at as usize)
                .ok_or(CompileError::Internal)?;
            if b.captured {
                return Ok(true);
            }
            at = b.next;
        }
        Ok(false)
    }

    fn exit(&mut self, scope: u32) -> R<()> {
        if self.scope_has_env(scope)? {
            self.pop_env()?;
            match self.ctl.pop() {
                Some(Ctl {
                    kind: CtlKind::Scope,
                    ..
                }) => {}
                _ => return Err(CompileError::Internal),
            }
        }
        Ok(())
    }

    // Functions.

    #[allow(clippy::too_many_lines)]
    fn function(&mut self, unit: u32) -> R<()> {
        let f = get(&self.unit_func, unit)?;
        let rec = self
            .an
            .funcs
            .get(f as usize)
            .ok_or(CompileError::Internal)?;
        let (fnode, ck, strict, scope, name_scope) =
            (rec.node, rec.kind, rec.strict, rec.scope, rec.name_scope);
        let uses_arguments = rec.uses_arguments;
        let param_scope = rec.param_scope;
        let initialize = rec.initialize;
        self.unit = unit;
        self.func = f;
        self.strict = strict;
        self.ops = BudgetVec::new(self.budget).map_err(oom)?;
        self.consts = BudgetVec::new(self.budget).map_err(oom)?;
        self.children = BudgetVec::new(self.budget).map_err(oom)?;
        self.scopes = BudgetVec::new(self.budget).map_err(oom)?;
        self.handlers = BudgetVec::new(self.budget).map_err(oom)?;
        self.env_genv.clear();
        self.labels.clear();
        self.label_atoms.clear();
        self.fixups.clear();
        self.ctl.clear();
        self.chain.clear();
        self.fin_jumps.clear();
        self.fin_return.clear();
        self.work.clear();
        self.state = ROOT;
        self.completion = NO_REG;
        self.arguments_reg = NO_REG;
        let (params, body) = match kind(self.ast, fnode)? {
            Kind::Script { body, .. } => (crate::ast::List::default(), body),
            Kind::Function(fun) => (fun.params, fun.body),
            _ => return Err(CompileError::Internal),
        };
        let nparams = params.len;
        let simple = self
            .ast
            .list(params)
            .iter()
            .all(|&p| matches!(self.ast.node(p).map(|n| n.kind), Some(Kind::Identifier(_))));
        self.next_reg = REG_PARAMS
            .checked_add(nparams)
            .ok_or(CompileError::TooLarge)?;
        if self.next_reg > MAX_REGISTERS {
            return Err(CompileError::TooLarge);
        }
        self.max_reg = self.next_reg;
        if ck.async_function() || (ck == CodeKind::Script && self.ast.module().is_some()) {
            // The result promise follows the incoming parameters and
            // stays live through the prologue and every suspension.
            self.temp()?;
        }

        // The function's own name, in a scope of its own outside the body.
        if name_scope != NONE {
            let b = self.scope_bindings(name_scope)?;
            let captured = self
                .an
                .bindings
                .get(b as usize)
                .ok_or(CompileError::Internal)?
                .captured;
            if captured {
                let genv = self.push_env(1)?;
                *self
                    .locs
                    .get_mut(b as usize)
                    .ok_or(CompileError::Internal)? = Loc::Env { genv, slot: 0 };
                self.bind_eval(b, 0)?;
                self.op(Op::SetEnv, &[0, 0, REG_CALLEE])?;
            } else {
                let r = self.temp()?;
                *self
                    .locs
                    .get_mut(b as usize)
                    .ok_or(CompileError::Internal)? = Loc::Reg(r);
                self.op(Op::Move, &[r, REG_CALLEE])?;
            }
        }

        self.function_scope(
            if param_scope == NONE {
                scope
            } else {
                param_scope
            },
            ck,
            uses_arguments,
            simple && !strict && uses_arguments,
        )?;
        if ck == CodeKind::Constructor {
            self.base_fields()?;
        }
        if initialize {
            for (i, &p) in self.ast.list(params).iter().enumerate() {
                let r = REG_PARAMS + i as u32;
                self.formal(p, r)?;
                while let Some(item) = self.work.pop() {
                    self.step(item)?;
                }
            }
        }
        if param_scope != NONE {
            self.function_scope(scope, ck, uses_arguments, false)?;
        }

        if ck == CodeKind::DefaultDerived {
            if self.arguments_reg == NO_REG {
                self.arguments_reg = self.temp()?;
            }
            self.forward_super()?;
        }

        // Hoisted functions (§10.2.11 step 36), and a script's globals
        // (§16.1.7).
        if ck == CodeKind::Script {
            self.global_declarations(scope)?;
            if self.ast.module().is_some() {
                self.module_body = len32(&self.ops)?;
            }
            let cr = self.temp()?;
            self.op(Op::LoadUndef, &[cr])?;
            self.completion = cr;
        } else {
            let mut at = self.scope_bindings(scope)?;
            while at != NONE {
                let b = self
                    .an
                    .bindings
                    .get(at as usize)
                    .ok_or(CompileError::Internal)?;
                let (next, node) = (b.next, b.node);
                if node != NONE {
                    let t = self.temp()?;
                    let k = self.child(NodeId(node))?;
                    self.op(Op::MakeClosure, &[t, k])?;
                    self.write(at, t)?;
                    self.next_reg = t;
                }
                at = next;
            }
        }

        if ck.generator() {
            self.op(Op::GeneratorStart, &[])?;
        }
        let body_nodes = self.ast.list(body);
        let concise = matches!(
            kind(self.ast, fnode)?,
            Kind::Function(fun) if fun.kind == FunctionKind::ArrowExpression || fun.kind == FunctionKind::Field && fun.body.len > 0
        );
        push(&mut self.work, W::End)?;
        if concise {
            let &[e] = body_nodes else {
                return Err(CompileError::Internal);
            };
            let t = self.temp()?;
            self.seq(&[W::Expr(e, t), Self::op3(Op::Return, &[t])])?;
        } else {
            for &n in body_nodes.iter().rev() {
                push(&mut self.work, W::Stmt(n))?;
            }
        }
        while let Some(item) = self.work.pop() {
            self.step(item)?;
        }
        self.finish(unit, nparams, ck, strict, f, simple)
    }

    fn function_scope(
        &mut self,
        scope: u32,
        ck: CodeKind,
        uses_arguments: bool,
        mapped: bool,
    ) -> R<()> {
        // Even captured arguments arrive in a register. Reserve it before
        // initializing hoisted variables can borrow a temporary.
        if uses_arguments && self.arguments_reg == NO_REG {
            self.arguments_reg = self.temp()?;
        }
        let mut captured = 0u32;
        let mut at = self.scope_bindings(scope)?;
        while at != NONE {
            let b = self
                .an
                .bindings
                .get(at as usize)
                .ok_or(CompileError::Internal)?;
            let (next, bkind, cap, pos) = (b.next, b.kind, b.captured, b.pos);
            let loc = match bkind {
                BindKind::Global | BindKind::GlobalLex => Loc::Global,
                _ if cap || (mapped && bkind == BindKind::Param) => {
                    captured += 1;
                    Loc::None
                }
                BindKind::Param => Loc::Reg(REG_PARAMS + pos),
                BindKind::This => Loc::Reg(REG_THIS),
                BindKind::NewTarget => Loc::Reg(REG_NEW_TARGET),
                BindKind::Arguments if uses_arguments => Loc::Reg(self.arguments_reg),
                _ => {
                    let r = self.temp()?;
                    if bkind.lexical() {
                        self.op(Op::LoadHole, &[r])?;
                    }
                    Loc::Reg(r)
                }
            };
            *self
                .locs
                .get_mut(at as usize)
                .ok_or(CompileError::Internal)? = loc;
            at = next;
        }
        if captured > 0 || self.an.dynamic && ck != CodeKind::Script {
            let genv = self.push_env(captured)?;
            if self.an.dynamic && ck != CodeKind::Script {
                self.op(Op::VariableEnv, &[])?;
            }
            let mut slot = 0u32;
            let mut at = self.scope_bindings(scope)?;
            while at != NONE {
                let b = self
                    .an
                    .bindings
                    .get(at as usize)
                    .ok_or(CompileError::Internal)?;
                let (next, bkind, cap, pos) = (b.next, b.kind, b.captured, b.pos);
                // For duplicate names the binding holds the last position.
                let link = mapped && bkind == BindKind::Param;
                if (cap || link) && !matches!(bkind, BindKind::Global | BindKind::GlobalLex) {
                    *self
                        .locs
                        .get_mut(at as usize)
                        .ok_or(CompileError::Internal)? = Loc::Env { genv, slot };
                    self.bind_eval(at, slot)?;
                    let src = match bkind {
                        BindKind::Param => Some(REG_PARAMS + pos),
                        BindKind::This => Some(REG_THIS),
                        BindKind::NewTarget => Some(REG_NEW_TARGET),
                        BindKind::Arguments if uses_arguments => Some(self.arguments_reg),
                        k if k.lexical() => None,
                        _ => {
                            let t = self.temp()?;
                            self.op(Op::LoadUndef, &[t])?;
                            self.op(Op::SetEnv, &[0, slot, t])?;
                            // The `undefined` is needed no longer: the next
                            // binding's reuses its register.
                            self.next_reg = t;
                            None
                        }
                    };
                    if let Some(src) = src {
                        self.op(Op::SetEnv, &[0, slot, src])?;
                    }
                    if link {
                        self.op(Op::MapArgument, &[pos, slot])?;
                    }
                    slot += 1;
                }
                at = next;
            }
        }

        let mut at = self.scope_bindings(scope)?;
        while at != NONE {
            let b = self
                .an
                .bindings
                .get(at as usize)
                .ok_or(CompileError::Internal)?;
            let next = b.next;
            if b.copy_from != NONE && b.node == NONE {
                let from = b.copy_from;
                let t = self.temp()?;
                self.load(from, NONE, t)?;
                self.write(at, t)?;
                self.next_reg = t;
            }
            at = next;
        }
        Ok(())
    }

    fn global_declarations(&mut self, scope: u32) -> R<()> {
        // The scope's bindings in declaration order: its list runs newest
        // first, so it is read into storage and turned round.
        let mut order: BudgetVec<u32> = BudgetVec::new(self.budget).map_err(oom)?;
        let mut at = self.scope_bindings(scope)?;
        while at != NONE {
            push(&mut order, at)?;
            at = self
                .an
                .bindings
                .get(at as usize)
                .ok_or(CompileError::Internal)?
                .next;
        }
        order.reverse();
        // Functions in the order of the declaration that initializes each
        // name, its last (§16.1.7 step 8's functionsToInitialize); a later
        // node is later in the source.
        let mut funcs: BudgetVec<(u32, u32)> = BudgetVec::new(self.budget).map_err(oom)?;
        for &b in order.iter() {
            let binding = self
                .an
                .bindings
                .get(b as usize)
                .ok_or(CompileError::Internal)?;
            if binding.kind == BindKind::Global && binding.node != NONE {
                push(&mut funcs, (binding.node, b))?;
            }
        }
        funcs.sort_unstable();
        // §16.1.7's order: the lexical names' SyntaxError checks, then the
        // var names'; CanDeclareGlobalFunction's TypeErrors, the functions
        // last declared first (step 8 walks the declarations backward);
        // CanDeclareGlobalVar's; then B.3.2.2's vars, the functions, the
        // vars and the lexical bindings, each in declaration order, so
        // the global object's properties are made in that order.
        for pass in 0..8 {
            if pass == 2 || pass == 5 {
                let n = funcs.len();
                for i in 0..n {
                    let at = if pass == 2 {
                        n.saturating_sub(i + 1)
                    } else {
                        i
                    };
                    let (node, b) = *funcs.get(at).ok_or(CompileError::Internal)?;
                    let atom = self
                        .an
                        .bindings
                        .get(b as usize)
                        .ok_or(CompileError::Internal)?
                        .atom;
                    let c = self.atom(atom)?;
                    if pass == 2 {
                        self.op(Op::CheckFunc, &[c])?;
                    } else {
                        let t = self.temp()?;
                        let k = self.child(NodeId(node))?;
                        self.op(Op::MakeClosure, &[t, k])?;
                        self.op(Op::DeclFunc, &[c, t])?;
                        self.next_reg = t;
                    }
                }
                continue;
            }
            for i in 0..order.len() {
                let at = *order.get(i).ok_or(CompileError::Internal)?;
                let b = self
                    .an
                    .bindings
                    .get(at as usize)
                    .ok_or(CompileError::Internal)?;
                let (bkind, atom, node, annex) = (b.kind, b.atom, b.node, b.annex);
                let plain_var = bkind == BindKind::Global && node == NONE && !annex;
                match (pass, bkind) {
                    (0, BindKind::GlobalLex) => {
                        let c = self.atom(atom)?;
                        self.op(Op::CheckLex, &[c])?;
                    }
                    (1, BindKind::Global) if !annex => {
                        let c = self.atom(atom)?;
                        self.op(Op::CheckVar, &[c])?;
                    }
                    (3, BindKind::Global) if plain_var => {
                        let c = self.atom(atom)?;
                        self.op(Op::CheckDeclVar, &[c])?;
                    }
                    (4, BindKind::Global) if annex => {
                        let c = self.atom(atom)?;
                        self.op(Op::DeclAnnex, &[c])?;
                    }
                    (6, BindKind::Global) if plain_var => {
                        let c = self.atom(atom)?;
                        self.op(Op::DeclVar, &[c])?;
                    }
                    (7, BindKind::GlobalLex) => {
                        let konst = self.global_const(at)?;
                        let c = self.atom(atom)?;
                        self.op(Op::DeclLex, &[c, u32::from(konst)])?;
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn global_const(&self, b: u32) -> R<bool> {
        Ok(self
            .an
            .bindings
            .get(b as usize)
            .ok_or(CompileError::Internal)?
            .konst)
    }

    fn finish(
        &mut self,
        unit: u32,
        nparams: u32,
        kind: CodeKind,
        strict: bool,
        f: u32,
        simple: bool,
    ) -> R<()> {
        for h in self.handlers.iter_mut() {
            for at in [&mut h.start, &mut h.end, &mut h.target] {
                let offset = self.labels.get(*at as usize).copied().unwrap_or(NONE);
                if offset == NONE {
                    return Err(CompileError::Internal);
                }
                *at = offset;
            }
        }
        // A handler over no instructions, an empty `try` block's, is none.
        let mut kept = 0usize;
        for i in 0..self.handlers.len() {
            let h = *self.handlers.get(i).ok_or(CompileError::Internal)?;
            if h.start < h.end {
                *self.handlers.get_mut(kept).ok_or(CompileError::Internal)? = h;
                kept += 1;
            }
        }
        self.handlers.truncate(kept);
        for &(at, label) in self.fixups.iter() {
            let target = get(&self.labels, label)?;
            if target == NONE {
                return Err(CompileError::Internal);
            }
            let bytes = target.to_le_bytes();
            let at = at as usize;
            let slot = self
                .ops
                .get_mut(at..at.saturating_add(4))
                .ok_or(CompileError::Internal)?;
            for (s, b) in slot.iter_mut().zip(bytes) {
                *s = b;
            }
        }
        let mut outer = BudgetVec::new(self.budget).map_err(oom)?;
        let (os, ol) = get(&self.unit_chain, unit)?;
        for i in os..os.saturating_add(ol) {
            let g = get(&self.chains, i)?;
            push(&mut outer, get(&self.genv_size, g)?)?;
        }
        let (name_prefix, name) = get(&self.func_name, f)?;
        let name = match (name, kind) {
            (
                NameSrc::None,
                CodeKind::Normal | CodeKind::Generator | CodeKind::Async | CodeKind::AsyncGenerator,
            ) => match kind_name(self.ast, self.an, f)? {
                Some(a) => NameSrc::Atom(a),
                None => NameSrc::None,
            },
            _ => name,
        };
        let function = self
            .an
            .funcs
            .get(f as usize)
            .ok_or(CompileError::Internal)?
            .node;
        let mut length = nparams;
        let mut rest = false;
        if let Kind::Function(fun) = super::analyze::kind(self.ast, function)? {
            for (i, &p) in self.ast.list(fun.params).iter().enumerate() {
                let item = super::analyze::kind(self.ast, p)?;
                rest |= matches!(item, Kind::Spread { .. });
                if matches!(item, Kind::Assign { .. } | Kind::Spread { .. }) {
                    length = length.min(i as u32);
                }
            }
        }
        let u = Unit {
            span: self.ast.node(function).ok_or(CompileError::Internal)?.span,
            ops: core::mem::replace(&mut self.ops, BudgetVec::new(self.budget).map_err(oom)?),
            consts: core::mem::replace(&mut self.consts, BudgetVec::new(self.budget).map_err(oom)?),
            children: core::mem::replace(
                &mut self.children,
                BudgetVec::new(self.budget).map_err(oom)?,
            ),
            scopes: core::mem::replace(&mut self.scopes, BudgetVec::new(self.budget).map_err(oom)?),
            outer,
            handlers: core::mem::replace(
                &mut self.handlers,
                BudgetVec::new(self.budget).map_err(oom)?,
            ),
            nregs: self.max_reg,
            nparams,
            length,
            rest,
            simple,
            kind,
            strict,
            arguments_reg: self.arguments_reg,
            name_prefix,
            name,
        };
        if len32(&self.units)? != unit {
            return Err(CompileError::Internal);
        }
        push(&mut self.units, u)
    }
}

/// A function declaration's or named expression's own name.
fn kind_name(ast: &Ast, an: &Analysis, f: u32) -> R<Option<u32>> {
    let node = an.funcs.get(f as usize).ok_or(CompileError::Internal)?.node;
    Ok(match kind(ast, node)? {
        Kind::Function(fun) => fun.name.map(|a| a.0),
        _ => None,
    })
}
