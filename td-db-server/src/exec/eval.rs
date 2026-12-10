//! Expression programs (DESIGN.md §13, "Plans"): postfix instructions
//! over a value stack at most 128 deep, under SQL's three-valued
//! logic. Arithmetic is checked: an overflow aborts with `Constraint`.

use super::access::Access;
use super::value::{self, arg_value, compare, holds, Loc, Mem, Src, V};
use super::{constraint, Ctx, Executor, Fail};
use td_db::types::{Type, Value};
use td_db_client::schema::BinOp;
use td_db_plan::{Instr, STACK_MAX};

const STACK: usize = STACK_MAX as usize;

fn bad() -> Fail {
    Fail::Invalid("a program the planner did not compile")
}

/// A literal integer of `ty`.
fn int(ty: Type, n: u64) -> Result<V, Fail> {
    Ok(match ty {
        Type::I64 => V::Int(i64::try_from(n).map_err(|_| bad())?),
        Type::Time => V::Time(i64::try_from(n).map_err(|_| bad())?),
        _ => V::Uint(n),
    })
}

/// A parameter or array element as a value.
pub(crate) fn arg(cx: &Ctx<'_>, param: u16, elem: u16) -> Result<V, Fail> {
    let v = arg_value(cx.args, param, elem)?;
    Ok(value::from_value(v, |b| Loc {
        src: Src::Arg { param, elem },
        at: 0,
        len: u32::try_from(b.len()).unwrap_or(0),
    }))
}

/// Not, under three-valued logic.
fn not(v: V) -> Result<V, Fail> {
    match v {
        V::Bool(b) => Ok(V::Bool(!b)),
        V::Null => Ok(V::Null),
        _ => Err(bad()),
    }
}

struct Stack {
    v: [V; STACK],
    n: usize,
}

impl Stack {
    fn put(&mut self, x: V) -> Result<(), Fail> {
        *self
            .v
            .get_mut(self.n)
            .ok_or(Fail::Invalid("a program past its stack"))? = x;
        self.n += 1;
        Ok(())
    }

    fn pop(&mut self) -> Result<V, Fail> {
        self.n = self.n.checked_sub(1).ok_or_else(bad)?;
        self.v.get(self.n).copied().ok_or_else(bad)
    }

    fn top(&self) -> Result<V, Fail> {
        self.v
            .get(self.n.checked_sub(1).ok_or_else(bad)?)
            .copied()
            .ok_or_else(bad)
    }
}

impl Executor<'_> {
    pub(crate) fn mem<'m>(&'m self, cx: &'m Ctx<'m>) -> Mem<'m> {
        Mem {
            arena: &self.st.arena,
            literals: self.p.literals(),
            pool: self.c.pool(),
            caller: cx.caller,
            args: cx.args,
        }
    }

    /// Run program `prog`, the value it leaves.
    pub(crate) fn eval<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        prog: u32,
    ) -> Result<V, Fail> {
        let program = self
            .p
            .programs()
            .get(prog as usize)
            .copied()
            .ok_or_else(bad)?;
        let code = program.code;
        let mut st = Stack {
            v: [V::Null; STACK],
            n: 0,
        };
        let mut pc = 0u32;
        while pc < code.len {
            let ins = self
                .p
                .instrs()
                .get(code.start.saturating_add(pc) as usize)
                .copied()
                .ok_or_else(bad)?;
            pc += 1;
            match ins {
                Instr::Param(i) => st.put(arg(cx, i, u16::MAX)?)?,
                Instr::Column { reg, column } => st.put(self.column(reg, column)?)?,
                Instr::Let { slot, item } => {
                    let l = self
                        .st
                        .lets
                        .get(usize::from(slot))
                        .copied()
                        .ok_or_else(bad)?;
                    if l.rows == 0 {
                        // A let used as a value with no row aborts.
                        return Err(constraint(cx, 0));
                    }
                    st.put(self.let_item(l, l.buf.at, item)?)?
                }
                Instr::LoopRow { slot, item } => {
                    let lp = self
                        .st
                        .loops
                        .get(usize::from(slot))
                        .copied()
                        .ok_or_else(bad)?;
                    let l = self
                        .st
                        .lets
                        .get(usize::from(lp.let_slot))
                        .copied()
                        .ok_or_else(bad)?;
                    st.put(self.let_item(l, lp.row, item)?)?
                }
                Instr::LoopElement { slot } => {
                    let lp = self
                        .st
                        .loops
                        .get(usize::from(slot))
                        .copied()
                        .ok_or_else(bad)?;
                    let e = u16::try_from(lp.index).map_err(|_| bad())?;
                    st.put(arg(cx, lp.param, e)?)?
                }
                Instr::Ordinal { slot } => {
                    let lp = self
                        .st
                        .loops
                        .get(usize::from(slot))
                        .copied()
                        .ok_or_else(bad)?;
                    st.put(V::Uint(lp.index))?
                }
                Instr::Int { ty, value } => st.put(int(ty, value)?)?,
                Instr::NegInt { ty, magnitude } => {
                    let v = 0i64.wrapping_sub(magnitude as i64);
                    st.put(if ty == Type::Time {
                        V::Time(v)
                    } else {
                        V::Int(v)
                    })?
                }
                Instr::Bool(b) => st.put(V::Bool(b))?,
                Instr::Null(_) => st.put(V::Null)?,
                Instr::Literal { ty, at, len } => {
                    let loc = Loc {
                        src: Src::Literal,
                        at,
                        len,
                    };
                    st.put(match ty {
                        Type::Text(_) => V::Text(loc),
                        Type::Blob => V::Blob(loc),
                        _ => V::Bytes(loc),
                    })?
                }
                Instr::Now => st.put(V::Time(a.now_ms()))?,
                Instr::Caller => st.put(V::Text(Loc {
                    src: Src::Caller,
                    at: 0,
                    len: u32::try_from(cx.caller.len()).map_err(|_| bad())?,
                }))?,
                Instr::Not => {
                    let v = st.pop()?;
                    st.put(not(v)?)?
                }
                Instr::And | Instr::Or => {
                    let (r, l) = (st.pop()?, st.pop()?);
                    let and = ins == Instr::And;
                    let v = match (l, r) {
                        (V::Bool(x), _) | (_, V::Bool(x)) if x != and => V::Bool(x),
                        (V::Bool(x), V::Bool(_)) => V::Bool(x),
                        (V::Null | V::Bool(_), V::Null | V::Bool(_)) => V::Null,
                        _ => return Err(bad()),
                    };
                    st.put(v)?
                }
                Instr::Compare(op) => {
                    let (r, l) = (st.pop()?, st.pop()?);
                    let v = if l == V::Null || r == V::Null {
                        V::Null
                    } else {
                        V::Bool(holds(op, compare(&self.mem(cx), l, r)?)?)
                    };
                    st.put(v)?
                }
                Instr::RowCompare { op, n } => {
                    let n = usize::from(n);
                    let base = st.n.checked_sub(2 * n).ok_or_else(bad)?;
                    let v = self.row_compare(cx, op, &st, base, n)?;
                    st.n = base;
                    st.put(v)?
                }
                Instr::Add(ty) | Instr::Sub(ty) => {
                    let (r, l) = (st.pop()?, st.pop()?);
                    let v = if l == V::Null || r == V::Null {
                        V::Null
                    } else {
                        let add = matches!(ins, Instr::Add(_));
                        value::arith(ty, add, l, r)?.ok_or_else(|| constraint(cx, 0))?
                    };
                    st.put(v)?
                }
                Instr::IsNull { negated } => {
                    let v = st.pop()?;
                    st.put(V::Bool((v == V::Null) != negated))?
                }
                Instr::InList { n, negated } => {
                    let n = usize::from(n);
                    let base = st.n.checked_sub(n + 1).ok_or_else(bad)?;
                    let operand = st.v.get(base).copied().ok_or_else(bad)?;
                    let mut found = V::Bool(false);
                    if operand == V::Null {
                        found = V::Null;
                    } else {
                        let m = self.mem(cx);
                        for k in 1..=n {
                            let x = st.v.get(base + k).copied().ok_or_else(bad)?;
                            if x == V::Null {
                                found = V::Null;
                            } else if compare(&m, operand, x)?.is_eq() {
                                found = V::Bool(true);
                                break;
                            }
                        }
                    }
                    st.n = base;
                    st.put(if negated { not(found)? } else { found })?
                }
                Instr::InArray { param, negated } => {
                    let operand = st.pop()?;
                    let v = if operand == V::Null {
                        V::Null
                    } else {
                        V::Bool(self.in_array(cx, operand, param)?)
                    };
                    st.put(if negated { not(v)? } else { v })?
                }
                Instr::Len => {
                    let v = st.pop()?;
                    st.put(match v {
                        V::Null => V::Null,
                        V::Bytes(l) | V::Text(l) | V::Blob(l) => V::Uint(u64::from(l.len)),
                        _ => return Err(bad()),
                    })?
                }
                Instr::ArrayLen(p) => match cx.args.get(usize::from(p)) {
                    Some(super::ArgRef::Array(x)) => st.put(V::Uint(x.len() as u64))?,
                    _ => return Err(bad()),
                },
                Instr::JumpUnlessTrue(to) => {
                    if st.pop()? != V::Bool(true) {
                        pc = to;
                    }
                }
                Instr::JumpIfFalse(to) => {
                    if st.top()? == V::Bool(false) {
                        pc = to;
                    }
                }
                Instr::JumpIfTrue(to) => {
                    if st.top()? == V::Bool(true) {
                        pc = to;
                    }
                }
                Instr::Jump(to) => pc = to,
                Instr::JumpIfNotNull(to) => {
                    if st.top()? != V::Null {
                        pc = to;
                    } else {
                        st.pop()?;
                    }
                }
                Instr::Exists(sel) => {
                    let found = self.select_first(a, cx, sel)?;
                    // A query cut inside it stops where it is: nothing
                    // after is judged on this page, which reads no
                    // more, and the value is the caller's to ignore.
                    if cx.query && self.st.partial {
                        return Ok(V::Bool(false));
                    }
                    st.put(V::Bool(found))?
                }
            }
        }
        if st.n != 1 {
            return Err(bad());
        }
        st.pop()
    }

    /// Whether program `prog` is true; false and null are not.
    pub(crate) fn test<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        prog: u32,
    ) -> Result<bool, Fail> {
        Ok(self.eval(a, cx, prog)? == V::Bool(true))
    }

    fn row_compare(
        &self,
        cx: &Ctx<'_>,
        op: BinOp,
        st: &Stack,
        base: usize,
        n: usize,
    ) -> Result<V, Fail> {
        let m = self.mem(cx);
        for i in 0..n {
            let l = st.v.get(base + i).copied().ok_or_else(bad)?;
            let r = st.v.get(base + n + i).copied().ok_or_else(bad)?;
            if l == V::Null || r == V::Null {
                return Ok(V::Null);
            }
            let o = compare(&m, l, r)?;
            if o.is_ne() {
                return Ok(V::Bool(holds(op, o)?));
            }
        }
        Ok(V::Bool(holds(op, std::cmp::Ordering::Equal)?))
    }

    fn in_array(&self, cx: &Ctx<'_>, operand: V, param: u16) -> Result<bool, Fail> {
        let Some(super::ArgRef::Array(xs)) = cx.args.get(usize::from(param)) else {
            return Err(bad());
        };
        let m = self.mem(cx);
        let want = m.value(operand)?;
        Ok(xs.iter().any(|x| same(&x, &want)))
    }

    /// A column of the row in register `reg`.
    pub(crate) fn column(&self, reg: u8, column: u32) -> Result<V, Fail> {
        let r = self.st.regs.get(usize::from(reg)).ok_or_else(bad)?;
        if !r.loaded {
            return Err(Fail::Invalid("a register read before its row"));
        }
        let t = self.meta.table(r.table)?;
        let off = column.checked_sub(t.first).ok_or_else(bad)? as usize;
        r.cells.get(off).copied().ok_or_else(bad)
    }

    /// Item `item` of a let row at `row`.
    pub(crate) fn let_item(&self, l: super::LetSlot, row: usize, item: u16) -> Result<V, Fail> {
        if l.count {
            // A `count`'s row: its `u32`.
            let b = self
                .st
                .arena
                .get(row..row.saturating_add(4))
                .ok_or_else(bad)?;
            let n = u32::from_le_bytes(<[u8; 4]>::try_from(b).map_err(|_| bad())?);
            return Ok(V::Uint(u64::from(n)));
        }
        let types = item_types(self.s, l.items);
        let (v, _) = value::decode_item(
            &self.st.arena,
            row,
            types,
            l.items.len as usize,
            usize::from(item),
        )?;
        Ok(v)
    }

    /// Run select `sel` for its first row: `exists`.
    pub(crate) fn select_first<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        sel: u32,
    ) -> Result<bool, Fail> {
        // A query's `exists` decided under the rows a continuation
        // restarts is not judged again; one decided now keeps its
        // verdict for the next.
        let place = if cx.query {
            self.verdict_place(sel).map_err(|_| bad())?
        } else {
            None
        };
        if let Some((v, _)) = place {
            if let Some(found) = self.given_verdict(v)? {
                return Ok(found);
            }
        }
        let mark = self.st.top;
        let r = self.select(a, cx, sel, &mut super::run::Out::First);
        self.st.top = mark;
        let found = r?;
        if let Some((v, src)) = place {
            if !self.st.partial {
                *self.st.verdict.get_mut(v).ok_or_else(bad)? = Some((found, src));
            }
        }
        Ok(found)
    }
}

/// Two non-null values equal, as keys compare them.
fn same(a: &Value<'_>, b: &Value<'_>) -> bool {
    td_db::types::compare(a, b).is_eq() && std::mem::discriminant(a) == std::mem::discriminant(b)
}

/// The scalar types of a run of items.
pub(crate) fn item_types<'a>(
    s: &'a td_db_client::schema::Schema<'a>,
    items: td_db_client::schema::Run,
) -> impl Iterator<Item = Type> + Clone + 'a {
    items.ids().map(move |i| {
        let e = s
            .items()
            .get(i as usize)
            .and_then(|it| s.exprs().get(it.expr as usize));
        match e.map(|e| e.ty) {
            Some(td_db_client::schema::Ty::Scalar { ty, .. }) => ty,
            _ => Type::Bool,
        }
    })
}
