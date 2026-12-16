//! The bytecode validator (td-js/DESIGN.md, "Bounded work", Validation):
//! separate from the compiler, it checks each function's code once,
//! before any of it runs, so the interpreter may rely on what it proves:
//! every opcode known and whole, every register within the frame, every
//! constant, inner function and scope in its table, every jump and
//! handler to an instruction boundary, no instruction falling off the
//! end, and every environment operation consistent with one static scope
//! state per instruction, so each depth and slot names a binding that
//! exists. The interpreter still reads through `.get()` and turns any
//! failure into an engine fault; validation is what makes that path dead.
//!
//! Its work is linear in the code times the environment nesting.

use crate::bytecode::{
    operand, Op, Operand, MAX_BYTECODE, MAX_CONSTANTS, MAX_ENV_SLOTS, MAX_REGISTERS, MAX_TABLE,
    NO_REG, REG_PARAMS, ROOT,
};
use crate::compile::{Const, Program, Unit};
use td_alloc::{Budget, BudgetVec};

/// Why code was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Invalid {
    Bounds(&'static str),
    Opcode(u32),
    Truncated(u32),
    Register(u32),
    Constant(u32),
    Jump(u32),
    FallsOff,
    Scope(u32),
    Environment(u32),
    Handler(u32),
    Closure(u32),
    /// The validator's own storage was refused.
    OutOfMemory,
}

const UNSET: u32 = u32::MAX - 1;

type V<T> = Result<T, Invalid>;

fn at<T: Copy>(v: &[T], i: u32) -> Option<T> {
    v.get(i as usize).copied()
}

/// Validates every unit of `program`.
pub(crate) fn validate_program(program: &Program, budget: &Budget) -> V<()> {
    // The script is unit 0; a program without one has nothing to run.
    if program.units.is_empty() {
        return Err(Invalid::Bounds("no script"));
    }
    if let Some(bytes) = &program.source {
        if bytes.len() > crate::MAX_SOURCE {
            return Err(Invalid::Bounds("source length"));
        }
        // Validate generalized UTF-8 once, independently of the spans
        // that can overlap down the whole tree of nested functions.
        let mut rest: &[u8] = bytes;
        while let Err(error) = core::str::from_utf8(rest) {
            let Some([0xed, 0xa0..=0xbf, 0x80..=0xbf, tail @ ..]) = rest.get(error.valid_up_to()..)
            else {
                return Err(Invalid::Bounds("source encoding"));
            };
            rest = tail;
        }
    }
    for i in 0..program.units.len() {
        validate(program, i, budget)?;
    }
    Ok(())
}

struct Checker<'a> {
    program: &'a Program,
    unit: &'a Unit,
}

impl Checker<'_> {
    fn scope_parent(&self, s: u32, pc: u32) -> V<u32> {
        self.unit
            .scopes
            .get(s as usize)
            .map(|e| e.parent)
            .ok_or(Invalid::Scope(pc))
    }

    /// The size of the environment `depth` out from state `s`.
    fn env_size(&self, mut s: u32, mut depth: u32, pc: u32) -> V<u32> {
        while s != ROOT {
            let scope = self.unit.scopes.get(s as usize).ok_or(Invalid::Scope(pc))?;
            if depth == 0 {
                return Ok(scope.size);
            }
            depth -= 1;
            s = scope.parent;
        }
        at(&self.unit.outer, depth).ok_or(Invalid::Environment(pc))
    }

    /// Whether a closure made in state `s` matches the chain its code was
    /// compiled against.
    fn closure_fits(&self, s: u32, child: u32, pc: u32) -> V<()> {
        let unit = self
            .program
            .units
            .get(child as usize)
            .ok_or(Invalid::Closure(pc))?;
        let expected = &unit.outer;
        let mut i = 0usize;
        let mut s = s;
        while s != ROOT {
            let scope = self.unit.scopes.get(s as usize).ok_or(Invalid::Scope(pc))?;
            if expected.get(i) != Some(&scope.size) {
                return Err(Invalid::Closure(pc));
            }
            i += 1;
            s = scope.parent;
        }
        for &size in self.unit.outer.iter() {
            if expected.get(i) != Some(&size) {
                return Err(Invalid::Closure(pc));
            }
            i += 1;
        }
        if i != expected.len() {
            return Err(Invalid::Closure(pc));
        }
        Ok(())
    }
}

fn is_string(c: Option<&Const>) -> bool {
    matches!(c, Some(Const::Atom(_) | Const::Text(_) | Const::NumKey(_)))
}

#[allow(clippy::too_many_lines)]
fn validate(program: &Program, index: usize, budget: &Budget) -> V<()> {
    let unit = program
        .units
        .get(index)
        .ok_or(Invalid::Bounds("no such unit"))?;
    if let Some(bytes) = &program.source {
        let range = unit.span.start as usize..unit.span.end as usize;
        if bytes.get(range.clone()).is_none()
            || [range.start, range.end]
                .iter()
                .any(|i| matches!(bytes.get(*i), Some(0x80..=0xbf)))
        {
            return Err(Invalid::Bounds("source span"));
        }
    }
    for c in unit.consts.iter() {
        if matches!(c, Const::RegExp(index) if *index as usize >= program.regexes.len()) {
            return Err(Invalid::Bounds("regexp template"));
        }
    }
    let c = Checker { program, unit };
    let ops: &[u8] = &unit.ops;
    let len = ops.len();
    if len == 0 || len > MAX_BYTECODE {
        return Err(Invalid::Bounds("bytecode length"));
    }
    let nregs = unit.nregs;
    let incoming = REG_PARAMS
        .saturating_add(unit.nparams)
        .saturating_add(u32::from(
            unit.kind.async_function() || unit.kind == crate::bytecode::CodeKind::Module,
        ));
    if nregs > MAX_REGISTERS || nregs < incoming {
        return Err(Invalid::Bounds("registers"));
    }
    if unit.length > unit.nparams
        || (unit.rest && unit.length == unit.nparams)
        || (unit.simple && unit.length != unit.nparams)
    {
        return Err(Invalid::Bounds("formal parameters"));
    }
    // The prologue needs the arguments object, the fixed registers,
    // the incoming parameters and any async result promise together.
    if unit.arguments_reg != NO_REG
        && (unit.arguments_reg >= nregs || unit.arguments_reg < incoming)
    {
        return Err(Invalid::Bounds("arguments register"));
    }
    if unit.consts.len() > MAX_CONSTANTS
        || unit.children.len() > MAX_TABLE
        || unit.scopes.len() > MAX_TABLE
        || unit.handlers.len() > MAX_TABLE
        || unit.outer.len() > MAX_TABLE
    {
        return Err(Invalid::Bounds("tables"));
    }
    if index == 0 && !unit.outer.is_empty() {
        return Err(Invalid::Bounds("a script closes over nothing"));
    }
    for (i, scope) in unit.scopes.iter().enumerate() {
        let i = u32::try_from(i).map_err(|_| Invalid::Bounds("tables"))?;
        if scope.size > MAX_ENV_SLOTS || (scope.parent != ROOT && scope.parent >= i) {
            return Err(Invalid::Scope(i));
        }
    }
    if unit.outer.iter().any(|&s| s > MAX_ENV_SLOTS) {
        return Err(Invalid::Bounds("outer environment"));
    }
    for &child in unit.children.iter() {
        // Every child after its parent, as installation, last unit
        // first, needs; so no unit is its own ancestor.
        if child as usize >= program.units.len() || child as usize <= index {
            return Err(Invalid::Bounds("inner function"));
        }
    }
    let oom = |_| Invalid::OutOfMemory;
    let mut state: BudgetVec<u32> = BudgetVec::filled(budget, len, ROOT - 2).map_err(oom)?;

    // Decode: boundaries and static operand bounds.
    let module = unit.kind == crate::bytecode::CodeKind::Module;
    if module && (index != 0 || !unit.strict || unit.nparams != 0) {
        return Err(Invalid::Bounds("module code"));
    }
    let mut top_level_await = false;
    let mut pc = 0usize;
    while pc < len {
        let pc32 = pc as u32;
        let op = ops
            .get(pc)
            .and_then(|&b| Op::from_byte(b))
            .ok_or(Invalid::Opcode(pc32))?;
        if module && matches!(op, Op::Await | Op::AsyncIterStart) {
            top_level_await = true;
        }
        if matches!(
            op,
            Op::GeneratorStart | Op::Yield | Op::YieldResult | Op::Delegate
        ) && !unit.kind.generator()
        {
            return Err(Invalid::Opcode(pc32));
        }
        if matches!(
            op,
            Op::Await
                | Op::AsyncIterStart
                | Op::AsyncIterNext
                | Op::AsyncIterUnpack
                | Op::AsyncIterReturn
        ) && !unit.kind.is_async()
        {
            return Err(Invalid::Opcode(pc32));
        }
        if (op == Op::AsyncDelegateResult && !unit.kind.async_generator())
            || (op == Op::YieldResult && unit.kind.async_generator())
        {
            return Err(Invalid::Opcode(pc32));
        }
        let next = pc.checked_add(op.len()).ok_or(Invalid::Truncated(pc32))?;
        if next > len {
            return Err(Invalid::Truncated(pc32));
        }
        *state.get_mut(pc).ok_or(Invalid::Truncated(pc32))? = UNSET;
        for (i, &kind) in op.operands().iter().enumerate() {
            let v = operand(ops, pc, i).ok_or(Invalid::Truncated(pc32))?;
            let ok = match kind {
                Operand::Reg => v < nregs,
                Operand::Const => unit
                    .consts
                    .get(v as usize)
                    .is_some_and(|c| matches!(c, Const::RegExp(_)) == (op == Op::NewRegExp)),
                Operand::Name => is_string(unit.consts.get(v as usize)),
                Operand::Child => (v as usize) < unit.children.len(),
                Operand::Scope => (v as usize) < unit.scopes.len(),
                Operand::Count => match op {
                    Op::Call | Op::Eval | Op::New | Op::SuperCall => {
                        let base = operand(ops, pc, 1).ok_or(Invalid::Truncated(pc32))?;
                        let v = if op == Op::SuperCall
                            && v == crate::bytecode::FORWARD_ARGS
                            && unit.kind == crate::bytecode::CodeKind::DefaultDerived
                            && unit.arguments_reg != NO_REG
                        {
                            0
                        } else {
                            v
                        };
                        base.checked_add(3)
                            .and_then(|b| {
                                b.checked_add(if v == crate::bytecode::SPREAD_ARGS {
                                    0
                                } else {
                                    v
                                })
                            })
                            .is_some_and(|end| end <= nregs)
                    }
                    Op::DeclLex | Op::BindContext => v <= 1,
                    Op::BindName => v <= 3,
                    Op::MapArgument => {
                        unit.simple
                            && !unit.strict
                            && unit.arguments_reg != NO_REG
                            && v < unit.nparams
                    }
                    _ => false,
                },
                Operand::Jump
                | Operand::Int
                | Operand::Depth
                | Operand::LocalSlot
                | Operand::Slot => true,
            };
            if !ok {
                return Err(match kind {
                    Operand::Reg | Operand::Count => Invalid::Register(pc32),
                    Operand::Scope => Invalid::Scope(pc32),
                    Operand::Child => Invalid::Closure(pc32),
                    _ => Invalid::Constant(pc32),
                });
            }
        }
        if next == len && !op.ends_block() {
            return Err(Invalid::FallsOff);
        }
        pc = next;
    }
    let boundary =
        |state: &BudgetVec<u32>, t: u32| state.get(t as usize).is_some_and(|&s| s == UNSET);
    if index == 0
        && (program.top_level_await != top_level_await
            || !boundary(&state, program.module_body)
            || (!module && program.module_body != 0))
    {
        return Err(Invalid::Bounds("module metadata"));
    }
    // Jumps and handlers land on boundaries.
    let mut pc = 0usize;
    while pc < len {
        let op = ops
            .get(pc)
            .and_then(|&b| Op::from_byte(b))
            .ok_or(Invalid::Opcode(pc as u32))?;
        for (i, &kind) in op.operands().iter().enumerate() {
            if kind == Operand::Jump {
                let t = operand(ops, pc, i).ok_or(Invalid::Truncated(pc as u32))?;
                if !boundary(&state, t) {
                    return Err(Invalid::Jump(pc as u32));
                }
            }
        }
        pc += op.len();
    }
    for (i, h) in unit.handlers.iter().enumerate() {
        let i = i as u32;
        let end_ok = h.end as usize == len || boundary(&state, h.end);
        if h.start >= h.end
            || !boundary(&state, h.start)
            || !end_ok
            || !boundary(&state, h.target)
            || (h.scope != ROOT && h.scope as usize >= unit.scopes.len())
        {
            return Err(Invalid::Handler(i));
        }
    }

    // Scope states: one per reachable instruction, the same however it is
    // reached.
    let mut work: BudgetVec<u32> = BudgetVec::new(budget).map_err(oom)?;
    let set = |state: &mut BudgetVec<u32>, work: &mut BudgetVec<u32>, t: u32, s: u32| -> V<()> {
        let slot = state.get_mut(t as usize).ok_or(Invalid::Jump(t))?;
        if *slot == UNSET {
            *slot = s;
            work.try_push(t).map_err(|_| Invalid::OutOfMemory)?;
            Ok(())
        } else if *slot == s {
            Ok(())
        } else {
            Err(Invalid::Environment(t))
        }
    };
    set(&mut state, &mut work, 0, ROOT)?;
    for h in unit.handlers.iter() {
        set(&mut state, &mut work, h.target, h.scope)?;
    }
    while let Some(pc32) = work.pop() {
        let pc = pc32 as usize;
        let s = at(&state, pc32).ok_or(Invalid::Truncated(pc32))?;
        let op = ops
            .get(pc)
            .and_then(|&b| Op::from_byte(b))
            .ok_or(Invalid::Opcode(pc32))?;
        let arg = |i: usize| operand(ops, pc, i).ok_or(Invalid::Truncated(pc32));
        let after = match op {
            Op::PushEnv => {
                let k = arg(0)?;
                if c.scope_parent(k, pc32)? != s {
                    return Err(Invalid::Environment(pc32));
                }
                k
            }
            Op::PopEnv => {
                if s == ROOT {
                    return Err(Invalid::Environment(pc32));
                }
                c.scope_parent(s, pc32)?
            }
            Op::BindName | Op::BindContext | Op::MapArgument => {
                if s == ROOT
                    || arg(usize::from(op != Op::BindContext))? >= c.env_size(s, 0, pc32)?
                {
                    return Err(Invalid::Environment(pc32));
                }
                s
            }
            Op::CopyEnv | Op::VariableEnv | Op::WithObject => {
                if s == ROOT {
                    return Err(Invalid::Environment(pc32));
                }
                s
            }
            Op::GetEnv | Op::SetEnv => {
                let (d, slot) = if op == Op::GetEnv {
                    (arg(1)?, arg(2)?)
                } else {
                    (arg(0)?, arg(1)?)
                };
                if slot >= c.env_size(s, d, pc32)? {
                    return Err(Invalid::Environment(pc32));
                }
                s
            }
            Op::MakeClosure => {
                let k = arg(1)?;
                let child = at(&unit.children, k).ok_or(Invalid::Closure(pc32))?;
                c.closure_fits(s, child, pc32)?;
                s
            }
            _ => s,
        };
        if !op.ends_block() {
            set(&mut state, &mut work, pc32 + op.len() as u32, after)?;
        }
        for (i, &kind) in op.operands().iter().enumerate() {
            if kind == Operand::Jump {
                set(&mut state, &mut work, arg(i)?, after)?;
            }
        }
    }

    // An exit can already have popped the enclosing scope on its way
    // to a jump. These four operations cannot throw into the handler.
    for (i, h) in unit.handlers.iter().enumerate() {
        let mut pc = h.start as usize;
        while pc < h.end as usize {
            let s = at(&state, pc as u32).ok_or(Invalid::Handler(i as u32))?;
            let op = ops
                .get(pc)
                .and_then(|&b| Op::from_byte(b))
                .ok_or(Invalid::Opcode(pc as u32))?;
            if s != UNSET && !matches!(op, Op::PopEnv | Op::Move | Op::LoadInt | Op::Jump) {
                let mut x = s;
                loop {
                    if x == h.scope {
                        break;
                    }
                    if x == ROOT {
                        return Err(Invalid::Handler(i as u32));
                    }
                    x = c.scope_parent(x, pc as u32)?;
                }
            }
            pc += op.len();
        }
    }
    Ok(())
}
